use super::*;

#[test]
fn concurrent_xtest_probes_survive_display_teardown() {
    if !has_display_env() {
        return;
    }
    // Keep the server generation stable when the last worker drops its connection.
    let session = ProbeDisplay::open().expect("configured X11 server");
    let expected = session.supports_xtest();
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                start.wait();
                for _ in 0..128 {
                    assert_eq!(probe_x11_and_xtest(true), (true, expected));
                }
            });
        }
    });
    assert!(is_owned_x11_display(session.dpy));
    assert_eq!(probe_x11_and_xtest(false), (true, false));
    assert_eq!(probe_x11_and_xtest(true), (true, expected));
}

#[test]
fn counterexample_x11_error_filter_never_swallows_foreign_displays_or_bad_length() {
    let fake_owned = std::ptr::without_provenance_mut::<c_void>(0xCB10_0001);
    let fake_foreign = std::ptr::without_provenance_mut::<c_void>(0x9999_0002);

    register_owned_x11_display(fake_owned);
    assert!(is_owned_x11_display(fake_owned));
    assert!(!is_owned_x11_display(fake_foreign));

    // Benign transient errors on ClipboardX's own Display* are absorbed.
    for benign in [3u8, 5, 8, 9, 10] {
        assert!(should_swallow_x11_async_error(true, benign));
        // Same errors on GPUI/foreign Display* connections MUST NOT be swallowed!
        assert!(!should_swallow_x11_async_error(false, benign));
    }

    // BadLength(16) and BadValue(2) are protocol framing bugs and MUST NEVER be swallowed!
    assert!(!should_swallow_x11_async_error(true, 16));
    assert!(!should_swallow_x11_async_error(true, 2));

    unregister_owned_x11_display(fake_owned);
    assert!(!is_owned_x11_display(fake_owned));
}
