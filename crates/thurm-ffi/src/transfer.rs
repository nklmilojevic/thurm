//! Files to and from a host for the app (`thurm_upload`, `thurm_download`): each runs on a
//! thread of its own and reports through a callback. See `thurm.h`.

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::json;
use thurm_proto::UploadDestination;
use thurm_remote::transfer::{
    self, Cancel, Downloaded, Progress, TransferError, TransferErrorKind, Upload, UploadOptions,
};

use crate::{Ctx, client_ref, opt_str, thurm_client};

pub type thurm_transfer_cb = Option<unsafe extern "C" fn(ctx: *mut c_void, json: *const c_char)>;

static RUNNING: Mutex<Option<HashMap<u64, Cancel>>> = Mutex::new(None);
static NEXT: AtomicU64 = AtomicU64::new(1);

fn report(cb: thurm_transfer_cb, ctx: Ctx, value: serde_json::Value) {
    if let (Some(cb), Ok(s)) = (cb, std::ffi::CString::new(value.to_string())) {
        unsafe { cb(ctx.0, s.as_ptr()) };
    }
}

/// Reports progress on the first update, whenever `total` changes, on completion, and at most
/// once every 50 ms for ordinary intermediate updates so fast transfers never flood the UI thread.
fn progress(cb: thurm_transfer_cb, ctx: Ctx) -> impl FnMut(Progress) {
    progress_with(move |p| {
        report(cb, ctx, json!({ "done": p.done, "total": p.total }));
    })
}

fn progress_with(mut emit: impl FnMut(Progress)) -> impl FnMut(Progress) {
    let mut last_emit: Option<Instant> = None;
    let mut last_total: Option<u64> = None;
    move |p: Progress| {
        let now = Instant::now();
        let first_or_boundary =
            last_emit.is_none() || p.done == p.total || last_total != Some(p.total);
        if !first_or_boundary
            && last_emit.is_some_and(|t| now.duration_since(t) < Duration::from_millis(50))
        {
            return;
        }
        last_emit = Some(now);
        last_total = Some(p.total);
        emit(p);
    }
}

fn finished(error: Option<&TransferError>) -> serde_json::Value {
    json!({
        "finished": true,
        "cancelled": matches!(error, Some(TransferError::Cancelled)),
        "unsupported": matches!(error, Some(TransferError::Unsupported)),
        "folder": matches!(error, Some(TransferError::Folder(_))),
        "not_found": matches!(error, Some(TransferError::NotFound(_))),
        "partial_publish": error.is_some_and(TransferError::has_partial_publish_detail),
        "error": error.map(|e| e.to_string()),
        "error_kind": error.and_then(TransferError::kind).map(TransferErrorKind::as_str),
    })
}

/// Runs `work` on a thread with a new transfer id it can be cancelled by; 0 when no thread
/// could start (the callback has then said so).
fn start(
    cb: thurm_transfer_cb,
    ctx: Ctx,
    work: impl FnOnce(&Cancel) -> serde_json::Value + Send + 'static,
) -> u64 {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let cancel = Cancel::default();
    RUNNING
        .lock()
        .get_or_insert_with(HashMap::new)
        .insert(id, cancel.clone());
    let spawned = std::thread::Builder::new()
        .name(format!("transfer-{id}"))
        .spawn(move || {
            let done = work(&cancel);
            if let Some(m) = RUNNING.lock().as_mut() {
                m.remove(&id);
            }
            report(cb, ctx, done);
        });
    if let Err(e) = spawned {
        if let Some(m) = RUNNING.lock().as_mut() {
            m.remove(&id);
        }
        report(
            cb,
            ctx,
            finished(Some(&TransferError::Local(format!(
                "cannot start the transfer: {e}"
            )))),
        );
        return 0;
    }
    id
}

fn cancel(id: u64) {
    if let Some(c) = RUNNING.lock().as_ref().and_then(|m| m.get(&id)) {
        c.cancel();
    }
}

#[derive(Deserialize)]
struct FileSpec {
    path: PathBuf,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadOptionsPayload {
    files: Vec<FileSpec>,
    #[serde(default)]
    destination: UploadDestination,
    #[serde(default)]
    allow_folders: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum UploadPayload {
    Files(Vec<FileSpec>),
    WithOptions(UploadOptionsPayload),
}

/// The connection and its stream opener, for a thread to use after the call returns.
fn host_of(
    c: &thurm_client,
) -> Result<
    (
        std::sync::Arc<::thurm_client::Client>,
        std::sync::Arc<dyn ::thurm_client::stream::StreamOpener>,
    ),
    String,
> {
    let opener = c
        .opener
        .clone()
        .ok_or("this connection carries no file transfers")?;
    Ok((c.client.clone(), opener))
}

/// Sends files (and optionally folders) to `pane`'s host as one batch: `files_json` is either a
/// legacy array of `{"path": ...}` (with optional `"name"`) or an object
/// `{"destination": "pane_cwd"|"drops", "allow_folders": bool, "files": [...]}`. Returns the
/// transfer's id (for `thurm_upload_cancel`), or 0 when it could not start; either way `cb` hears
/// the end: on the transfer's thread, or for a 0, on the calling thread before this returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_upload(
    client: *mut thurm_client,
    pane: u64,
    files_json: *const c_char,
    cb: thurm_transfer_cb,
    ctx: *mut c_void,
) -> u64 {
    let ctx = Ctx(ctx);
    let fail = |e: String| {
        report(cb, ctx, finished(Some(&TransferError::Local(e))));
        0
    };
    let Some(c) = (unsafe { client_ref(client) }) else {
        return fail("not connected".into());
    };
    let payload: UploadPayload = match unsafe { opt_str(files_json) }.map(serde_json::from_str) {
        Some(Ok(payload)) => payload,
        Some(Err(e)) => return fail(format!("bad file list: {e}")),
        None => return fail("no file list".into()),
    };
    let (specs, options) = match payload {
        UploadPayload::Files(specs) => (specs, UploadOptions::default()),
        UploadPayload::WithOptions(UploadOptionsPayload {
            files,
            destination,
            allow_folders,
        }) => (
            files,
            UploadOptions {
                destination,
                allow_folders,
            },
        ),
    };
    let files: Vec<Upload> = specs
        .into_iter()
        .map(|s| match s.name {
            Some(name) => Upload::Named { name, path: s.path },
            None => Upload::Path(s.path),
        })
        .collect();
    let (client, opener) = match host_of(c) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    start(cb, ctx, move |cancel| {
        let sent = transfer::upload_on_with_options(
            &client,
            opener.as_ref(),
            pane,
            &files,
            options,
            cancel,
            progress(cb, ctx),
        );
        finished(sent.as_ref().err())
    })
}

/// Stops upload `id`: nothing it sent is kept, and nothing is typed, if the daemon hears it
/// before the batch is complete. Once the paths are typed it is too late; the final callback
/// says what happened.
#[unsafe(no_mangle)]
pub extern "C" fn thurm_upload_cancel(id: u64) {
    cancel(id);
}

/// Fetches the file at `path` (as `pane` sees it) into `dest`, replacing what is there (use
/// `thurm_download_to_folder` for a folder others write to). With `if_version` (or NULL)
/// still the file's version, writes nothing (`"not_modified": true`). A file over `max_bytes`
/// (0 for no limit) is refused. The final callback carries `"info"`: the file's `name`, `path`,
/// `size`, `modified` and `version`. Returns the transfer's id, or 0 when it could not start
/// (the final callback then came on the calling thread, before this returns).
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_download(
    client: *mut thurm_client,
    pane: u64,
    path: *const c_char,
    dest: *const c_char,
    if_version: *const c_char,
    max_bytes: u64,
    cb: thurm_transfer_cb,
    ctx: *mut c_void,
) -> u64 {
    let ctx = Ctx(ctx);
    let fail = |e: String| {
        report(cb, ctx, finished(Some(&TransferError::Local(e))));
        0
    };
    let Some(c) = (unsafe { client_ref(client) }) else {
        return fail("not connected".into());
    };
    let (Some(path), Some(dest)) = (unsafe { opt_str(path) }, unsafe { opt_str(dest) }) else {
        return fail("no path".into());
    };
    let (path, dest) = (path.to_owned(), PathBuf::from(dest));
    let if_version = unsafe { opt_str(if_version) }.map(str::to_owned);
    let max = (max_bytes > 0).then_some(max_bytes);
    let (client, opener) = match host_of(c) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    start(cb, ctx, move |cancel| {
        let got = transfer::download_on(
            &client,
            opener.as_ref(),
            pane,
            &path,
            &dest,
            if_version.as_deref(),
            max,
            cancel,
            progress(cb, ctx),
        );
        match got {
            Ok(Downloaded::Saved(info)) | Ok(Downloaded::NotModified(info)) => saved(&info),
            Err(e) => finished(Some(&e)),
        }
    })
}

/// The final callback of a download that ended well, with what it fetched.
fn saved(info: &thurm_proto::DownloadInfo) -> serde_json::Value {
    let mut done = finished(None);
    done["not_modified"] = json!(info.not_modified);
    done["info"] = json!({
        "name": info.name,
        "path": info.path,
        "size": info.size,
        "modified": info.modified,
        "version": info.version,
    });
    done
}

/// Fetches the file at `path` (as `pane` sees it) into the folder `dir` as `name` (or
/// `name 2`… when taken): written in a private folder of its own there, then moved in by a
/// rename that never replaces a file, so nothing already in `dir` is touched. The final
/// callback's `saved_to` is where it went. Cancel with `thurm_download_cancel`. Returns the
/// transfer's id, or 0 when it could not start (the final callback then came on the calling
/// thread, before this returns).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_download_to_folder(
    client: *mut thurm_client,
    pane: u64,
    path: *const c_char,
    dir: *const c_char,
    name: *const c_char,
    cb: thurm_transfer_cb,
    ctx: *mut c_void,
) -> u64 {
    let ctx = Ctx(ctx);
    let fail = |e: String| {
        report(cb, ctx, finished(Some(&TransferError::Local(e))));
        0
    };
    let Some(c) = (unsafe { client_ref(client) }) else {
        return fail("not connected".into());
    };
    let (Some(path), Some(dir)) = (unsafe { opt_str(path) }, unsafe { opt_str(dir) }) else {
        return fail("no path".into());
    };
    let name = unsafe { opt_str(name) }.unwrap_or_default().to_owned();
    let (path, dir) = (path.to_owned(), PathBuf::from(dir));
    let (client, opener) = match host_of(c) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    start(cb, ctx, move |cancel| {
        match transfer::download_to_folder_on(
            &client,
            opener.as_ref(),
            pane,
            &path,
            &dir,
            &name,
            cancel,
            progress(cb, ctx),
        ) {
            Ok((info, dest)) => {
                let mut done = saved(&info);
                done["saved_to"] = json!(dest.to_string_lossy());
                done
            }
            Err(e) => finished(Some(&e)),
        }
    })
}

/// Stops download `id` while under way: what it wrote beside its destination is deleted, and a
/// file already at the destination is left as it was. A download already moved into place
/// stays; the final callback says so.
#[unsafe(no_mangle)]
pub extern "C" fn thurm_download_cancel(id: u64) {
    cancel(id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finished_json_emits_error_kind_for_structured_errors() {
        let ok = finished(None);
        assert_eq!(ok["finished"], json!(true));
        assert_eq!(ok["error_kind"], serde_json::Value::Null);

        let cases = [
            (
                TransferError::Local("a.txt changed since it was chosen".into()),
                "file_changed",
            ),
            (
                TransferError::Remote("not enough free space for a.txt".into()),
                "no_space",
            ),
            (
                TransferError::Remote("connection to thurmd lost".into()),
                "disconnected",
            ),
            (
                TransferError::Remote("This terminal has closed.".into()),
                "terminal_closed",
            ),
        ];
        for (err, expected) in cases {
            let v = finished(Some(&err));
            assert_eq!(v["error_kind"], json!(expected));
            assert_eq!(v["partial_publish"], json!(false));
        }

        let partial = finished(Some(&TransferError::Remote(
            "This terminal has closed. (2 already published in working directory: a.txt, folder)"
                .into(),
        )));
        assert_eq!(partial["error_kind"], json!("terminal_closed"));
        assert_eq!(partial["partial_publish"], json!(true));
        assert_eq!(
            partial["error"],
            json!(
                "This terminal has closed. (2 already published in working directory: a.txt, folder)"
            )
        );

        let generic = finished(Some(&TransferError::Remote("permission denied".into())));
        assert_eq!(generic["error_kind"], serde_json::Value::Null);
        assert_eq!(generic["partial_publish"], json!(false));
    }

    #[test]
    fn transfers_fail_cleanly_when_client_has_no_stream_opener() {
        use std::ffi::CStr;
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, Response, ServerMessage, codec};

        let (ours, mut peer) = UnixStream::pair().unwrap();
        let srv = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            let msg = ServerMessage::Response {
                id: hello.id,
                result: Ok(Response::Hello {
                    version: thurm_proto::PROTOCOL_VERSION,
                    daemon_pid: 1,
                    restored: false,
                    build: "test".into(),
                    capabilities: thurm_proto::CAPABILITIES
                        .iter()
                        .map(|c| (*c).to_owned())
                        .collect(),
                }),
            };
            peer.write_all(&codec::encode(&msg).unwrap()).unwrap();
            let _ = codec::read_frame(&mut peer);
        });
        let client = crate::new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
            let c = ::thurm_client::Client::from_stream(ours, "test", false, &[], on_ev, on_disc)
                .map_err(|e| e.to_string())?;
            Ok((c, None))
        })
        .unwrap();

        struct Capture {
            events: std::sync::Mutex<Vec<serde_json::Value>>,
        }
        unsafe extern "C" fn on_cb(ctx: *mut c_void, json: *const c_char) {
            let cap = unsafe { &*(ctx as *const Capture) };
            let s = unsafe { CStr::from_ptr(json) }.to_str().unwrap();
            cap.events
                .lock()
                .unwrap()
                .push(serde_json::from_str(s).unwrap());
        }

        let cap = Capture {
            events: std::sync::Mutex::new(Vec::new()),
        };
        let ctx = (&cap as *const Capture).cast_mut().cast::<c_void>();

        let up_id = unsafe {
            thurm_upload(
                client,
                1,
                c"[{\"path\":\"/tmp/nonexistent\"}]".as_ptr(),
                Some(on_cb),
                ctx,
            )
        };
        assert_eq!(up_id, 0);

        let dl_id = unsafe {
            thurm_download(
                client,
                1,
                c"a.txt".as_ptr(),
                c"/tmp/out.txt".as_ptr(),
                std::ptr::null(),
                0,
                Some(on_cb),
                ctx,
            )
        };
        assert_eq!(dl_id, 0);

        let df_id = unsafe {
            thurm_download_to_folder(
                client,
                1,
                c"a.txt".as_ptr(),
                c"/tmp".as_ptr(),
                c"out.txt".as_ptr(),
                Some(on_cb),
                ctx,
            )
        };
        assert_eq!(df_id, 0);

        let events = cap.events.lock().unwrap();
        assert_eq!(events.len(), 3);
        for ev in events.iter() {
            assert_eq!(ev["finished"], json!(true));
            assert_eq!(ev["error"], json!("this connection carries no file transfers"));
        }
        drop(events);

        unsafe { crate::thurm_disconnect(client) };
        srv.join().unwrap();
    }

    #[test]
    fn upload_payload_rejects_unknown_option_keys_and_preserves_legacy_array() {
        // Legacy array still parses.
        let legacy: UploadPayload =
            serde_json::from_str(r#"[{"path":"/tmp/a.txt"}]"#).expect("legacy array must parse");
        assert!(matches!(legacy, UploadPayload::Files(v) if v.len() == 1));

        // Valid options object with defaults omitted parses with Drops / allow_folders=false.
        let defaults: UploadPayload = serde_json::from_str(r#"{"files":[{"path":"/tmp/a.txt"}]}"#)
            .expect("options object with defaults must parse");
        assert!(matches!(
            defaults,
            UploadPayload::WithOptions(UploadOptionsPayload {
                destination: UploadDestination::Drops,
                allow_folders: false,
                ..
            })
        ));

        // Misspelled `destination` key MUST be rejected instead of silently defaulting to Drops.
        let err = serde_json::from_str::<UploadPayload>(
            r#"{"destinaton":"pane_cwd","allow_folders":true,"files":[{"path":"/tmp/a.txt"}]}"#,
        )
        .err()
        .expect("unknown option key must fail deserialization");
        let _ = err;
    }

    #[test]
    fn progress_throttles_fast_intermediate_updates_and_emits_boundaries() {
        let emitted = std::cell::RefCell::new(Vec::<(u64, u64)>::new());
        let mut cb = progress_with(|p| emitted.borrow_mut().push((p.done, p.total)));

        // First update emits immediately.
        cb(Progress {
            done: 0,
            total: 10 * 1024 * 1024,
        });
        // Rapid multi-MiB intermediate updates within <50ms must be suppressed.
        for mb in 1..=9 {
            cb(Progress {
                done: mb * 1024 * 1024,
                total: 10 * 1024 * 1024,
            });
        }
        assert_eq!(*emitted.borrow(), vec![(0, 10 * 1024 * 1024)]);

        // Total change emits immediately.
        cb(Progress {
            done: 9 * 1024 * 1024,
            total: 12 * 1024 * 1024,
        });
        assert_eq!(
            *emitted.borrow(),
            vec![(0, 10 * 1024 * 1024), (9 * 1024 * 1024, 12 * 1024 * 1024)]
        );

        // Completion emits immediately even within <50ms.
        cb(Progress {
            done: 12 * 1024 * 1024,
            total: 12 * 1024 * 1024,
        });
        assert_eq!(
            *emitted.borrow(),
            vec![
                (0, 10 * 1024 * 1024),
                (9 * 1024 * 1024, 12 * 1024 * 1024),
                (12 * 1024 * 1024, 12 * 1024 * 1024),
            ]
        );
    }
}
