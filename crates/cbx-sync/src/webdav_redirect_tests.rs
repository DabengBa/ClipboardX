use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;
use ureq::Agent;
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, NextTimeout, TcpConnector, Transport,
};
use zeroize::Zeroizing;

use super::*;
use crate::webdav::{ConditionalGetResult, SyncTransport, WebDavTransport};

#[derive(Debug)]
struct StaticHostMapResolver {
    routes: HashMap<String, SocketAddr>,
}

impl Resolver for StaticHostMapResolver {
    fn resolve(
        &self,
        uri: &Uri,
        _config: &Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let host = uri.host().unwrap_or("").to_ascii_lowercase();
        let Some(&addr) = self.routes.get(&host) else {
            return Err(ureq::Error::HostNotFound);
        };
        let mut addrs = self.empty();
        addrs.push(addr);
        Ok(addrs)
    }
}

#[derive(Debug)]
struct LoopbackTlsTransport(Box<dyn Transport>);

impl Transport for LoopbackTlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.0.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

#[derive(Debug, Default)]
struct LoopbackHttpsTestConnector;

impl Connector<()> for LoopbackHttpsTestConnector {
    type Out = LoopbackTlsTransport;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(inner) = TcpConnector::default().connect(details, chained)? else {
            return Ok(None);
        };
        Ok(Some(LoopbackTlsTransport(Box::new(inner))))
    }
}

fn build_test_redirect_agent(routes: HashMap<String, SocketAddr>) -> Agent {
    let config = Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(2)))
        .timeout_global(Some(Duration::from_secs(5)))
        .proxy(None)
        .build();
    Agent::with_parts(
        config,
        LoopbackHttpsTestConnector,
        StaticHostMapResolver { routes },
    )
}

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let mut header_end = None;
    let mut content_len = 0usize;
    while buf.len() < 64 * 1024 {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let head = String::from_utf8_lossy(&buf[..pos]);
                    for line in head.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_len
                {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[test]
fn counterexample_123pan_cross_origin_get_302_strips_auth_and_passes_test_connection()
-> Result<(), Box<dyn std::error::Error>> {
    let cdn_listener = TcpListener::bind("127.0.0.1:0")?;
    let cdn_addr = cdn_listener.local_addr()?;
    let cdn_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cdn_requests_bg = Arc::clone(&cdn_requests);
    let stored_payload: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let cdn_payload_bg = Arc::clone(&stored_payload);

    // The connection probe succeeds, two signed links expire, and a fresh link succeeds.
    let cdn_thread = std::thread::spawn(move || {
        for status in [200, 401, 403, 200] {
            if let Ok((mut stream, _)) = cdn_listener.accept() {
                let req_text = read_http_request(&mut stream);
                if let Ok(mut list) = cdn_requests_bg.lock() {
                    list.push(req_text);
                }
                if status != 200 {
                    write!(
                        stream,
                        "HTTP/1.1 {status} Denied\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .expect("deny expired link");
                    continue;
                }
                let body = cdn_payload_bg.lock().map(|g| g.clone()).unwrap_or_default();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nETag: \"cdn-etag-1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Write);
            }
        }
    });

    let origin_listener = TcpListener::bind("127.0.0.1:0")?;
    let origin_addr = origin_listener.local_addr()?;
    let origin_payload_bg = Arc::clone(&stored_payload);
    let origin_thread = std::thread::spawn(move || {
        let mut link = 0;
        // Six connection-probe requests, then three independent object downloads.
        for _ in 0..9 {
            if let Ok((mut stream, _)) = origin_listener.accept() {
                let req_text = read_http_request(&mut stream);
                let first_line = req_text.lines().next().unwrap_or("");
                let method = first_line.split_whitespace().next().unwrap_or("");
                let resp = match method {
                    "MKCOL" => "HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned(),
                    "HEAD" => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned(),
                    "PUT" => {
                        if let Some((_, body)) = req_text.split_once("\r\n\r\n")
                            && let Ok(mut guard) = origin_payload_bg.lock()
                        {
                            *guard = body.as_bytes().to_vec();
                        }
                        "HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    }
                    "GET" => {
                        link += 1;
                        format!("HTTP/1.1 302 Found\r\nETag: \"redirect-only\"\r\nLocation: https://m1-cdn.123pan.example/dl//%2Fobject?auth_key=signed%2Btoken&link={link}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    }
                    "DELETE" => "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned(),
                    _ => "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned(),
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Write);
            }
        }
    });

    let mut routes = HashMap::new();
    routes.insert("m1-cdn.123pan.example".to_owned(), cdn_addr);

    let mut transport = WebDavTransport::new(
        format!("http://{origin_addr}/webdav"),
        "pan-user",
        Zeroizing::new("super-secret-password".to_owned()),
        "ClipboardX-Sync",
    )?;
    transport.set_redirect_agent_for_test(build_test_redirect_agent(routes));

    // 1. Full test_connection round-trip (MKCOL -> HEAD -> PUT -> GET 302 -> CDN 200 -> DELETE).
    transport.test_connection()?;

    // Neither the redirect nor the CDN representation can authorize a registry write.
    if let Ok(mut guard) = stored_payload.lock() {
        *guard = b"sealed-sync-batch-bytes".to_vec();
    }
    for status in [401, 403] {
        let error = transport
            .get_conditional_bounded("nodes/node-1.cxs", Some("\"old-etag\""), 1024)
            .expect_err("expired download must fail without suspending WebDAV credentials");
        assert_eq!(
            error,
            SyncError::Transport(format!("WebDAV redirected GET denied HTTP {status}"))
        );
    }
    let result =
        transport.get_conditional_bounded("nodes/node-1.cxs", Some("\"old-etag\""), 1024)?;
    assert_eq!(
        result,
        ConditionalGetResult::Found {
            bytes: b"sealed-sync-batch-bytes".to_vec(),
            etag: None,
            last_modified: None,
            content_length: Some(23),
        }
    );

    origin_thread.join().map_err(|_| "origin fixture failed")?;
    cdn_thread.join().map_err(|_| "CDN fixture failed")?;

    let captured = cdn_requests
        .lock()
        .map_err(|_| "cdn request lock poisoned")?;
    assert_eq!(captured.len(), 4);
    for (index, raw_req) in captured.iter().enumerate() {
        let lower = raw_req.to_ascii_lowercase();
        assert!(
            !lower.contains("\r\nauthorization:"),
            "cross-origin CDN request must never carry Authorization header: {raw_req}"
        );
        assert!(
            !lower.contains("\r\nif-none-match:"),
            "cross-origin CDN request must strip origin If-None-Match header: {raw_req}"
        );
        assert!(
            raw_req.starts_with(&format!(
                "GET /dl//%2Fobject?auth_key=signed%2Btoken&link={} HTTP/1.1",
                index + 1
            )),
            "CDN request must preserve signed query string: {raw_req}"
        );
    }
    Ok(())
}

#[test]
fn counterexample_redirect_loop_and_oversized_redirect_body_are_rejected()
-> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let server = std::thread::spawn(move || {
        // First 6 requests: infinite same-origin redirect chain (> MAX_WEBDAV_GET_REDIRECTS).
        for step in 0..=MAX_WEBDAV_GET_REDIRECTS {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = read_http_request(&mut stream);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: /dav/ClipboardX-Sync/hop-{}.cxs\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    step + 1
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Write);
            }
        }
        // Next 2 requests: redirect to a target declaring Content-Length above budget.
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = read_http_request(&mut stream);
            let resp = "HTTP/1.1 302 Found\r\nLocation: /dav/ClipboardX-Sync/big.cxs\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Write);
        }
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = read_http_request(&mut stream);
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Write);
        }
    });

    let transport = WebDavTransport::new(
        format!("http://{addr}/dav"),
        "user",
        Zeroizing::new("secret".to_owned()),
        "ClipboardX-Sync",
    )?;

    let loop_err = transport.get_optional("hop-0.cxs").unwrap_err();
    assert!(
        matches!(loop_err, SyncError::Transport(ref msg) if msg.contains("maximum redirect hops")),
        "expected max redirect hop error, got {loop_err:?}"
    );

    let budget_err = transport.get_optional_bounded("start.cxs", 64).unwrap_err();
    assert_eq!(
        budget_err,
        SyncError::PayloadBudgetExceeded {
            estimated_bytes: 1024,
            max_bytes: 64,
        }
    );

    let _ = server.join();
    Ok(())
}

#[test]
fn counterexample_https_downgrade_ssrf_userinfo_and_non_http_schemes_are_blocked()
-> Result<(), Box<dyn std::error::Error>> {
    let https_origin = WebDavOrigin::parse("https://webdav.123pan.cn/webdav")?;
    let current_https = "https://webdav.123pan.cn/webdav/ClipboardX-Sync/repo_meta.json";

    // Valid cross-origin HTTPS CDN target is accepted and marked cross-origin.
    let valid = validate_redirect_hop(
        &https_origin,
        current_https,
        "https://m1-cdn.123pan.cn/files/obj?auth_key=abc#ignored",
        true,
    )?;
    assert!(!valid.same_origin);
    assert_eq!(
        valid.next_url,
        "https://m1-cdn.123pan.cn/files/obj?auth_key=abc"
    );

    // Valid same-origin relative path redirect preserves same_origin=true.
    let rel = validate_redirect_hop(
        &https_origin,
        current_https,
        "/webdav/v2/repo_meta.json?v=1",
        true,
    )?;
    assert!(rel.same_origin);
    assert_eq!(
        rel.next_url,
        "https://webdav.123pan.cn/webdav/v2/repo_meta.json?v=1"
    );

    // Protocol-relative redirect inherits https:// safely.
    let proto_rel = validate_redirect_hop(
        &https_origin,
        current_https,
        "//cdn-edge.example.com/blob.cxb",
        true,
    )?;
    assert!(!proto_rel.same_origin);
    assert_eq!(proto_rel.next_url, "https://cdn-edge.example.com/blob.cxb");

    // Blocked targets: downgrade, non-HTTP schemes, userinfo, loopback, private, IMDS, CGNAT,
    // IPv4-mapped IPv6, numeric IP shorthand, local suffix, single-label host, control chars.
    for blocked in [
        "http://m1-cdn.123pan.cn/files/obj",
        "http://webdav.123pan.cn/webdav/repo_meta.json",
        "file:///etc/passwd",
        "ftp://cdn.example.com/file",
        "https://user:pass@cdn.example.com/file",
        "https://127.0.0.1/secret",
        "https://[::1]/secret",
        "https://[::ffff:127.0.0.1]/secret",
        "https://[::ffff:169.254.169.254]/latest/meta-data/",
        "https://169.254.169.254/latest/meta-data/",
        "https://10.0.0.1/internal",
        "https://172.16.5.4/internal",
        "https://192.168.1.1/admin",
        "https://100.64.0.1/cgnat",
        "https://0.0.0.0/zero",
        "https://[fc00::1]/ula",
        "https://[fe80::1]/link-local",
        "https://localhost/admin",
        "https://api.localhost/admin",
        "https://nas.local/share",
        "https://router.lan/admin",
        "https://metadata.internal/token",
        "https://intranet/secret",
        "https://2130706433/secret",
        "https://0x7f000001/secret",
        "https://cdn.example.com/bad\r\nHeader: injected",
        "",
        "   ",
        "#only-fragment",
    ] {
        assert!(
            validate_redirect_hop(&https_origin, current_https, blocked, true).is_err(),
            "expected redirect target to be blocked: {blocked:?}"
        );
    }

    // Even when initial WebDAV is loopback plaintext HTTP, cross-origin plaintext HTTP and
    // cross-origin loopback HTTPS are both blocked.
    let lan_origin = WebDavOrigin::parse("http://127.0.0.1:5244/dav")?;
    let current_lan = "http://127.0.0.1:5244/dav/repo_meta.json";
    assert!(
        validate_redirect_hop(
            &lan_origin,
            current_lan,
            "http://127.0.0.1:9999/secret",
            false
        )
        .is_err()
    );
    assert!(
        validate_redirect_hop(
            &lan_origin,
            current_lan,
            "https://127.0.0.1:9999/secret",
            false
        )
        .is_err()
    );
    assert!(
        validate_redirect_hop(
            &lan_origin,
            current_lan,
            "http://cdn.example.com/obj",
            false
        )
        .is_err()
    );
    // LAN WebDAV (e.g. Alist) redirecting to a public HTTPS CDN is permitted.
    let lan_to_cdn = validate_redirect_hop(
        &lan_origin,
        current_lan,
        "https://cdn.example.com/obj",
        false,
    )?;
    assert!(!lan_to_cdn.same_origin);
    assert_eq!(lan_to_cdn.next_url, "https://cdn.example.com/obj");
    Ok(())
}

#[test]
fn counterexample_resolved_redirect_ips_block_dns_rebinding_mixed_records() {
    let public_v4 = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
    let public_v6 = IpAddr::V6("2606:2800:220:1:248:1893:25c8:1946".parse().unwrap());
    assert!(validate_resolved_redirect_ips(&[public_v4]).is_ok());
    assert!(validate_resolved_redirect_ips(&[public_v4, public_v6]).is_ok());

    // Empty resolution or any non-public record mixed alongside a public IP must be rejected.
    assert!(validate_resolved_redirect_ips(&[]).is_err());
    for bad in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3)),
        IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
        IpAddr::V6("::ffff:10.0.0.1".parse().unwrap()),
        IpAddr::V6("fc00::1".parse().unwrap()),
        IpAddr::V6("fe80::1".parse().unwrap()),
        IpAddr::V6("2001:db8::1".parse().unwrap()),
        IpAddr::V6("ff02::1".parse().unwrap()),
    ] {
        assert!(
            validate_resolved_redirect_ips(&[public_v4, bad]).is_err(),
            "mixed DNS answer containing non-public IP {bad} must be rejected"
        );
    }
}

#[test]
fn property_ipv4_mapped_ipv6_matches_ipv4_public_routability_and_cross_origin_requires_https() {
    let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases: 256,
        failure_persistence: None,
        ..Default::default()
    });
    let strat = (any::<[u8; 4]>(), any::<bool>(), any::<bool>());
    let origin = WebDavOrigin::parse("https://dav.example.com/root").unwrap();
    let current = "https://dav.example.com/root/item.cxs";

    let outcome = runner.run(&strat, |(octets, use_https, same_host)| {
        let v4 = Ipv4Addr::from(octets);
        let mapped = v4.to_ipv6_mapped();
        prop_assert_eq!(
            is_globally_routable_ip(IpAddr::V4(v4)),
            is_globally_routable_ip(IpAddr::V6(mapped)),
            "IPv4-mapped IPv6 must match IPv4 routability for {}",
            v4
        );

        let scheme = if use_https { "https" } else { "http" };
        let loc = if same_host {
            format!("{scheme}://dav.example.com/other/item.cxs")
        } else {
            format!("{scheme}://{v4}/obj.cxs")
        };
        let decision = validate_redirect_hop(&origin, current, &loc, true);
        if !use_https {
            prop_assert!(
                decision.is_err(),
                "https origin must never downgrade: {}",
                loc
            );
        } else if same_host {
            let step = decision.map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(step.same_origin);
        } else if is_globally_routable_ip(IpAddr::V4(v4)) {
            let step = decision.map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(!step.same_origin);
        } else {
            prop_assert!(
                decision.is_err(),
                "non-public IPv4 redirect must be blocked: {}",
                loc
            );
        }
        Ok(())
    });
    assert!(outcome.is_ok(), "proptest failed: {outcome:?}");
}

#[test]
fn counterexample_non_get_methods_still_reject_302_and_cross_origin_bounce_back_keeps_auth_stripped()
-> Result<(), Box<dyn std::error::Error>> {
    let cdn_listener = TcpListener::bind("127.0.0.1:0")?;
    let cdn_addr = cdn_listener.local_addr()?;

    let origin_listener = TcpListener::bind("127.0.0.1:0")?;
    let origin_addr = origin_listener.local_addr()?;
    let second_origin_reqs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let second_origin_reqs_bg = Arc::clone(&second_origin_reqs);

    let cdn_thread = std::thread::spawn(move || {
        // CDN bounces back to another public HTTPS origin to prove the auth strip stays latched.
        if let Ok((mut stream, _)) = cdn_listener.accept() {
            let _ = read_http_request(&mut stream);
            let resp = "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://m2-cdn.123pan.example/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Write);
        }
        // Final hop serves payload.
        if let Ok((mut stream, _)) = cdn_listener.accept() {
            let req = read_http_request(&mut stream);
            if let Ok(mut guard) = second_origin_reqs_bg.lock() {
                guard.push(req);
            }
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Write);
        }
    });

    let origin_thread = std::thread::spawn(move || {
        // 1: PUT -> 302 (must fail), 2: PROPFIND -> 302 (must fail), 3: GET -> 302 -> CDN -> 307 -> CDN2.
        for _ in 0..3 {
            if let Ok((mut stream, _)) = origin_listener.accept() {
                let _ = read_http_request(&mut stream);
                let resp = "HTTP/1.1 302 Found\r\nLocation: https://m1-cdn.123pan.example/hop1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Write);
            }
        }
    });

    let mut routes = HashMap::new();
    routes.insert("m1-cdn.123pan.example".to_owned(), cdn_addr);
    routes.insert("m2-cdn.123pan.example".to_owned(), cdn_addr);

    let mut transport = WebDavTransport::new(
        format!("http://{origin_addr}/webdav"),
        "pan-user",
        Zeroizing::new("secret-token".to_owned()),
        "ClipboardX-Sync",
    )?;
    transport.set_redirect_agent_for_test(build_test_redirect_agent(routes));

    assert!(
        transport.put_bytes_direct("file.cxs", b"data").is_err(),
        "PUT must never follow 302 redirects"
    );
    assert!(
        transport.list_dir_entries("nodes").is_err(),
        "PROPFIND must never follow 302 redirects"
    );
    let body = transport.get_optional("file.cxs")?;
    assert_eq!(body.as_deref(), Some(b"hello".as_slice()));

    let _ = origin_thread.join();
    let _ = cdn_thread.join();
    let captured = second_origin_reqs
        .lock()
        .map_err(|_| "second hop lock poisoned")?;
    assert_eq!(captured.len(), 1);
    assert!(
        !captured[0]
            .to_ascii_lowercase()
            .contains("\r\nauthorization:"),
        "subsequent redirect hops must keep Authorization stripped"
    );
    Ok(())
}

#[test]
fn redirected_download_status_cannot_claim_origin_absence_or_freshness()
-> Result<(), Box<dyn std::error::Error>> {
    const RESPONSES: [(u16, u16); 7] = [
        (301, 304),
        (302, 404),
        (303, 206),
        (307, 404),
        (308, 304),
        (302, 401),
        (302, 403),
    ];
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}/dav", listener.local_addr()?);
    let transport = WebDavTransport::new(
        endpoint,
        "tester",
        Zeroizing::new("fixture".to_owned()),
        "sync",
    )?;
    let server = std::thread::spawn(move || -> std::io::Result<()> {
        listener.set_nonblocking(true)?;
        let accept = || -> std::io::Result<_> {
            let start = std::time::Instant::now();
            loop {
                match listener.accept() {
                    Err(err)
                        if err.kind() == std::io::ErrorKind::WouldBlock
                            && start.elapsed() < Duration::from_secs(4) =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    result => {
                        let (stream, _) = result?;
                        stream.set_nonblocking(false)?;
                        return Ok(stream);
                    }
                }
            }
        };
        for (redirect, status) in RESPONSES {
            let mut first = accept()?;
            assert!(
                read_http_request(&mut first)
                    .to_ascii_lowercase()
                    .contains("if-none-match:")
            );
            write!(
                first,
                "HTTP/1.1 {redirect} Redirect\r\nLocation: /objects//signed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            drop(first);
            let mut next = accept()?;
            let request = read_http_request(&mut next).to_ascii_lowercase();
            assert!(request.starts_with("get /objects//signed "));
            assert!(request.contains("\r\nauthorization: basic "));
            assert!(!request.contains("if-none-match:"));
            write!(
                next,
                "HTTP/1.1 {status} Invalid\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
        }
        Ok(())
    });
    for (_, status) in RESPONSES {
        let error = transport
            .get_conditional_bounded("manifest.cxs", Some("\"original\""), 1024)
            .expect_err("redirected response must not confirm origin metadata");
        if matches!(status, 401 | 403) {
            assert!(matches!(error, SyncError::Unauthorized(_)));
        }
    }
    server.join().map_err(|_| "fixture failed")??;
    Ok(())
}

#[test]
fn signed_paths_preserve_empty_segments_and_all_redirects_share_one_budget() -> Result<(), SyncError>
{
    let initial = "https://dav.example/a/b";
    let origin = WebDavOrigin::parse(initial)?;
    for status in [301, 302, 303, 307, 308] {
        assert!(is_redirect_status(status));
    }
    let signed = "https://cdn.example/files//a/%2F//?k=a%2Bb";
    assert_eq!(
        validate_redirect_hop(&origin, initial, signed, true)?.next_url,
        signed
    );
    assert_eq!(
        validate_redirect_hop(&origin, initial, "../b//c/..", true)?.next_url,
        "https://dav.example/b//"
    );
    assert_eq!(
        remaining_download_time(WEBDAV_GLOBAL_TIMEOUT - Duration::from_millis(1))?,
        Duration::from_millis(1)
    );
    assert!(matches!(
        remaining_download_time(WEBDAV_GLOBAL_TIMEOUT),
        Err(SyncError::RemoteTimeout)
    ));
    Ok(())
}
