use super::*;
use std::ffi::{CStr, CString};
use thurm_ffi::*;

#[test]
fn ffi_undo_close_roundtrip_preserves_live_process_and_scrollback() {
    let env = Env::new("undo-close-ffi");
    let _d = env.start();

    let sock = CString::new(env.socket.to_str().unwrap()).unwrap();
    let name = CString::new("undo-e2e").unwrap();
    let mut err: *mut std::ffi::c_char = std::ptr::null_mut();
    let client = unsafe {
        thurm_connect_socket(
            sock.as_ptr(),
            std::ptr::null(),
            name.as_ptr(),
            None,
            None,
            std::ptr::null_mut(),
            &mut err,
        )
    };
    assert!(
        !client.is_null(),
        "connect failed: {:?}",
        if err.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned()
        }
    );
    assert!(unsafe { thurm_supports_undo_close(client) });

    let (ctl, _rx) = env.connect();
    let p1 = create(&ctl, &env.dir);
    let p2 = create(&ctl, &env.dir);
    wait_match(&ctl, p1, r"\$");
    wait_match(&ctl, p2, r"\$");

    // Run a distinctive echo in p1 so we verify scrollback & live shell survive quarantine.
    let marker = "UNDO_ROUNDTRIP_MARKER_7319";
    let cmd = format!("echo {marker}\r");
    send_until(&ctl, p1, cmd.as_bytes(), marker);

    // Close p1 and p2 as an undoable group via FFI.
    let group = [p1, p2];
    assert!(unsafe { thurm_close_panes_undoable(client, group.as_ptr(), group.len(), 120) });

    // Neither pane is listed while quarantined.
    let Response::Panes(listed) = ctl.request(Request::ListPanes).unwrap() else {
        panic!("expected Panes");
    };
    assert!(!listed.iter().any(|p| p.id == p1 || p.id == p2));

    // Undo via FFI restores both panes in order and returns their JSON PaneInfo array.
    let raw_json = unsafe { thurm_undo_close(client) };
    assert!(!raw_json.is_null());
    let json_str = unsafe { CStr::from_ptr(raw_json) }.to_str().unwrap().to_owned();
    unsafe { thurm_string_free(raw_json) };
    let restored: Vec<PaneInfo> = serde_json::from_str(&json_str).unwrap();
    assert_eq!(restored.iter().map(|p| p.id).collect::<Vec<_>>(), vec![p1, p2]);
    assert!(restored.iter().all(|p| p.alive));

    // Running shell in p1 still responds and still holds its scrollback marker.
    assert!(capture(&ctl, p1).contains(marker));
    let after = "UNDO_STILL_ALIVE_8421";
    let after_cmd = format!("echo {after}\r");
    send_until(&ctl, p1, after_cmd.as_bytes(), after);

    // Second undo returns NULL because stack is empty.
    assert!(unsafe { thurm_undo_close(client) }.is_null());

    unsafe { thurm_disconnect(client) };
}

#[test]
fn ffi_undo_close_after_queued_bulk_output_preserves_grid_and_suppresses_late_closed() {
    let env = Env::new("undo-close-bulk-race");
    let _d = env.start();

    let events = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let events_raw = std::sync::Arc::into_raw(events.clone()) as *mut std::ffi::c_void;
    unsafe extern "C" fn on_event(ctx: *mut std::ffi::c_void, json: *const std::ffi::c_char) {
        let log = unsafe { &*(ctx as *const parking_lot::Mutex<Vec<String>>) };
        let s = unsafe { CStr::from_ptr(json) }.to_string_lossy().into_owned();
        log.lock().push(s);
    }

    let sock = CString::new(env.socket.to_str().unwrap()).unwrap();
    let name = CString::new("undo-bulk-e2e").unwrap();
    let mut err: *mut std::ffi::c_char = std::ptr::null_mut();
    let client = unsafe {
        thurm_connect_socket(
            sock.as_ptr(),
            std::ptr::null(),
            name.as_ptr(),
            Some(on_event),
            None,
            events_raw,
            &mut err,
        )
    };
    assert!(!client.is_null());

    let (ctl, _rx) = env.connect();
    let p1 = create(&ctl, &env.dir);
    let p2 = create(&ctl, &env.dir);
    wait_match(&ctl, p1, r"\$");
    wait_match(&ctl, p2, r"\$");

    // Subscribe to p1 via FFI (warm limit 1 so switching/evicting could hit bulk/warm paths).
    unsafe {
        thurm_set_warm_limit(client, 1);
        thurm_subscribe(client, p1);
    }
    let marker = "BULK_SURVIVAL_9912";
    let flood = format!("seq 1 400; echo {marker}\r");
    send_until(&ctl, p1, flood.as_bytes(), marker);

    // Wait for FFI grid to observe initial attach/output, then immediately undoable-close + undo-close + re-subscribe.
    let mut info = unsafe { std::mem::zeroed::<thurm_grid_info>() };
    let mut cells: *const thurm_cell = std::ptr::null();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !unsafe { thurm_grid_lock(client, p1, &mut info, &mut cells) } {
        assert!(Instant::now() < deadline, "p1 never attached");
        std::thread::sleep(Duration::from_millis(10));
    }
    unsafe { thurm_grid_unlock(client, p1) };

    assert!(unsafe { thurm_close_pane_undoable(client, p1, 120) });
    let raw_json = unsafe { thurm_undo_close(client) };
    assert!(!raw_json.is_null());
    unsafe { thurm_string_free(raw_json) };

    events.lock().clear();
    unsafe { thurm_subscribe(client, p1) };

    let after = "POST_UNDO_LIVE_4455";
    let after_cmd = format!("echo {after}\r");
    send_until(&ctl, p1, after_cmd.as_bytes(), after);

    // Synchronize via Ping and confirm p1's FFI grid stays live with the post-undo output.
    let ping = CString::new(r#""Ping""#).unwrap();
    let ping_ptr = unsafe { thurm_request_timeout(client, ping.as_ptr(), 5000) };
    unsafe { thurm_string_free(ping_ptr) };

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_live = false;
    while Instant::now() < deadline {
        if unsafe { thurm_grid_lock(client, p1, &mut info, &mut cells) } {
            let mut screen = String::new();
            for r in 0..info.rows as usize {
                for c_idx in 0..info.cols as usize {
                    let ch = unsafe { (*cells.add(r * info.cols as usize + c_idx)).ch };
                    if let Some(ch) = char::from_u32(ch) {
                        screen.push(ch);
                    }
                }
            }
            unsafe { thurm_grid_unlock(client, p1) };
            if screen.contains(after) {
                saw_live = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_live, "restored pane grid did not stay live");
    assert!(
        !events
            .lock()
            .iter()
            .any(|e| e.contains(&format!("\"PaneClosed\":{{\"pane\":{p1}}}"))),
        "stale PaneClosed for {p1} leaked after undo restore: {:?}",
        *events.lock()
    );

    // A genuine subsequent close on the restored pane MUST emit Event::PaneClosed and tear
    // down the FFI grid (proving there is no double-suppression / zombie pane).
    assert!(matches!(ctl.request(Request::ClosePane { pane: p1 }), Ok(Response::Ok)));
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_real_close = false;
    while Instant::now() < deadline {
        if events
            .lock()
            .iter()
            .any(|e| e.contains(&format!("\"PaneClosed\":{{\"pane\":{p1}}}")))
        {
            if unsafe { thurm_grid_lock(client, p1, &mut info, &mut cells) } {
                unsafe { thurm_grid_unlock(client, p1) };
            } else {
                saw_real_close = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_real_close,
        "genuine post-restore PaneClosed did not reach FFI or clear grid: {:?}",
        *events.lock()
    );

    unsafe { thurm_disconnect(client) };
    drop(unsafe { std::sync::Arc::from_raw(events_raw as *const parking_lot::Mutex<Vec<String>>) });
}
