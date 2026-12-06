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
