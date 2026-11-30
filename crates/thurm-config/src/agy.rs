//! Antigravity (`agy`) session directory resolution and subagent hook filtering.
//!
//! Antigravity invokes `SessionStart`, `PreInvocation`, and `Stop` hooks for every subagent as well
//! as the root conversation, and omits parent/root metadata fields in some hook payloads. Filtering
//! subagent hooks here keeps the pane bound to the root conversation's `session_id`, title
//! annotations, and transcript stream while still allowing `SessionStart` to inject `THURM_PANE_ID`.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

#[cfg(unix)]
const MAX_LOCK_PROBES: usize = 16_384;
#[cfg(unix)]
const MAX_DIR_ENTRIES: usize = 65_536;
const MAX_TRANSCRIPT_INSPECT_LINES: usize = 10;
const MAX_TRANSCRIPT_LINE_BYTES: usize = 1024 * 1024;
const MAX_TRANSCRIPT_SCAN_BYTES: usize = 4 * 1024 * 1024;

/// Rejects empty, relative, or traversal-capable session IDs before building paths.
pub fn safe_agy_session_id(session_id: Option<&str>) -> Option<&str> {
    let id = session_id?.trim();
    if id.is_empty()
        || id == "."
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.contains('\0')
    {
        return None;
    }
    Some(id)
}

/// Resolves Antigravity's app-data directory from a transcript/annotation path hint or `$HOME`.
pub fn agy_app_dir(path_hint: Option<&str>) -> Option<PathBuf> {
    let home = default_home();
    agy_app_dir_with_home(path_hint, home.as_deref())
}

/// Like [`agy_app_dir`], using an explicit `home` directory when `path_hint` lacks a
/// `brain`/`annotations` ancestor.
pub fn agy_app_dir_with_home(path_hint: Option<&str>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = path_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|p| {
            Path::new(p)
                .ancestors()
                .find(|a| {
                    matches!(
                        a.file_name().and_then(|n| n.to_str()),
                        Some("brain" | "annotations")
                    )
                })
                .and_then(Path::parent)
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
        })
    {
        return Some(dir);
    }
    let home = home?;
    let cli = home.join(".gemini/antigravity-cli");
    if cli.is_dir() {
        return Some(cli);
    }
    let app = home.join(".gemini/antigravity");
    if app.is_dir() {
        return Some(app);
    }
    Some(cli)
}

fn default_home() -> Option<PathBuf> {
    dirs::home_dir().or_else(|| {
        std::env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    })
}

/// Returns `true` when an Antigravity (`agy`) hook invocation belongs to a subagent rather than
/// the root conversation.
pub fn is_agy_subagent(
    payload: Option<&Value>,
    event: &str,
    session_id: Option<&str>,
    message: Option<&str>,
    transcript_path: Option<&str>,
) -> bool {
    let home = default_home();
    is_agy_subagent_with_home(
        payload,
        event,
        session_id,
        message,
        transcript_path,
        home.as_deref(),
    )
}

fn str_field<'a>(p: &'a Value, key: &str) -> Option<&'a str> {
    p.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Like [`is_agy_subagent`], with an explicit `home` directory for isolated testing.
pub fn is_agy_subagent_with_home(
    payload: Option<&Value>,
    _event: &str,
    session_id: Option<&str>,
    message: Option<&str>,
    transcript_path: Option<&str>,
    home: Option<&Path>,
) -> bool {

    let payload_id = payload.and_then(|p| {
        str_field(p, "session_id")
            .or_else(|| str_field(p, "conversationId"))
            .or_else(|| str_field(p, "conversation_id"))
            .or_else(|| str_field(p, "sessionID"))
    });
    let caller_non_empty = session_id.is_some_and(|s| !s.trim().is_empty());
    let effective_id = if caller_non_empty {
        safe_agy_session_id(session_id)
    } else {
        safe_agy_session_id(payload_id)
    };
    let safe_payload_id = safe_agy_session_id(payload_id);

    // Tier (a): explicit subagent metadata in the hook payload.
    if let Some(p) = payload {
        if str_field(p, "parentConversationId").is_some()
            || str_field(p, "parent_conversation_id").is_some()
        {
            return true;
        }
        if let Some(r) =
            str_field(p, "rootConversationId").or_else(|| str_field(p, "root_conversation_id"))
            && (effective_id.is_some_and(|id| r != id)
                || safe_payload_id.is_some_and(|id| r != id))
        {
            return true;
        }
        if let Some(src) =
            str_field(p, "trajectorySource").or_else(|| str_field(p, "trajectory_source"))
            && src.to_ascii_uppercase().contains("SUBAGENT")
        {
            return true;
        }
    }

    // Tier (b): live `presence/<id>.lock` flock probe on Unix.
    if let Some(is_subagent) = probe_presence(transcript_path, effective_id, home) {
        return is_subagent;
    }

    // Tier (c): fallback when `presence/` is absent or no lock is held.
    let has_user_input = message.is_some_and(|s| !s.trim().is_empty())
        || payload.is_some_and(|p| {
            str_field(p, "lastUserInput").is_some()
                || str_field(p, "last_user_input").is_some()
                || str_field(p, "prompt").is_some()
                || str_field(p, "message").is_some()
        });
    if has_user_input {
        return false;
    }

    let candidate = transcript_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let id = effective_id?;
            let app_dir = agy_app_dir_with_home(None, home)?;
            Some(
                app_dir
                    .join("brain")
                    .join(id)
                    .join(".system_generated/logs/transcript.jsonl"),
            )
        });
    let Some(path) = candidate else {
        return false;
    };
    transcript_lacks_user_input(&path)
}

fn line_contains_user_input_needle(bytes: &[u8]) -> bool {
    const COMPACT: &[u8] = b"\"type\":\"USER_INPUT\"";
    const SPACED: &[u8] = b"\"type\": \"USER_INPUT\"";
    bytes.windows(COMPACT.len()).any(|w| w == COMPACT)
        || bytes.windows(SPACED.len()).any(|w| w == SPACED)
}

fn transcript_lacks_user_input(path: &Path) -> bool {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let Ok(file) = opts.open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }

    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut tail = Vec::new();
    let mut total_bytes: usize = 0;
    let mut saw_non_empty = false;
    let mut has_user_input_entry = false;
    let mut hit_scan_cap = false;
    let mut lines_inspected: usize = 0;

    'lines: while lines_inspected < MAX_TRANSCRIPT_INSPECT_LINES {
        buf.clear();
        tail.clear();
        let mut oversized = false;
        let mut oversized_non_ws = false;
        let mut saw_eof = false;
        let mut saw_newline = false;

        loop {
            if total_bytes >= MAX_TRANSCRIPT_SCAN_BYTES {
                hit_scan_cap = true;
                break;
            }
            let chunk = match reader.fill_buf() {
                Ok(c) => c,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            };
            if chunk.is_empty() {
                saw_eof = true;
                break;
            }
            let scan_rem = MAX_TRANSCRIPT_SCAN_BYTES - total_bytes;
            let nl_pos = chunk.iter().position(|&b| b == b'\n');
            let take_len = match nl_pos {
                Some(pos) => (pos + 1).min(scan_rem),
                None => chunk.len().min(scan_rem),
            };
            let slice = &chunk[..take_len];
            let finished_line = nl_pos.is_some_and(|pos| pos < scan_rem);

            if !oversized && buf.len() + slice.len() <= MAX_TRANSCRIPT_LINE_BYTES {
                buf.extend_from_slice(slice);
            } else {
                if !oversized {
                    oversized = true;
                    oversized_non_ws = buf.iter().any(|b| !b.is_ascii_whitespace());
                    if line_contains_user_input_needle(&buf) {
                        has_user_input_entry = true;
                        saw_non_empty = true;
                        reader.consume(take_len);
                        break 'lines;
                    }
                    let keep = buf.len().min(31);
                    tail.extend_from_slice(&buf[buf.len() - keep..]);
                    buf.clear();
                }
                oversized_non_ws |= slice.iter().any(|b| !b.is_ascii_whitespace());
                tail.extend_from_slice(slice);
                if line_contains_user_input_needle(&tail) {
                    has_user_input_entry = true;
                    saw_non_empty = true;
                    reader.consume(take_len);
                    break 'lines;
                }
                if tail.len() > 31 {
                    let drop_n = tail.len() - 31;
                    tail.drain(..drop_n);
                }
            }

            total_bytes += take_len;
            reader.consume(take_len);

            if finished_line {
                saw_newline = true;
                break;
            }
            if total_bytes >= MAX_TRANSCRIPT_SCAN_BYTES {
                hit_scan_cap = true;
                break;
            }
        }

        if oversized {
            if oversized_non_ws {
                saw_non_empty = true;
            }
            lines_inspected += 1;
            if hit_scan_cap || saw_eof {
                break;
            }
            continue;
        }

        if buf.is_empty() && saw_eof {
            break;
        }

        let line_lossy = String::from_utf8_lossy(&buf);
        let line = line_lossy.trim();
        lines_inspected += 1;
        if line.is_empty() {
            if saw_eof || (hit_scan_cap && !saw_newline) {
                break;
            }
            continue;
        }
        saw_non_empty = true;

        let is_user_input = match serde_json::from_str::<Value>(line) {
            Ok(v) => v.get("type").and_then(Value::as_str) == Some("USER_INPUT"),
            Err(_) => line_contains_user_input_needle(line.as_bytes()),
        };
        if is_user_input {
            has_user_input_entry = true;
            break;
        }
        if hit_scan_cap || saw_eof {
            break;
        }
    }

    if !has_user_input_entry && hit_scan_cap {
        return false;
    }
    saw_non_empty && !has_user_input_entry
}

/// Probes `<app_dir>/presence` for live `LOCK_EX` holds.
/// Returns `Some(false)` for a live root conversation, `Some(true)` for a subagent when another
/// lock is held, or `None` when `presence/` is unavailable or no lock is held.
#[cfg(unix)]
fn probe_presence(
    transcript_path: Option<&str>,
    effective_id: Option<&str>,
    home: Option<&Path>,
) -> Option<bool> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};

    fn open_nofollow(path: &CStr, flags: libc::c_int) -> Option<OwnedFd> {
        for _ in 0..3 {
            let fd = unsafe { libc::open(path.as_ptr(), flags) };
            if fd >= 0 {
                return Some(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let err = std::io::Error::last_os_error().raw_os_error();
            if err != Some(libc::EINTR) {
                return None;
            }
        }
        None
    }

    fn openat_nofollow(dir_fd: RawFd, name: &CStr, flags: libc::c_int) -> Option<OwnedFd> {
        for _ in 0..3 {
            let fd = unsafe { libc::openat(dir_fd, name.as_ptr(), flags) };
            if fd >= 0 {
                return Some(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let err = std::io::Error::last_os_error().raw_os_error();
            if err != Some(libc::EINTR) {
                return None;
            }
        }
        None
    }

    fn is_regular_file(fd: RawFd) -> bool {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return false;
        }
        (st.st_mode & libc::S_IFMT) == libc::S_IFREG
    }

    fn is_flock_held(fd: RawFd) -> bool {
        for _ in 0..3 {
            if unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) } == 0 {
                return false;
            }
            let err = std::io::Error::last_os_error().raw_os_error();
            if err == Some(libc::EINTR) {
                continue;
            }
            return err == Some(libc::EWOULDBLOCK) || err == Some(libc::EAGAIN);
        }
        false
    }

    let app_dir = agy_app_dir_with_home(transcript_path, home)?;
    let presence = app_dir.join("presence");
    let c_presence = CString::new(presence.as_os_str().as_bytes()).ok()?;
    let presence_fd = open_nofollow(
        &c_presence,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )?;

    let self_lock_name = effective_id.map(|id| format!("{id}.lock"));
    if let Some(ref self_name) = self_lock_name
        && let Ok(c_name) = CString::new(self_name.as_bytes())
        && let Some(fd) = openat_nofollow(
            presence_fd.as_raw_fd(),
            &c_name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    {
        if is_regular_file(fd.as_raw_fd()) && is_flock_held(fd.as_raw_fd()) {
            return Some(false);
        }
        drop(fd);
    }

    struct DirStream(*mut libc::DIR);

    impl Drop for DirStream {
        fn drop(&mut self) {
            unsafe { libc::closedir(self.0) };
        }
    }

    let dup_fd = unsafe { libc::fcntl(presence_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return None;
    }
    let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
    if dir_ptr.is_null() {
        unsafe { libc::close(dup_fd) };
        return None;
    }
    let _dir = DirStream(dir_ptr);

    let mut dir_entries = 0usize;
    let mut lock_probes = 0usize;
    loop {
        if dir_entries >= MAX_DIR_ENTRIES {
            break;
        }
        let ent = unsafe { libc::readdir(dir_ptr) };
        if ent.is_null() {
            break;
        }
        dir_entries += 1;
        let c_name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = c_name.to_bytes();
        if bytes == b"." || bytes == b".." || !bytes.ends_with(b".lock") {
            continue;
        }
        if self_lock_name
            .as_deref()
            .is_some_and(|s| bytes == s.as_bytes())
        {
            continue;
        }
        if lock_probes >= MAX_LOCK_PROBES {
            break;
        }
        lock_probes += 1;
        let Some(fd) = openat_nofollow(
            presence_fd.as_raw_fd(),
            c_name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        ) else {
            continue;
        };
        if is_regular_file(fd.as_raw_fd()) && is_flock_held(fd.as_raw_fd()) {
            return Some(true);
        }
    }

    None
}

#[cfg(not(unix))]
fn probe_presence(
    _transcript_path: Option<&str>,
    _effective_id: Option<&str>,
    _home: Option<&Path>,
) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_home(label: &str) -> (PathBuf, TempDirGuard) {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "thurm-agy-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (dir.clone(), TempDirGuard(dir))
    }

    #[cfg(unix)]
    fn hold_presence_lock(app_dir: &Path, conv_id: &str) -> std::fs::File {
        use std::os::unix::io::AsRawFd;
        let presence = app_dir.join("presence");
        std::fs::create_dir_all(&presence).unwrap();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(presence.join(format!("{conv_id}.lock")))
            .unwrap();
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, 0, "failed to acquire test LOCK_EX");
        file
    }

    #[test]
    fn safe_session_id_rejects_traversal_and_specials() {
        assert_eq!(safe_agy_session_id(None), None);
        assert_eq!(safe_agy_session_id(Some("")), None);
        assert_eq!(safe_agy_session_id(Some("   ")), None);
        assert_eq!(safe_agy_session_id(Some(".")), None);
        assert_eq!(safe_agy_session_id(Some("..")), None);
        assert_eq!(safe_agy_session_id(Some("a/b")), None);
        assert_eq!(safe_agy_session_id(Some("a\\b")), None);
        assert_eq!(safe_agy_session_id(Some("a..b")), None);
        assert_eq!(safe_agy_session_id(Some("a\0b")), None);
        assert_eq!(safe_agy_session_id(Some(" abc-123 ")), Some("abc-123"));
    }

    #[test]
    fn app_dir_resolves_from_hint_or_home() {
        let (home, _guard) = temp_home("app-dir");
        // Relative hint starting with `brain/` has an empty parent and falls back to home.
        assert_eq!(
            agy_app_dir_with_home(Some("brain/c1/transcript.jsonl"), Some(&home)),
            Some(home.join(".gemini/antigravity-cli"))
        );
        // Hint with brain or annotations resolves parent directly.
        let custom = home.join("custom-agy");
        assert_eq!(
            agy_app_dir_with_home(
                Some(&format!(
                    "{}/brain/abc/.system_generated/logs/transcript.jsonl",
                    custom.display()
                )),
                Some(&home)
            ),
            Some(custom.clone())
        );
        assert_eq!(
            agy_app_dir_with_home(
                Some(&format!("{}/annotations/abc.pbtxt", custom.display())),
                Some(&home)
            ),
            Some(custom)
        );
        // Home with `.gemini/antigravity` only selects it when `-cli` is absent.
        let app = home.join(".gemini/antigravity");
        std::fs::create_dir_all(&app).unwrap();
        assert_eq!(agy_app_dir_with_home(None, Some(&home)), Some(app));
        let cli = home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&cli).unwrap();
        assert_eq!(agy_app_dir_with_home(None, Some(&home)), Some(cli));
        assert_eq!(agy_app_dir_with_home(None, None), None);
    }

    #[test]
    fn tier_a_payload_metadata_detects_subagents() {
        let (home, _guard) = temp_home("tier-a");
        assert!(is_agy_subagent_with_home(
            Some(&json!({ "parentConversationId": "root-1", "conversationId": "sub-1" })),
            "session-start",
            Some("sub-1"),
            None,
            None,
            Some(&home),
        ));
        assert!(is_agy_subagent_with_home(
            Some(&json!({ "parent_conversation_id": "root-1" })),
            "session-start",
            Some("sub-1"),
            None,
            None,
            Some(&home),
        ));
        assert!(is_agy_subagent_with_home(
            Some(&json!({ "rootConversationId": "root-1", "conversationId": "sub-1" })),
            "session-start",
            Some("sub-1"),
            None,
            None,
            Some(&home),
        ));
        assert!(is_agy_subagent_with_home(
            Some(&json!({ "root_conversation_id": "root-1", "conversationId": "sub-1" })),
            "session-start",
            None,
            None,
            None,
            Some(&home),
        ));
        assert!(is_agy_subagent_with_home(
            Some(&json!({ "trajectorySource": "TRAJECTORY_SOURCE_SUBAGENT" })),
            "session-start",
            Some("sub-1"),
            None,
            None,
            Some(&home),
        ));
        assert!(is_agy_subagent_with_home(
            Some(&json!({ "trajectory_source": "subagent_worker" })),
            "session-start",
            Some("sub-1"),
            None,
            None,
            Some(&home),
        ));
        // Negative case: rootConversationId == conversationId is not a subagent.
        assert!(!is_agy_subagent_with_home(
            Some(&json!({
                "rootConversationId": "root-1",
                "conversationId": "root-1",
                "trajectorySource": "TRAJECTORY_SOURCE_INTERACTIVE"
            })),
            "session-start",
            Some("root-1"),
            None,
            None,
            Some(&home),
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_caller_session_id_does_not_fall_back_to_payload_id() {
        let (home, _guard) = temp_home("unsafe-id");
        let app_dir = home.join(".gemini/antigravity-cli");
        let _hold = hold_presence_lock(&app_dir, "root-1");
        // Even if payload carries `conversationId = "root-1"`, an unsafe caller `session_id`
        // must NOT fall back to probing `root-1.lock` as root; it scans and detects the active
        // root lock, failing closed as a subagent.
        assert!(is_agy_subagent_with_home(
            Some(&json!({ "conversationId": "root-1" })),
            "session-start",
            Some("../root-1"),
            None,
            None,
            Some(&home),
        ));
    }

    #[cfg(unix)]
    #[test]
    fn tier_b_presence_flock_distinguishes_roots_subagents_and_switches() {
        let (home, _guard) = temp_home("tier-b");
        let app_dir = home.join(".gemini/antigravity-cli");
        let _root_lock = hold_presence_lock(&app_dir, "root-conv");
        // Create an unlocked stale `.lock` file to ensure unlocked files do not look active.
        std::fs::write(app_dir.join("presence/stale-sub.lock"), b"").unwrap();

        // Root holding `LOCK_EX` -> false.
        assert!(!is_agy_subagent_with_home(
            Some(&json!({ "conversationId": "root-conv" })),
            "session-start",
            Some("root-conv"),
            None,
            None,
            Some(&home),
        ));
        // Also works when `session_id` parameter is None and ID comes from payload.
        assert!(!is_agy_subagent_with_home(
            Some(&json!({ "conversationId": "root-conv" })),
            "session-start",
            None,
            None,
            None,
            Some(&home),
        ));
        // Subagent with ENOENT lock -> true (root lock held in presence/).
        assert!(is_agy_subagent_with_home(
            Some(&json!({ "conversationId": "sub-depth-1" })),
            "session-start",
            Some("sub-depth-1"),
            None,
            None,
            Some(&home),
        ));
        // Subagent with unlocked stale lock -> true.
        assert!(is_agy_subagent_with_home(
            None,
            "prompt-submit",
            Some("stale-sub"),
            None,
            None,
            Some(&home),
        ));
        // Nested subagent -> true.
        assert!(is_agy_subagent_with_home(
            None,
            "stop",
            Some("sub-depth-3"),
            None,
            None,
            Some(&home),
        ));

        // Genuine `/new` or `/resume` switching to a new root that holds its own `LOCK_EX` -> false.
        let _new_root_lock = hold_presence_lock(&app_dir, "new-root-conv");
        assert!(!is_agy_subagent_with_home(
            Some(&json!({ "conversationId": "new-root-conv" })),
            "session-start",
            Some("new-root-conv"),
            None,
            None,
            Some(&home),
        ));
    }

    #[cfg(unix)]
    #[test]
    fn tier_b_and_c_reject_symlinks_and_non_regular_files() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let (home, _guard) = temp_home("symlinks");
        let app_dir = home.join(".gemini/antigravity-cli");
        let target_dir = home.join("outside-presence");
        let _target_lock = hold_presence_lock(&home.join("outside"), "root-conv");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        let outside_lock = home.join("outside/presence/root-conv.lock");

        // 1. Symlink at `<id>.lock` inside real `presence/` must be rejected via O_NOFOLLOW.
        std::fs::create_dir_all(app_dir.join("presence")).unwrap();
        std::os::unix::fs::symlink(&outside_lock, app_dir.join("presence/sym-root.lock")).unwrap();
        // Neither treated as held for `sym-root` nor traversed as another held lock:
        assert!(!is_agy_subagent_with_home(
            None,
            "session-start",
            Some("sym-root"),
            None,
            None,
            Some(&home),
        ));

        // 2. Symlink at `presence/` itself must be rejected via O_NOFOLLOW.
        std::fs::remove_dir_all(app_dir.join("presence")).unwrap();
        std::os::unix::fs::symlink(home.join("outside/presence"), app_dir.join("presence")).unwrap();
        assert!(!is_agy_subagent_with_home(
            None,
            "session-start",
            Some("sub-1"),
            None,
            None,
            Some(&home),
        ));

        // 3. Symlink and FIFO at `transcriptPath` must not traverse or block.
        let real_transcript = home.join("real-sub-transcript.jsonl");
        std::fs::write(&real_transcript, "{\"type\":\"SYSTEM_SDK\"}\n").unwrap();
        let sym_transcript = home.join("sym-transcript.jsonl");
        std::os::unix::fs::symlink(&real_transcript, &sym_transcript).unwrap();
        assert!(!is_agy_subagent_with_home(
            None,
            "session-start",
            Some("sub-1"),
            None,
            Some(&sym_transcript.display().to_string()),
            Some(&home),
        ));

        let fifo = home.join("transcript.fifo");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(!is_agy_subagent_with_home(
            None,
            "session-start",
            Some("sub-1"),
            None,
            Some(&fifo.display().to_string()),
            Some(&home),
        ));
    }

    #[test]
    fn tier_c_fallback_handles_user_input_transcripts_and_non_start_events() {
        let (home, _guard) = temp_home("tier-c");
        let app_dir = home.join(".gemini/antigravity-cli");

        // `lastUserInput` in payload -> root (false), even on prompt-submit/stop.
        assert!(!is_agy_subagent_with_home(
            Some(&json!({ "lastUserInput": "Fix the bug" })),
            "prompt-submit",
            Some("root-1"),
            None,
            None,
            Some(&home),
        ));
        // `message` when payload is None (daemon path) -> root (false).
        assert!(!is_agy_subagent_with_home(
            None,
            "prompt-submit",
            Some("root-1"),
            Some("Fix the bug"),
            None,
            Some(&home),
        ));
        // `prompt-submit` / `stop` with no `presence/` lock, no user input, and no subagent
        // transcript on disk -> fail open as root (false) so root Stop/PreInvocation hooks are
        // never dropped.
        assert!(!is_agy_subagent_with_home(
            Some(&json!({ "lastUserInput": "   " })),
            "prompt-submit",
            Some("root-no-lock"),
            None,
            None,
            Some(&home),
        ));
        assert!(!is_agy_subagent_with_home(
            None,
            "stop",
            Some("root-no-lock"),
            None,
            None,
            Some(&home),
        ));

        // `session-start` without transcript file on disk -> false (synthetic tests).
        assert!(!is_agy_subagent_with_home(
            None,
            "session-start",
            Some("synthetic-root"),
            None,
            None,
            Some(&home),
        ));

        // Transcript with USER_INPUT on disk (and no `presence/` lock / no `message`) -> false
        // across all hook events (`session-start`, `prompt-submit`, `stop`).
        let root_tx = app_dir.join("brain/root-tx/.system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(root_tx.parent().unwrap()).unwrap();
        std::fs::write(
            &root_tx,
            concat!(
                "{\"type\":\"USER_INPUT\",\"text\":\"[Message] timestamp=2026-01-01 sender=abc\"}\n",
                "{\"type\":\"SYSTEM_SDK\"}\n"
            ),
        )
        .unwrap();
        for ev in ["session-start", "prompt-submit", "stop"] {
            assert!(!is_agy_subagent_with_home(
                None,
                ev,
                Some("root-tx"),
                None,
                Some(&root_tx.display().to_string()),
                Some(&home),
            ));
        }

        // Non-empty transcript lacking USER_INPUT -> true (subagent) across all hook events,
        // even without `presence/`.
        let sub_tx = app_dir.join("brain/sub-tx/.system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(sub_tx.parent().unwrap()).unwrap();
        std::fs::write(
            &sub_tx,
            concat!(
                "{\"type\":\"SYSTEM_SDK\"}\n",
                "{\"type\":\"SYSTEM_MESSAGE\",\"text\":\"[Message] timestamp=2026-01-01 sender=abc\"}\n"
            ),
        )
        .unwrap();
        for ev in ["session-start", "prompt-submit", "stop"] {
            assert!(is_agy_subagent_with_home(
                None,
                ev,
                Some("sub-tx"),
                None,
                Some(&sub_tx.display().to_string()),
                Some(&home),
            ));
            // Also works when transcriptPath is omitted and resolved via `<app_dir>/brain/<id>/...`.
            assert!(is_agy_subagent_with_home(
                None,
                ev,
                Some("sub-tx"),
                None,
                None,
                Some(&home),
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn presence_scan_survives_seventeen_thousand_noise_files_and_finds_active_lock() {
        let (home, _guard) = temp_home("noise-files");
        let app_dir = home.join(".gemini/antigravity-cli");
        let presence = app_dir.join("presence");
        std::fs::create_dir_all(&presence).unwrap();

        for i in 0..17_000 {
            let p = presence.join(format!("noise_{i:05}.tmp"));
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(p)
                .unwrap();
        }
        let _root_lock = hold_presence_lock(&app_dir, "root-live");

        assert!(is_agy_subagent_with_home(
            None,
            "session-start",
            Some("sub-1"),
            None,
            None,
            Some(&home),
        ));
    }

    #[test]
    fn tier_c_unifies_user_input_fields_between_payload_and_daemon_message() {
        let (home, _guard) = temp_home("tier-c-parity");
        let sub_tx = home.join(".gemini/antigravity-cli/brain/sub-1/.system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(sub_tx.parent().unwrap()).unwrap();
        std::fs::write(&sub_tx, "{\"type\":\"SYSTEM_SDK\"}\n").unwrap();

        for key in ["lastUserInput", "last_user_input", "prompt", "message"] {
            let payload = json!({ key: "Fix login bug" });
            assert!(
                !is_agy_subagent_with_home(
                    Some(&payload),
                    "prompt-submit",
                    Some("sub-1"),
                    None,
                    None,
                    Some(&home),
                ),
                "CLI path should treat non-empty `{key}` as root even when transcript lacks USER_INPUT"
            );
            assert!(
                !is_agy_subagent_with_home(
                    None,
                    "prompt-submit",
                    Some("sub-1"),
                    Some("Fix login bug"),
                    None,
                    Some(&home),
                ),
                "Daemon path should treat message corresponding to `{key}` as root"
            );
            let blank = json!({ key: "   " });
            assert!(
                is_agy_subagent_with_home(
                    Some(&blank),
                    "prompt-submit",
                    Some("sub-1"),
                    None,
                    None,
                    Some(&home),
                ),
                "Whitespace-only `{key}` should fall through to transcript inspection"
            );
        }
        assert!(
            is_agy_subagent_with_home(
                None,
                "stop",
                Some("sub-1"),
                Some("   "),
                None,
                Some(&home),
            ),
            "Whitespace-only daemon `message` on stop should fall through to transcript inspection"
        );
    }

    #[test]
    fn tier_c_streams_large_and_oversized_transcript_lines_safely() {
        let (home, _guard) = temp_home("tier-c-stream");

        // 1. >256 KiB single line with multi-byte UTF-8 and `"type":"USER_INPUT"` near the end -> root (false).
        let p1 = home.join("t1-large-user.jsonl");
        let pad_300k = "a".repeat(300 * 1024);
        std::fs::write(
            &p1,
            format!("{{\"text\":\"{pad_300k}🚀\",\"type\":\"USER_INPUT\"}}\n"),
        )
        .unwrap();
        assert!(!is_agy_subagent_with_home(
            None,
            "session-start",
            Some("root-1"),
            None,
            Some(&p1.display().to_string()),
            Some(&home),
        ));

        // 2. Line 0 >300 KiB SYSTEM_SDK followed by line 1 USER_INPUT -> root (false).
        let p2 = home.join("t2-line1-user.jsonl");
        std::fs::write(
            &p2,
            format!(
                "{{\"type\":\"SYSTEM_SDK\",\"blob\":\"{pad_300k}\"}}\n{{\"type\":\"USER_INPUT\",\"text\":\"hi\"}}\n"
            ),
        )
        .unwrap();
        assert!(!is_agy_subagent_with_home(
            None,
            "session-start",
            Some("root-2"),
            None,
            Some(&p2.display().to_string()),
            Some(&home),
        ));

        // 3. Line 0 >300 KiB SYSTEM_SDK + line 1 PLANNER_RESPONSE (no USER_INPUT) -> subagent (true).
        let p3 = home.join("t3-large-subagent.jsonl");
        std::fs::write(
            &p3,
            format!(
                "{{\"type\":\"SYSTEM_SDK\",\"blob\":\"{pad_300k}\"}}\n{{\"type\":\"PLANNER_RESPONSE\"}}\n"
            ),
        )
        .unwrap();
        assert!(is_agy_subagent_with_home(
            None,
            "session-start",
            Some("sub-3"),
            None,
            Some(&p3.display().to_string()),
            Some(&home),
        ));

        // 4. 1.5 MiB oversized line with `"type":"USER_INPUT"` -> root (false) via sliding needle scan.
        let p4 = home.join("t4-oversized-user.jsonl");
        let pad_1_5m = "b".repeat(1536 * 1024);
        std::fs::write(
            &p4,
            format!("{{\"blob\":\"{pad_1_5m}\",\"type\":\"USER_INPUT\"}}\n"),
        )
        .unwrap();
        assert!(!is_agy_subagent_with_home(
            None,
            "session-start",
            Some("root-4"),
            None,
            Some(&p4.display().to_string()),
            Some(&home),
        ));
    }
}
