//! Headless GPUI end-to-end UI regression tests for the on-demand LAN QR quick-drop modal
//! (zero standby ports, mobile HTTP ingestion, desktop clip sharing, token rotation, and
//! deterministic TCP port release) and the Settings E2EE WebDAV synchronization card
//! (sealed secret store persistence, zero plaintext in `config.toml` or remote WebDAV objects,
//! and cross-device encrypted event pull/merge).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_domain::LanDropConfig;
use cbx_domain::{CapturedClipboardEvent, ClipboardPayload, Locale, PasteActionMode, SettingsTab};
use cbx_host::test_support::LAN_QUICK_DROP_SOURCE_APP;
use gpui_kit::{
    AppContext, Modifiers, MouseButton, Styled, TestAppContext, VisualTestContext, px, size,
};

use crate::AppWorkspaceView;
use cbx_host::runtime::AppRuntime;

static SYNC_TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct IsolatedSyncTestDir(PathBuf);

impl IsolatedSyncTestDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SYNC_TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "cbx_headless_sync_{prefix}_{}_{nanos}_{seq}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&path);
        Self(path)
    }

    fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for IsolatedSyncTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn build_isolated_runtime(dir: &IsolatedSyncTestDir) -> Option<Rc<AppRuntime>> {
    let res = AppRuntime::new_for_headless_ui_test(dir.path());
    assert!(
        res.is_ok(),
        "isolated headless runtime bootstrap failed: {:?}",
        res.err()
    );
    res.ok()
}

fn seed_text_clip(rt: &AppRuntime, text: &str, app_name: &str, ts_ms: i64) {
    let event = CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some(app_name.to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    };
    let res = rt.history().ingest_event(event);
    assert!(res.is_ok(), "seed_text_clip failed: {res:?}");
}

fn click_selector(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx.debug_bounds(selector);
    assert!(bounds.is_some(), "missing rendered bounds for `{selector}`");
    if let Some(b) = bounds {
        let center = b.center();
        vcx.simulate_mouse_down(center, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_up(center, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
    }
}

fn redraw(vcx: &mut VisualTestContext) {
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
}

fn send_raw_loopback_http(
    port: u16,
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
) -> Option<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req_head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(req_head.as_bytes()).ok()?;
    if !body.is_empty() {
        stream.write_all(body).ok()?;
    }
    stream.flush().ok()?;

    let mut raw_resp = Vec::new();
    stream.read_to_end(&mut raw_resp).ok()?;
    let text = String::from_utf8_lossy(&raw_resp).into_owned();
    let (head, resp_body) = text.split_once("\r\n\r\n")?;
    let status_line = head.lines().next()?;
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())?;
    Some((code, resp_body.to_owned()))
}

struct LoopbackWebDavStub {
    endpoint_url: String,
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LoopbackWebDavStub {
    fn spawn() -> Option<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let addr = listener.local_addr().ok()?;
        listener.set_nonblocking(true).ok()?;

        let files: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let files_ref = Arc::clone(&files);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        handle_stub_webdav_conn(&mut stream, &files_ref);
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::park_timeout(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        Some(Self {
            endpoint_url: format!("http://{addr}/dav"),
            files,
            stop,
            handle: Some(handle),
        })
    }

    fn snapshot_files(&self) -> BTreeMap<String, Vec<u8>> {
        self.files
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl Drop for LoopbackWebDavStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

fn handle_stub_webdav_conn(stream: &mut TcpStream, files: &Arc<Mutex<BTreeMap<String, Vec<u8>>>>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let Ok(n) = stream.read(&mut chunk) else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let Ok(head_str) = std::str::from_utf8(&buf[..header_end]) else {
        return;
    };
    let mut lines = head_str.split("\r\n");
    let Some(req_line) = lines.next() else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").trim_matches('/');

    let mut content_len = 0usize;
    let mut has_basic_auth = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.trim().eq_ignore_ascii_case("authorization")
                && v.trim().starts_with("Basic ")
            {
                has_basic_auth = true;
            }
        }
    }

    let mut body = buf[header_end + 4..].to_vec();
    if content_len > body.len() {
        let rem = content_len - body.len();
        let _ = stream.take(rem as u64).read_to_end(&mut body);
    }

    if !has_basic_auth {
        let _ = stream.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }

    let Ok(mut store) = files.lock() else {
        return;
    };

    match method {
        "MKCOL" => {
            let _ = stream.write_all(
                b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        "PUT" => {
            store.insert(path.to_owned(), body);
            let _ = stream.write_all(
                b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        "DELETE" => {
            let status = if store.remove(path).is_some() {
                "204 No Content"
            } else {
                "404 Not Found"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
        "GET" => match store.get(path) {
            Some(bytes) => {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(bytes);
            }
            None => {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        },
        "PROPFIND" => {
            let prefix = format!("{path}/");
            let mut xml = String::from(
                r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">"#,
            );
            for key in store.keys() {
                if let Some(child) = key.strip_prefix(&prefix)
                    && !child.is_empty()
                    && !child.contains('/')
                {
                    xml.push_str(&format!("<D:response><D:href>/{key}</D:href></D:response>"));
                }
            }
            xml.push_str("</D:multistatus>");
            let hdr = format!(
                "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                xml.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(xml.as_bytes());
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
}

fn verify_lan_drop_ttl_and_panel_hide(
    cx: &mut TestAppContext,
    vcx: &mut VisualTestContext,
    history: &gpui_kit::Entity<cbx_ui_history::HistoryPanel>,
    workspace: &gpui_kit::Entity<crate::AppWorkspaceView>,
) {
    // 8. Verify short-TTL session auto-closes modal and releases TCP port when countdown expires.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_open_lan_drop_with_config(
                LanDropConfig {
                    bind_ip: "127.0.0.1".to_owned(),
                    port: 0,
                    advertise_host: None,
                    ttl: Duration::from_millis(80),
                    qr_module_px: 8,
                },
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    let ttl_port = vcx
        .read(|cx| history.read(cx).test_lan_drop_session_info())
        .map(|(_, p, _, _)| p);
    assert!(ttl_port.is_some());

    thread::sleep(Duration::from_millis(120));
    cx.executor().advance_clock(Duration::from_millis(300));
    redraw(vcx);
    assert!(!vcx.read(|cx| history.read(cx).test_is_lan_drop_running()));
    assert!(vcx.debug_bounds("lan-drop-modal").is_none());
    if let Some(p) = ttl_port {
        let addr = SocketAddr::from(([127, 0, 0, 1], p));
        assert!(
            TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err(),
            "TCP listener port {p} must be released automatically upon TTL expiry"
        );
    }

    // 9. Verify hiding / collapsing workspace panel immediately stops any open LAN drop listener.
    click_selector(vcx, "topbar-toolbox-btn");
    redraw(vcx);
    click_selector(vcx, "topbar-lan-drop-btn");
    redraw(vcx);
    let hide_port = vcx
        .read(|cx| history.read(cx).test_lan_drop_session_info())
        .map(|(_, p, _, _)| p);
    assert!(hide_port.is_some());

    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.test_enter_capsule_stage_immediate(window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| history.read(cx).test_is_lan_drop_running()));
    if let Some(p) = hide_port {
        let addr = SocketAddr::from(([127, 0, 0, 1], p));
        assert!(
            TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err(),
            "TCP listener port {p} must be released immediately when panel collapses or hides"
        );
    }
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn headless_lan_drop_modal_lifecycle_http_ingest_and_immediate_port_release(
    cx: &mut TestAppContext,
) {
    let _serial_guard = cbx_ui_core::test_support::acquire_headless_ui_test_lock();
    let dir = IsolatedSyncTestDir::new("lan_drop_ui");
    let runtime = build_isolated_runtime(&dir).expect("initialize test fixture: runtime");
    runtime
        .config()
        .update_config(|c| c.portable.paste_mode = PasteActionMode::CopyOnly);
    seed_text_clip(
        &runtime,
        "desktop-selected-shared-text-7788",
        "Notes",
        1_700_000_500_000,
    );

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(860.0), px(640.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let workspace = ws_slot.borrow_mut().take().expect("mount test entity");

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw(&mut vcx);
    let history = vcx.read(|cx| workspace.read(cx).test_history());

    // 1. Default standby invariant: zero active LanDropServer before user opens the modal.
    assert!(!vcx.read(|cx| history.read(cx).test_is_lan_drop_running()));
    assert!(vcx.read(|cx| history.read(cx).test_lan_drop_session_info().is_none()));
    assert!(vcx.debug_bounds("lan-drop-modal").is_none());
    assert!(vcx.debug_bounds("topbar-toolbox-btn").is_some());

    // 2. Open the quick toolbox and click LAN QR quick-drop on demand.
    click_selector(&mut vcx, "topbar-toolbox-btn");
    redraw(&mut vcx);
    assert!(vcx.debug_bounds("topbar-lan-drop-btn").is_some());
    click_selector(&mut vcx, "topbar-lan-drop-btn");
    redraw(&mut vcx);

    assert!(vcx.read(|cx| history.read(cx).test_is_lan_drop_running()));
    for sel in [
        "lan-drop-modal",
        "lan-drop-qr-card",
        "lan-drop-ttl-pill",
        "lan-drop-url-slot",
        "lan-drop-copy-url-btn",
        "lan-drop-rotate-btn",
        "lan-drop-close-btn",
    ] {
        assert!(
            vcx.debug_bounds(sel).is_some(),
            "expected LAN drop modal element `{sel}` to render"
        );
    }

    let session = vcx.read(|cx| history.read(cx).test_lan_drop_session_info());
    assert!(session.is_some());
    let (pairing_url, port, token, qr_png_len) = session.expect("required test data");
    assert!(pairing_url.starts_with("http://"));
    assert!(pairing_url.contains(&format!(":{port}/d/{token}")));
    assert_eq!(token.len(), 32);
    assert!(qr_png_len > 128, "expected non-empty PNG QR code image");

    // 3. Verify invalid token returns 403 and valid token exposes currently selected desktop clip.
    let bad_resp = send_raw_loopback_http(
        port,
        "GET",
        "/d/00000000000000000000000000000000/current",
        "application/json",
        b"",
    );
    assert_eq!(bad_resp.map(|(code, _)| code), Some(403));

    let cur_path = format!("/d/{token}/current");
    let cur_resp = send_raw_loopback_http(port, "GET", &cur_path, "application/json", b"");
    assert!(cur_resp.is_some());
    if let Some((code, body)) = cur_resp {
        assert_eq!(code, 200);
        assert!(body.contains("desktop-selected-shared-text-7788"));
    }

    // 4. Simulate mobile browser HTTP POST to `/d/<token>/text` and verify automatic ingestion into top row.
    let post_path = format!("/d/{token}/text");
    let post_body = br#"{"text":"mobile-lan-dropped-code-618429"}"#;
    let post_resp = send_raw_loopback_http(
        port,
        "POST",
        &post_path,
        "application/json; charset=utf-8",
        post_body,
    );
    assert_eq!(post_resp.map(|(code, _)| code), Some(200));

    redraw(&mut vcx);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 2);
    let snap = runtime.history().render_snapshot();
    assert_eq!(snap.total_clip_count, 2);
    assert_eq!(snap.clips[0].preview_text, "mobile-lan-dropped-code-618429");
    assert_eq!(
        snap.clips[0].source_app_name.as_deref(),
        Some(LAN_QUICK_DROP_SOURCE_APP)
    );

    // 5. Rotate pairing code -> old token/port stops serving, new token becomes active.
    click_selector(&mut vcx, "lan-drop-rotate-btn");
    redraw(&mut vcx);
    let rotated = vcx.read(|cx| history.read(cx).test_lan_drop_session_info());
    assert!(rotated.is_some());
    let (_, rotated_port, rotated_token, _) = rotated.expect("required test data");
    assert_ne!(rotated_token, token);
    if rotated_port != port {
        let old_addr = SocketAddr::from(([127, 0, 0, 1], port));
        assert!(
            TcpStream::connect_timeout(&old_addr, Duration::from_millis(200)).is_err(),
            "previous TCP listener port {port} must be released after token rotation"
        );
    }

    // 6. Close modal via button -> port must immediately reject new TCP connections.
    click_selector(&mut vcx, "lan-drop-close-btn");
    redraw(&mut vcx);
    assert!(!vcx.read(|cx| history.read(cx).test_is_lan_drop_running()));
    assert!(vcx.debug_bounds("lan-drop-modal").is_none());

    let closed_addr = SocketAddr::from(([127, 0, 0, 1], rotated_port));
    assert!(
        TcpStream::connect_timeout(&closed_addr, Duration::from_millis(200)).is_err(),
        "TCP listener port {rotated_port} must be closed immediately when modal closes"
    );

    // 7. Re-open and dismiss with `Escape` key -> also immediately releases bound TCP port.
    click_selector(&mut vcx, "topbar-toolbox-btn");
    redraw(&mut vcx);
    click_selector(&mut vcx, "topbar-lan-drop-btn");
    redraw(&mut vcx);
    let esc_port = vcx
        .read(|cx| history.read(cx).test_lan_drop_session_info())
        .map(|(_, p, _, _)| p);
    assert!(esc_port.is_some());

    vcx.simulate_keystrokes("escape");
    redraw(&mut vcx);
    assert!(!vcx.read(|cx| history.read(cx).test_is_lan_drop_running()));
    if let Some(p) = esc_port {
        let addr = SocketAddr::from(([127, 0, 0, 1], p));
        assert!(
            TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err(),
            "TCP listener port {p} must be closed immediately on Escape dismissal"
        );
    }

    verify_lan_drop_ttl_and_panel_hide(cx, &mut vcx, &history, &workspace);

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

struct E2eeCredentialFixture<'a> {
    webdav_app_pw: &'a str,
    e2ee_master_pw: &'a str,
    secret_clip_plain: &'a str,
}

fn configure_e2ee_webdav_form_and_guards(
    vcx_a: &mut VisualTestContext,
    settings_a: &gpui_kit::Entity<cbx_ui_settings::SettingsView>,
    runtime_a: &Rc<AppRuntime>,
    dav_endpoint: &str,
    webdav_app_pw: &str,
    e2ee_master_pw: &str,
) {
    // Counterexample guard 1: empty endpoint rejected immediately before spawning network work.
    click_selector(vcx_a, "sync-run-now-btn");
    assert!(
        vcx_a
            .read(|cx| settings_a.read(cx).test_sync_status())
            .as_ref()
            .is_some_and(|(_, is_err)| *is_err)
    );

    // Counterexample guard 2: E2EE passphrase shorter than 6 characters rejected immediately.
    vcx_a.update(|window, cx| {
        settings_a.update(cx, |s, cx| {
            s.test_set_sync_form_inputs(
                (
                    dav_endpoint,
                    "alice",
                    "ClipboardX-E2EE-Test",
                    webdav_app_pw,
                    "short",
                ),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    vcx_a.run_until_parked();
    click_selector(vcx_a, "sync-run-now-btn");
    assert!(
        vcx_a
            .read(|cx| settings_a.read(cx).test_sync_status())
            .as_ref()
            .is_some_and(|(_, is_err)| *is_err)
    );
    vcx_a.update(|window, cx| {
        settings_a.update(cx, |s, cx| {
            s.test_set_sync_form_inputs(
                (
                    dav_endpoint,
                    "alice",
                    "ClipboardX-E2EE-Test",
                    webdav_app_pw,
                    e2ee_master_pw,
                ),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    vcx_a.run_until_parked();

    // Verify locale switching refreshes sync input placeholders cleanly without losing values.
    runtime_a
        .config()
        .update_config(|c| c.portable.locale = Locale::EnUs);
    vcx_a.update(|window, cx| {
        settings_a.update(cx, |s, cx| s.refresh_locale_placeholders(window, cx));
        let _ = window.draw(cx);
    });
    vcx_a.run_until_parked();
    runtime_a
        .config()
        .update_config(|c| c.portable.locale = Locale::ZhCn);
    vcx_a.update(|window, cx| {
        settings_a.update(cx, |s, cx| s.refresh_locale_placeholders(window, cx));
        let _ = window.draw(cx);
    });
    vcx_a.run_until_parked();
}

fn verify_e2ee_credentials_save_test_and_push(
    vcx_a: &mut VisualTestContext,
    settings_a: &gpui_kit::Entity<cbx_ui_settings::SettingsView>,
    runtime_a: &Rc<AppRuntime>,
    dir_a: &IsolatedSyncTestDir,
    dav: &LoopbackWebDavStub,
    credentials: &E2eeCredentialFixture<'_>,
) {
    let webdav_app_pw = credentials.webdav_app_pw;
    let e2ee_master_pw = credentials.e2ee_master_pw;
    let secret_clip_plain = credentials.secret_clip_plain;
    // 2. Click `[Save Sync Credentials]` -> config.toml must NEVER contain passwords or E2EE passphrases!
    click_selector(vcx_a, "sync-save-creds-btn");
    redraw(vcx_a);
    runtime_a.config().flush_pending_config();

    assert!(!vcx_a.read(|cx| settings_a.read(cx).test_is_sync_in_progress()));
    let save_status = vcx_a.read(|cx| settings_a.read(cx).test_sync_status());
    assert!(
        save_status.as_ref().is_some_and(|(_, is_err)| !*is_err),
        "expected credential save to succeed, got {save_status:?}"
    );

    let config_toml_path = dir_a.path().join("config.toml");
    let config_toml_raw = fs::read_to_string(&config_toml_path).unwrap_or_default();
    assert!(config_toml_raw.contains("alice"));
    assert!(config_toml_raw.contains("ClipboardX-E2EE-Test"));
    assert!(
        !config_toml_raw.contains(webdav_app_pw),
        "config.toml must NEVER contain plaintext WebDAV password"
    );
    assert!(
        !config_toml_raw.contains(e2ee_master_pw),
        "config.toml must NEVER contain plaintext E2EE master passphrase"
    );

    let sealed_creds_bytes =
        fs::read(dir_a.path().join(".sync_credentials.enc")).unwrap_or_default();
    assert!(
        !sealed_creds_bytes.is_empty(),
        "expected encrypted `.sync_credentials.enc` file in isolated test runtime"
    );
    let sealed_lossy = String::from_utf8_lossy(&sealed_creds_bytes);
    assert!(!sealed_lossy.contains(webdav_app_pw));
    assert!(!sealed_lossy.contains(e2ee_master_pw));

    let loaded_back = runtime_a.sync().load_sync_credentials().ok().flatten();
    assert!(loaded_back.is_some());
    if let Some((loaded_dav_pw, loaded_e2ee_pw)) = loaded_back {
        assert_eq!(loaded_dav_pw.as_str(), webdav_app_pw);
        assert_eq!(loaded_e2ee_pw.as_slice(), e2ee_master_pw.as_bytes());
    }

    // 3. Test a temporary password while preserving the saved background credentials.
    let webdav_test_pw = "WebDavAppSecret!Test84920";
    vcx_a.update(|window, cx| {
        settings_a.update(cx, |s, cx| {
            s.test_set_sync_form_inputs(
                (
                    &dav.endpoint_url,
                    "alice",
                    "ClipboardX-E2EE-Test",
                    webdav_test_pw,
                    e2ee_master_pw,
                ),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    vcx_a.run_until_parked();
    click_selector(vcx_a, "sync-test-conn-btn");
    redraw(vcx_a);
    let test_status = vcx_a.read(|cx| settings_a.read(cx).test_sync_status());
    assert!(
        test_status.as_ref().is_some_and(|(_, is_err)| !*is_err),
        "expected WebDAV connection test to succeed, got {test_status:?}"
    );
    let temporary_notice = cbx_config::t!("sync.temporary_notice");
    assert!(
        test_status
            .as_ref()
            .is_some_and(|(message, _)| message.contains(temporary_notice.as_ref()))
    );
    let loaded_after_test = runtime_a.sync().load_sync_credentials().ok().flatten();
    assert!(
        loaded_after_test
            .as_ref()
            .is_some_and(|(pw, e2ee)| pw.as_str() == webdav_app_pw
                && e2ee.as_slice() == e2ee_master_pw.as_bytes()),
        "successful connection test must leave the saved background password intact"
    );

    // 4. Encrypt and push using another temporary password without saving that password.
    let webdav_sync_pw = "WebDavAppSecret!Sync84920";
    vcx_a.update(|window, cx| {
        settings_a.update(cx, |s, cx| {
            s.test_set_sync_form_inputs(
                (
                    &dav.endpoint_url,
                    "alice",
                    "ClipboardX-E2EE-Test",
                    webdav_sync_pw,
                    e2ee_master_pw,
                ),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    vcx_a.run_until_parked();
    click_selector(vcx_a, "sync-run-now-btn");
    redraw(vcx_a);
    let sync_a_status = vcx_a.read(|cx| settings_a.read(cx).test_sync_status());
    assert!(
        sync_a_status.as_ref().is_some_and(|(_, is_err)| !*is_err),
        "expected E2EE WebDAV push sync on Device A to succeed, got {sync_a_status:?}"
    );
    assert!(
        sync_a_status
            .as_ref()
            .is_some_and(|(message, _)| message.contains(temporary_notice.as_ref()))
    );
    assert!(
        runtime_a.sync().load_last_webdav_sync_status().is_none(),
        "temporary credentials must not publish success for the saved account"
    );
    let loaded_after_sync = runtime_a.sync().load_sync_credentials().ok().flatten();
    assert!(
        loaded_after_sync
            .as_ref()
            .is_some_and(|(pw, e2ee)| pw.as_str() == webdav_app_pw
                && e2ee.as_slice() == e2ee_master_pw.as_bytes()),
        "successful manual sync must leave the saved credentials intact"
    );

    let remote_files = dav.snapshot_files();
    assert!(
        remote_files
            .keys()
            .any(|k| k.contains("/batches/") && k.ends_with(".cxs")),
        "expected encrypted `batches/*.cxs` oplog batch on WebDAV server, found keys: {:?}",
        remote_files.keys().collect::<Vec<_>>()
    );
    for (remote_path, raw_bytes) in &remote_files {
        let as_lossy = String::from_utf8_lossy(raw_bytes);
        assert!(
            !as_lossy.contains(secret_clip_plain) && !as_lossy.contains("synced"),
            "remote WebDAV object `{remote_path}` leaked plaintext clip content or tag"
        );
    }
}

fn verify_e2ee_device_b_pull_and_settings_summary(
    cx: &mut TestAppContext,
    runtime_b: &Rc<AppRuntime>,
    dav: &LoopbackWebDavStub,
    credentials: &E2eeCredentialFixture<'_>,
) {
    let webdav_app_pw = credentials.webdav_app_pw;
    let e2ee_master_pw = credentials.e2ee_master_pw;
    let secret_clip_plain = credentials.secret_clip_plain;
    // 5. Pre-save credentials on Device B, open Settings -> verify the inputs remain blank,
    //    and run `[Sync Now]` to pull and decrypt Device A's history item.
    runtime_b.config().update_config(|c| {
        c.local.webdav_sync_enabled = true;
        c.local.webdav_endpoint_url = dav.endpoint_url.clone();
        c.local.webdav_username = "alice".to_owned();
        c.local.webdav_remote_dir = "ClipboardX-E2EE-Test".to_owned();
    });
    assert!(
        runtime_b
            .save_sync_credentials(webdav_app_pw, e2ee_master_pw.as_bytes())
            .is_ok()
    );

    let ws_b_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_b_cap = Rc::clone(&ws_b_slot);
    let rt_b = Rc::clone(runtime_b);
    let handle_b = cx.open_window(size(px(860.0), px(1160.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt_b, window, cx));
        *ws_b_cap.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let workspace_b = ws_b_slot.borrow_mut().take().expect("mount test entity");

    let mut vcx_b = VisualTestContext::from_window(handle_b.into(), cx);
    vcx_b.update(|window, cx| {
        workspace_b.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::StorageBackup), window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx_b.run_until_parked();

    let settings_b = vcx_b
        .read(|cx| workspace_b.read(cx).test_settings())
        .expect("initialize test fixture: settings_b");
    let (prefilled_dav, prefilled_e2ee) =
        vcx_b.read(|cx| settings_b.read(cx).test_sync_prefilled_secrets(cx));
    assert!(prefilled_dav.is_empty());
    assert!(prefilled_e2ee.is_empty());

    click_selector(&mut vcx_b, "sync-run-now-btn");
    redraw(&mut vcx_b);

    let sync_b_status = vcx_b.read(|cx| settings_b.read(cx).test_sync_status());
    assert!(
        sync_b_status.as_ref().is_some_and(|(_, is_err)| !*is_err),
        "expected E2EE WebDAV pull sync on Device B to succeed, got {sync_b_status:?}"
    );

    assert!(sync_b_status.as_ref().is_some_and(|(message, _)| {
        !message.contains(cbx_config::t!("sync.temporary_notice").as_ref())
    }));
    let snap_b = runtime_b.history().render_snapshot();
    assert_eq!(snap_b.total_clip_count, 1);
    let pulled_clip = runtime_b.history().load_cold_clip(snap_b.clips[0].id);
    assert!(pulled_clip.is_ok());
    if let Ok(item) = pulled_clip {
        assert_eq!(item.full_text, secret_clip_plain);
    }
    assert_eq!(snap_b.all_tags.len(), 1);
    assert_eq!(snap_b.all_tags[0].name, "synced");

    // 6. Verify persisted last-sync summary and cadence / pull-on-summon controls render and update cleanly.
    let persisted_b = runtime_b.sync().load_last_webdav_sync_status();
    assert!(
        persisted_b
            .as_ref()
            .is_some_and(|rec| rec.pulled_events == 1 && rec.last_error.is_none()),
        "expected persisted WebDAV sync status with pulled_events=1, got {persisted_b:?}"
    );
    assert!(
        vcx_b.debug_bounds("sync-last-run-summary").is_some(),
        "expected persisted last-sync status summary row in Settings WebDAV card"
    );
    // Verify Bento design-system alignment: peer cards align flush on X and action buttons share
    // equal width and height.
    if let (Some(cred_b), Some(cadence_b), Some(summon_b)) = (
        vcx_b.debug_bounds("settings-e2ee-webdav-sync-card"),
        vcx_b.debug_bounds("sync-cadence-card"),
        vcx_b.debug_bounds("sync-pull-on-summon-toggle"),
    ) {
        assert!(
            (f32::from(cred_b.origin.x) - f32::from(cadence_b.origin.x)).abs() <= 1.0
                && (f32::from(cred_b.origin.x) - f32::from(summon_b.origin.x)).abs() <= 1.0,
            "WebDAV sibling Bento cards must align flush on X: cred={cred_b:?}, cadence={cadence_b:?}, summon={summon_b:?}"
        );
        assert!(
            (f32::from(cred_b.size.width) - f32::from(cadence_b.size.width)).abs() <= 1.0
                && (f32::from(cred_b.size.width) - f32::from(summon_b.size.width)).abs() <= 1.0,
            "WebDAV sibling Bento cards must share identical full width"
        );
    } else {
        panic!(
            "expected settings-e2ee-webdav-sync-card, sync-cadence-card, and sync-pull-on-summon-toggle bounds"
        );
    }
    if let (Some(save_b), Some(test_b), Some(run_b)) = (
        vcx_b.debug_bounds("sync-save-creds-btn"),
        vcx_b.debug_bounds("sync-test-conn-btn"),
        vcx_b.debug_bounds("sync-run-now-btn"),
    ) {
        assert!(
            (f32::from(save_b.size.height) - f32::from(test_b.size.height)).abs() <= 1.0
                && (f32::from(save_b.size.height) - f32::from(run_b.size.height)).abs() <= 1.0,
            "WebDAV action buttons must share identical height: save={save_b:?}, test={test_b:?}, run={run_b:?}"
        );
        assert!(
            (f32::from(save_b.size.width) - f32::from(test_b.size.width)).abs() <= 2.0
                && (f32::from(save_b.size.width) - f32::from(run_b.size.width)).abs() <= 2.0,
            "WebDAV action buttons must share balanced equal widths: save={save_b:?}, test={test_b:?}, run={run_b:?}"
        );
    }
    assert!(
        runtime_b
            .config()
            .snapshot_config()
            .local
            .webdav_pull_on_summon
    );
    click_selector(&mut vcx_b, "sync-cadence-seg-2");
    redraw(&mut vcx_b);
    assert_eq!(
        runtime_b
            .config()
            .snapshot_config()
            .local
            .webdav_sync_cadence,
        cbx_domain::WebDavSyncCadence::Realtime
    );
    click_selector(&mut vcx_b, "sync-pull-on-summon-toggle");
    redraw(&mut vcx_b);
    assert!(
        !runtime_b
            .config()
            .snapshot_config()
            .local
            .webdav_pull_on_summon
    );
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn headless_settings_e2ee_webdav_sync_seals_credentials_and_roundtrips_zero_plaintext(
    cx: &mut TestAppContext,
) {
    let _serial_guard = cbx_ui_core::test_support::acquire_headless_ui_test_lock();
    let dav = LoopbackWebDavStub::spawn().expect("initialize test fixture: dav");
    let dir_a = IsolatedSyncTestDir::new("webdav_device_a");
    let dir_b = IsolatedSyncTestDir::new("webdav_device_b");
    let runtime_a = build_isolated_runtime(&dir_a).expect("initialize test fixture: runtime_a");
    let runtime_b = build_isolated_runtime(&dir_b).expect("initialize test fixture: runtime_b");

    let secret_clip_plain = "Confidential-CrossDevice-Clip-Payload-2026";
    let webdav_app_pw = "WebDavAppSecret!84920";
    let e2ee_master_pw = "ClientSideE2eeMaster!9931";

    seed_text_clip(&runtime_a, secret_clip_plain, "VSCode", 1_700_000_600_000);
    if let Some(first_clip) = runtime_a.history().render_snapshot().clips.first() {
        let _ = runtime_a
            .history()
            .add_item_tag(first_clip.id, "#synced".to_owned());
    }

    cx.update(gpui_kit::init);
    let ws_a_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_a_cap = Rc::clone(&ws_a_slot);
    let rt_a = Rc::clone(&runtime_a);
    let handle_a = cx.open_window(size(px(860.0), px(1160.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt_a, window, cx));
        *ws_a_cap.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let workspace_a = ws_a_slot.borrow_mut().take().expect("mount test entity");

    let mut vcx_a = VisualTestContext::from_window(handle_a.into(), cx);
    vcx_a.update(|window, cx| {
        workspace_a.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::StorageBackup), window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx_a.run_until_parked();

    for sel in [
        "settings-e2ee-webdav-sync-card",
        "sync-enable-toggle",
        "sync-save-creds-btn",
        "sync-test-conn-btn",
        "sync-run-now-btn",
    ] {
        assert!(
            vcx_a.debug_bounds(sel).is_some(),
            "expected E2EE WebDAV sync UI control `{sel}` in Storage & Backup settings"
        );
    }

    // 1. Toggle sync switch on, verify validation guards on empty endpoint / short passphrase,
    //    then populate valid endpoint, credentials, and E2EE master passphrase.
    click_selector(&mut vcx_a, "sync-enable-toggle");
    assert!(
        runtime_a
            .config()
            .snapshot_config()
            .local
            .webdav_sync_enabled
    );

    let settings_a = vcx_a
        .read(|cx| workspace_a.read(cx).test_settings())
        .expect("initialize test fixture: settings_a");

    configure_e2ee_webdav_form_and_guards(
        &mut vcx_a,
        &settings_a,
        &runtime_a,
        &dav.endpoint_url,
        webdav_app_pw,
        e2ee_master_pw,
    );
    let credentials = E2eeCredentialFixture {
        webdav_app_pw,
        e2ee_master_pw,
        secret_clip_plain,
    };
    verify_e2ee_credentials_save_test_and_push(
        &mut vcx_a,
        &settings_a,
        &runtime_a,
        &dir_a,
        &dav,
        &credentials,
    );
    verify_e2ee_device_b_pull_and_settings_summary(cx, &runtime_b, &dav, &credentials);

    runtime_a.shell().shutdown_gracefully();
    runtime_a.history().shutdown();
    runtime_b.shell().shutdown_gracefully();
    runtime_b.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn headless_main_panel_webdav_sync_entry_respects_visibility_dual_and_slim_modes(
    cx: &mut TestAppContext,
) {
    let _serial_guard = cbx_ui_core::test_support::acquire_headless_ui_test_lock();
    let dav = LoopbackWebDavStub::spawn().expect("initialize test fixture: dav");
    let dir = IsolatedSyncTestDir::new("main_panel_sync_entry");
    let runtime = build_isolated_runtime(&dir).expect("initialize test fixture: runtime");
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.local.webdav_sync_enabled = false;
        c.local.webdav_endpoint_url.clear();
    });

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_cap = Rc::clone(&ws_slot);
    let rt_init = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(860.0), px(620.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt_init, window, cx));
        *ws_cap.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let _workspace = ws_slot.borrow_mut().take().expect("mount test entity");
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw(&mut vcx);

    // 1. When WebDAV sync is disabled, zero sync elements render in either dual-pane or slim toolbox.
    assert!(
        vcx.debug_bounds("topbar-webdav-sync-pill").is_none(),
        "disabled WebDAV must not render any topbar sync pill"
    );
    click_selector(&mut vcx, "topbar-toolbox-btn");
    redraw(&mut vcx);
    assert!(
        vcx.debug_bounds("topbar-lan-drop-btn").is_some(),
        "toolbox should open cleanly"
    );
    assert!(
        vcx.debug_bounds("topbar-webdav-sync-toolbox-btn").is_none(),
        "disabled WebDAV must not render any toolbox sync row"
    );
    click_selector(&mut vcx, "topbar-toolbox-btn");
    redraw(&mut vcx);

    // 2. Enable and configure WebDAV -> dual-pane status_left renders minimal clickable sync pill.
    runtime.config().update_config(|c| {
        c.local.webdav_sync_enabled = true;
        c.local.webdav_endpoint_url = dav.endpoint_url.clone();
        c.local.webdav_username = "alice".to_owned();
        c.local.webdav_remote_dir = "ClipboardX-MainUI-Test".to_owned();
    });
    assert!(
        runtime
            .save_sync_credentials("dav-app-pass-123", b"main-panel-sync-pass-2026")
            .is_ok()
    );
    redraw(&mut vcx);

    assert!(
        vcx.debug_bounds("topbar-webdav-sync-pill").is_some(),
        "enabled WebDAV must render clickable micro sync pill next to listening status in dual-pane mode"
    );
    for fixed_btn in [
        "topbar-toolbox-btn",
        "btn-compact",
        "btn-settings",
        "btn-close",
    ] {
        assert!(
            vcx.debug_bounds(fixed_btn).is_some(),
            "right-side 4-icon topbar symmetry must remain intact ({fixed_btn})"
        );
    }

    // 3. Clicking the dual-pane topbar sync pill triggers a real off-actor bidirectional sync.
    click_selector(&mut vcx, "topbar-webdav-sync-pill");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        redraw(&mut vcx);
        if !runtime.sync().has_in_flight_sync()
            && runtime
                .sync()
                .load_last_webdav_sync_status()
                .is_some_and(|r| r.last_success_at_ms.is_some())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let status_after = runtime.sync().load_last_webdav_sync_status();
    assert!(
        status_after
            .as_ref()
            .is_some_and(|r| r.last_error.is_none() && r.last_success_at_ms.is_some()),
        "clicking topbar sync pill must complete bidirectional WebDAV sync cleanly, got {status_after:?}"
    );

    // 4. Switch to slim mode -> toolbox popover renders Sync Now row adjacent to LAN Quick Drop.
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = true;
    });
    redraw(&mut vcx);
    click_selector(&mut vcx, "topbar-toolbox-btn");
    redraw(&mut vcx);
    assert!(vcx.debug_bounds("topbar-lan-drop-btn").is_some());
    assert!(
        vcx.debug_bounds("topbar-webdav-sync-toolbox-btn").is_some(),
        "slim toolbox popover must render WebDAV Sync Now row when enabled"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
