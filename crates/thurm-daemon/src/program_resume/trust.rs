//! Trust rule evaluation, filesystem/UPG/symlink verification, launch flag evidence, and HMAC evidence key.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use sha2::Sha256;
use thurm_config::{FlagArity, ResumeProgramsMode, ResumeRule};

use crate::persist::{SavedFlagEvidence, SavedLaunchEvidence};

use super::*;

// ---------------------------------------------------------------------------------------------
// Trust evaluation
// ---------------------------------------------------------------------------------------------

pub struct TrustSubject<'a> {
    pub argv: &'a [String],
    /// The directory the command runs in: on restore, the one it will actually start in.
    pub cwd: Option<&'a str>,
    /// Canonical executable path from the OS (empty when unknown).
    pub process_exe: &'a str,
    pub launch: Launch<'a>,
    pub wrapped: bool,
    /// True when synthesized from live foreground process detection (`detect = true`) rather than
    /// an OSC 7577 report.
    pub detected: bool,
}

/// The owner's launch command line, as trust rules see it.
#[derive(Clone, Copy, Debug)]
pub enum Launch<'a> {
    /// The live record's full launch `argv`.
    Live(&'a [String]),
    /// The evidence saved with a record, and the key its flag values were digested with. Either
    /// missing fails every rule that needs it.
    Saved {
        evidence: Option<&'a SavedLaunchEvidence>,
        key: Option<&'a [u8; 32]>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustVerdict {
    /// `rule`: the trusting rule's name, for display only (a rule may have none).
    /// `rule_idx`: index into `rules` of the rule that trusted this record (`None` under `all` mode).
    /// `dirs_restricted`: the rule that trusted it limits the program to some directories, so
    /// on restore it may only start in an existing one.
    /// `pin_exe`: the rule trusted the owning process by its executable (`match_process`), so
    /// on restore only a program found where that executable is may run.
    Trusted {
        rule: Option<String>,
        rule_idx: Option<usize>,
        dirs_restricted: bool,
        pin_exe: bool,
    },
    Untrusted(&'static str),
}

/// Evaluates whether a resume record is trusted under `mode`, `rules`, and `detect_foreground`.
/// When `verify_fs` is `true` (right before restore), `<under:DIR>` and `dirs` also canonicalize
/// existing filesystem paths to block symlink escapes.
pub fn evaluate_trust(
    subject: &TrustSubject<'_>,
    mode: ResumeProgramsMode,
    rules: &[ResumeRule],
    verify_fs: bool,
    detect_foreground: bool,
) -> TrustVerdict {
    evaluate_trust_with_options(subject, mode, rules, verify_fs, is_root(), detect_foreground)
}

#[cfg(test)]
pub(super) fn evaluate_trust_with_root(
    subject: &TrustSubject<'_>,
    mode: ResumeProgramsMode,
    rules: &[ResumeRule],
    verify_fs: bool,
    running_as_root: bool,
) -> TrustVerdict {
    evaluate_trust_with_options(
        subject,
        mode,
        rules,
        verify_fs,
        running_as_root,
        true,
    )
}

pub(super) fn evaluate_trust_with_options(
    subject: &TrustSubject<'_>,
    mode: ResumeProgramsMode,
    rules: &[ResumeRule],
    verify_fs: bool,
    running_as_root: bool,
    detect_foreground: bool,
) -> TrustVerdict {
    if running_as_root {
        return TrustVerdict::Untrusted("running_as_root");
    }
    if !validate_argv(subject.argv) {
        return TrustVerdict::Untrusted("invalid_argv");
    }
    if subject.detected && !detect_foreground {
        return TrustVerdict::Untrusted("detect_disabled");
    }
    match mode {
        ResumeProgramsMode::Off => TrustVerdict::Untrusted("program_resume_off"),
        ResumeProgramsMode::All if !subject.detected => {
            if subject.wrapped {
                TrustVerdict::Untrusted("wrapped")
            } else {
                TrustVerdict::Trusted {
                    rule: None,
                    rule_idx: None,
                    dirs_restricted: false,
                    pin_exe: false,
                }
            }
        }
        ResumeProgramsMode::Rules | ResumeProgramsMode::All => {
            let mut best_reason: Option<&'static str> = None;
            for (idx, rule) in rules.iter().enumerate() {
                if !rule.enabled || rule.command.is_empty() {
                    continue;
                }
                if subject.detected && !rule.detect {
                    continue;
                }
                if rule.command[0] != subject.argv[0] {
                    continue;
                }
                let sanitized =
                    sanitize_record_argv(subject.argv, subject.detected, Some(rule), false);
                if !validate_argv(&sanitized) {
                    best_reason = Some(pick_more_specific(best_reason, "invalid_argv"));
                    continue;
                }
                let candidate_subject = TrustSubject {
                    argv: &sanitized,
                    ..*subject
                };
                match evaluate_rule(&candidate_subject, rule, verify_fs) {
                    Ok(()) => {
                        return TrustVerdict::Trusted {
                            rule: (!rule.name.is_empty()).then(|| rule.name.clone()),
                            rule_idx: Some(idx),
                            dirs_restricted: !rule.dirs.is_empty(),
                            pin_exe: rule.match_process,
                        };
                    }
                    Err(reason) => {
                        best_reason = Some(pick_more_specific(best_reason, reason));
                    }
                }
            }
            TrustVerdict::Untrusted(best_reason.unwrap_or("no_rule"))
        }
    }
}

fn pick_more_specific(prev: Option<&'static str>, next: &'static str) -> &'static str {
    let rank = |r: &str| match r {
        "no_rule" => 0,
        "wrapped" => 1,
        "program_differs" => 2,
        "launch_unreadable" => 3,
        "flag_not_listed" => 4,
        "flag_value" => 5,
        "flags_differ" => 6,
        "evidence_missing" => 7,
        "dir_not_allowed" => 8,
        _ => 1,
    };
    match prev {
        Some(p) if rank(p) >= rank(next) => p,
        _ => next,
    }
}

fn evaluate_rule(
    subject: &TrustSubject<'_>,
    rule: &ResumeRule,
    verify_fs: bool,
) -> Result<(), &'static str> {
    if subject.wrapped {
        return Err("wrapped");
    }
    if rule.match_process {
        let (program, script) = match subject.launch {
            Launch::Live(argv) => (
                argv.first().map(String::as_str),
                interpreter_script(subject.process_exe, argv).map(|k| argv[k].as_str()),
            ),
            Launch::Saved {
                evidence: Some(e), ..
            } => (
                (!e.program.is_empty()).then_some(e.program.as_str()),
                e.script.as_deref(),
            ),
            Launch::Saved { evidence: None, .. } => return Err("evidence_missing"),
        };
        if !process_matches_command(&rule.command[0], subject.process_exe, program, script) {
            return Err("program_differs");
        }
    }
    if subject.detected && !rule.detect {
        return Err("no_rule");
    }
    let allowed = rule.all_checked_flags();
    let reported = if subject.detected {
        if subject.argv.first() != rule.command.first() {
            return Err("no_rule");
        }
        let after_prog = &subject.argv[1..];
        let extra = if !rule.resume_args.is_empty() && after_prog.starts_with(&rule.resume_args) {
            &after_prog[rule.resume_args.len()..]
        } else {
            after_prog
        };
        extract_detected_flags(extra, &allowed)
    } else {
        if subject.argv.len() < rule.command.len() {
            return Err("no_rule");
        }
        for (pat, actual) in rule.command.iter().zip(subject.argv.iter()) {
            if !match_element(pat, actual, verify_fs) {
                return Err("no_rule");
            }
        }
        let extra = &subject.argv[rule.command.len()..];
        parse_reported_flags(extra, &allowed)?
    };
    // A relative path in a flag that names a file (`--settings ./s.json`) is only the same
    // file in the directory the program was launched in, which nothing records: the same text
    // proves nothing, so such a report isn't trusted.
    let relative_path = reported.iter().any(|(flag, vals)| {
        rule.path_flags.iter().any(|f| f == flag) && {
            let json = rule.json_flags.iter().any(|f| f == flag);
            vals.iter().any(|v| !absolute_or_inline(v, json))
        }
    });
    if relative_path {
        return Err("flags_relative_path");
    }
    // Restricting flags must be carried over even when the report adds no flags.
    if !reported.is_empty() || !rule.preserve_flags.is_empty() {
        let matched = match subject.launch {
            Launch::Live(argv) => {
                if argv.is_empty() {
                    return Err("launch_unreadable");
                }
                let launch = extract_launch_flags(subject.process_exe, argv, &allowed);
                flags_match_launch(&reported, &launch, &rule.preserve_flags)
            }
            Launch::Saved { evidence, key } => {
                let Some(e) = evidence else {
                    return Err("evidence_missing");
                };
                if e.program.is_empty() {
                    return Err("launch_unreadable");
                }
                // Evidence parsed with exactly this rule's flags and arities, or none: what a
                // rule did not check when it was saved is unknown, not absent.
                let (Some(key), Some(saved)) = (key, e.flags.iter().find(|f| f.checked == allowed))
                else {
                    return Err("evidence_missing");
                };
                let reported: Vec<(String, Vec<String>)> = reported
                    .into_iter()
                    .map(|(flag, vals)| {
                        let vals = vals.iter().map(|v| digest_value(key, v)).collect();
                        (flag, vals)
                    })
                    .collect();
                flags_match_launch(&reported, &saved.occurrences, &rule.preserve_flags)
            }
        };
        if !matched {
            return Err("flags_differ");
        }
    }
    if !rule.dirs.is_empty() {
        let Some(cwd) = subject.cwd else {
            return Err("dir_not_allowed");
        };
        if !rule
            .dirs
            .iter()
            .any(|allowed| path_within_dir(cwd, allowed, true, verify_fs))
        {
            return Err("dir_not_allowed");
        }
    }
    Ok(())
}

/// Checks whether a command element matches `pat`:
/// - `"<uuid>"`: canonical 8-4-4-4-12 hex UUID
/// - `"<id>"`: 1..=128 ASCII chars `[A-Za-z0-9][A-Za-z0-9_-]*`
/// - `"<under:DIR>"`: absolute path strictly under `DIR` (`~` expanded)
/// - `"<oneof:a|b>"`: any of the `|`-separated exact strings
/// - anything else: exact literal match
fn match_element(pat: &str, value: &str, verify_fs: bool) -> bool {
    if pat == "<uuid>" {
        return is_uuid(value);
    }
    if pat == "<id>" {
        return is_safe_id(value);
    }
    if let Some(dir) = pat
        .strip_prefix("<under:")
        .and_then(|s| s.strip_suffix('>'))
    {
        return path_within_dir(value, dir, false, verify_fs);
    }
    if let Some(alts) = pat
        .strip_prefix("<oneof:")
        .and_then(|s| s.strip_suffix('>'))
    {
        return alts.split('|').any(|a| a == value);
    }
    pat == value
}

pub(super) fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return false;
            }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub(super) fn is_safe_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// Checks whether `target` is inside `allowed_dir` (`~` expanded).
/// When `allow_equal` is `false` (`<under:DIR>`), `target` must be strictly below `allowed_dir`.
/// Lexically rejects relative paths and `..`/`.` components; when `verify_fs` is `true` (or for
/// `dirs` when paths exist), also verifies canonical paths to stop symlink escapes.
pub(super) fn path_within_dir(
    target: &str,
    allowed_dir: &str,
    allow_equal: bool,
    verify_fs: bool,
) -> bool {
    if !target.starts_with('/') {
        return false;
    }
    let target_path = Path::new(target);
    if target_path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    let base = thurm_config::expand_home(allowed_dir);
    if !base.is_absolute()
        || base
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    let within = |t: &Path, b: &Path| {
        if allow_equal {
            t.starts_with(b)
        } else {
            t != b && t.starts_with(b)
        }
    };
    let canon_base = std::fs::canonicalize(&base).ok();
    let lexical_ok = within(target_path, &base)
        || canon_base
            .as_deref()
            .is_some_and(|cb| within(target_path, cb));
    if !lexical_ok {
        return false;
    }
    if verify_fs {
        let Some(canon_base) = canon_base else {
            return false;
        };
        let Some(canon_target) = canonicalize_maybe_missing(target_path) else {
            return false;
        };
        return within(&canon_target, &canon_base)
            && !others_can_retarget(&canon_base, target_path);
    }
    true
}

/// Owned by this user or root.
fn ours(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::geteuid() };
    m.uid() == uid || m.uid() == 0
}

/// Whether others may write what `m` describes: anyone, or a group other than root's,
/// macOS's `admin` (whose members can become root anyway: Homebrew's trees are theirs), or on
/// Linux the current user's verified single-member User Private Group (for `umask 0002`).
fn others_may_write(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    #[cfg(target_os = "linux")]
    {
        others_may_write_mode(m.mode(), m.gid(), is_linux_user_private_group)
    }
    #[cfg(not(target_os = "linux"))]
    {
        others_may_write_mode(m.mode(), m.gid(), |_| false)
    }
}

fn others_may_write_mode(mode: u32, gid: u32, is_upg: impl FnOnce(u32) -> bool) -> bool {
    others_may_write_mode_for(
        mode,
        gid,
        cfg!(target_os = "macos"),
        cfg!(target_os = "linux"),
        is_upg,
    )
}

pub(super) fn others_may_write_mode_for(
    mode: u32,
    gid: u32,
    is_macos: bool,
    is_linux: bool,
    is_upg: impl FnOnce(u32) -> bool,
) -> bool {
    if mode & 0o002 != 0 {
        return true;
    }
    if mode & 0o020 == 0 {
        return false;
    }
    if gid == 0 {
        return false;
    }
    if is_macos {
        gid != 80
    } else if is_linux {
        !is_upg(gid)
    } else {
        true
    }
}

/// Verifies from passwd/group data that `gid` is strictly `my_uid`'s single-member User Private
/// Group: matches `egid`, group name equals `my_user`, `gr_mem` has no other users, `my_uid`/
/// `my_user`/`gid` appears in `/etc/passwd`, and no other user in `/etc/passwd` shares `gid` as
/// their primary group.
#[cfg(any(target_os = "linux", test))]
pub(super) fn is_user_private_group_data(
    gid: u32,
    egid: u32,
    my_uid: u32,
    my_user: &[u8],
    gr_name: &[u8],
    gr_mem: &[&[u8]],
    passwd_bytes: &[u8],
) -> bool {
    if gid == 0 || gid != egid || my_user.is_empty() || gr_name != my_user {
        return false;
    }
    if gr_mem.iter().any(|&member| member != my_user) {
        return false;
    }
    let mut saw_self = false;
    for line in passwd_bytes.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        let mut fields = line.split(|&b| b == b':');
        let Some(name_bytes) = fields.next() else {
            return false;
        };
        let _pw = fields.next();
        let Some(uid_bytes) = fields.next() else {
            return false;
        };
        let Some(gid_bytes) = fields.next() else {
            return false;
        };
        let Some(entry_uid) = std::str::from_utf8(uid_bytes)
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            return false;
        };
        let Some(entry_gid) = std::str::from_utf8(gid_bytes)
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            return false;
        };
        if (entry_uid != my_uid || name_bytes != my_user) && entry_gid == gid {
            return false;
        }
        if entry_uid == my_uid && entry_gid == gid && name_bytes == my_user {
            saw_self = true;
        }
    }
    saw_self
}

#[cfg(target_os = "linux")]
fn lookup_passwd_name(uid: libc::uid_t) -> Option<Vec<u8>> {
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let mut buf_len = 4096usize;
    loop {
        let mut buf = vec![0u8; buf_len];
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 1024 * 1024 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        return Some(
            unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
                .to_bytes()
                .to_vec(),
        );
    }
}

#[cfg(target_os = "linux")]
fn lookup_group_info(gid: libc::gid_t) -> Option<(Vec<u8>, Vec<Vec<u8>>)> {
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::group = std::ptr::null_mut();
    let mut buf_len = 4096usize;
    loop {
        let mut buf = vec![0u8; buf_len];
        let rc = unsafe {
            libc::getgrgid_r(
                gid,
                &mut grp,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 1024 * 1024 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 || result.is_null() || grp.gr_name.is_null() {
            return None;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(grp.gr_name) }
            .to_bytes()
            .to_vec();
        let mut members = Vec::new();
        if !grp.gr_mem.is_null() {
            let mut p = grp.gr_mem;
            unsafe {
                while !(*p).is_null() {
                    members.push(std::ffi::CStr::from_ptr(*p).to_bytes().to_vec());
                    p = p.add(1);
                }
            }
        }
        return Some((name, members));
    }
}

#[cfg(target_os = "linux")]
fn is_linux_user_private_group(gid: u32) -> bool {
    let euid = unsafe { libc::geteuid() };
    let egid = unsafe { libc::getegid() };
    if gid != egid {
        return false;
    }
    let Some(my_user) = lookup_passwd_name(euid) else {
        return false;
    };
    let Some((gr_name, gr_mem)) = lookup_group_info(gid as libc::gid_t) else {
        return false;
    };
    let Ok(passwd_bytes) = std::fs::read("/etc/passwd") else {
        return false;
    };
    let mem_refs: Vec<&[u8]> = gr_mem.iter().map(Vec::as_slice).collect();
    is_user_private_group_data(
        gid,
        egid,
        euid,
        &my_user,
        &gr_name,
        &mem_refs,
        &passwd_bytes,
    )
}

/// Whether another principal can change the entries of directory `dir` (`entry`: the one looked
/// up in it, if it exists): `dir` is owned by neither this user nor root, or others may write
/// it, unless it is sticky and `entry` is this user's or root's.
fn writable_by_others(dir: &Path, entry: Option<&std::fs::Metadata>) -> bool {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(dir) {
        Ok(m) if !m.is_dir() => false,
        Ok(m) => {
            !ours(&m)
                || (others_may_write(&m) && !(m.mode() & 0o1000 != 0 && entry.is_some_and(ours)))
        }
        Err(_) => true,
    }
}

/// Whether another principal could change the canonical file `file`: it is owned by neither
/// this user nor root, or others may write it, or a directory from `/` to it lets another
/// principal replace it.
pub(super) fn others_can_change_file(file: &Path) -> bool {
    match std::fs::symlink_metadata(file) {
        Ok(m) if ours(&m) && !others_may_write(&m) => base_can_be_swapped(file),
        _ => true,
    }
}

/// Whether a directory from `/` down to the canonical `base` lets another principal replace
/// the next one on the way (or `base` itself).
fn base_can_be_swapped(base: &Path) -> bool {
    let mut cur = PathBuf::from("/");
    for c in base.components() {
        let Component::Normal(name) = c else {
            continue;
        };
        let next = cur.join(name);
        let entry = std::fs::symlink_metadata(&next).ok();
        if writable_by_others(&cur, entry.as_ref()) {
            return true;
        }
        cur = next;
    }
    false
}

/// Whether another principal could change what `target` resolves to, followed as given (each
/// symlink on the way, not only where it ends up, which is inside the canonical `base`): from
/// `base` on, a directory an entry is looked up in, or the directory reached, is owned by
/// neither this user nor root, or is group or other writable (a sticky one only protects an
/// existing entry of this user's or root's). Such a path may be checked here and swapped before
/// use. A writable directory holding a symlink back into `base` counts, though the canonical
/// path never passes through it.
pub(super) fn others_can_retarget(base: &Path, target: &Path) -> bool {
    use std::ffi::OsString;
    // `base` itself, reached from `/`: a directory above it another principal can change
    // could swap `base` (or a directory on the way) for one of theirs.
    if base_can_be_swapped(base) {
        return true;
    }
    let names = |p: &Path| -> Vec<OsString> {
        p.components()
            .rev()
            .filter_map(|c| match c {
                Component::Normal(n) => Some(n.to_owned()),
                Component::ParentDir => Some("..".into()),
                _ => None,
            })
            .collect()
    };
    // Still to resolve, the next one last; `cur` is always a resolved directory.
    let mut pending = names(target);
    let mut cur = PathBuf::from("/");
    let mut checking = false;
    let mut hops = 0;
    while let Some(name) = pending.pop() {
        checking |= cur.starts_with(base);
        if name == ".." {
            cur.pop();
            continue;
        }
        let next = cur.join(&name);
        let entry = std::fs::symlink_metadata(&next);
        if checking && writable_by_others(&cur, entry.as_ref().ok()) {
            return true;
        }
        match entry {
            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;
                let Ok(link) = std::fs::read_link(&next) else {
                    return true;
                };
                if hops > 40 {
                    return true;
                }
                if link.is_absolute() {
                    cur = PathBuf::from("/");
                }
                pending.extend(names(&link));
            }
            Ok(_) => cur = next,
            // The rest does not exist yet: nothing below it to swap.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
    }
    checking |= cur.starts_with(base);
    checking && writable_by_others(&cur, None)
}

/// Canonicalizes `path`, whose last components may not exist yet: the nearest existing ancestor
/// is canonicalized and the missing components appended. Only components that are genuinely
/// absent count as missing: a dangling symlink, or any other error, fails.
fn canonicalize_maybe_missing(path: &Path) -> Option<PathBuf> {
    let mut cur = path.to_path_buf();
    let mut tail = Vec::new();
    loop {
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                // A symlink that is here but does not resolve is not a missing path.
                if meta.file_type().is_symlink() && std::fs::metadata(&cur).is_err() {
                    return None;
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tail.push(cur.file_name()?.to_os_string());
                if !cur.pop() {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    let mut resolved = std::fs::canonicalize(&cur).ok()?;
    for seg in tail.into_iter().rev() {
        resolved.push(seg);
    }
    Some(resolved)
}

pub(super) fn is_temp_path(path: &Path) -> bool {
    const TEMP_ROOTS: &[&str] = &[
        "/tmp",
        "/private/tmp",
        "/var/tmp",
        "/private/var/tmp",
        "/dev/shm",
    ];
    TEMP_ROOTS.iter().any(|root| path.starts_with(root))
}

fn looks_like_version(ver: &str) -> bool {
    let mut bytes = ver.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_digit()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
}

pub(super) fn is_versioned_install_exe(want: &str, process_exe: &str) -> bool {
    if want.is_empty() || want.contains('/') || want == "." || want == ".." {
        return false;
    }
    let path = Path::new(process_exe);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return false;
    }
    if is_temp_path(path) {
        return false;
    }
    if let Ok(canon) = std::fs::canonicalize(path)
        && is_temp_path(&canon)
    {
        return false;
    }
    let comps: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    if comps.len() < 4 {
        return false;
    }
    let n = comps.len();
    if comps[n - 2] != "versions" || comps[n - 3] != want || !looks_like_version(comps[n - 1]) {
        return false;
    }
    let prefix_comps = &comps[..n - 3];
    let mut prefix_path = PathBuf::from("/");
    for seg in prefix_comps {
        prefix_path.push(seg);
    }
    let known_suffix = matches!(
        prefix_comps,
        ["Users" | "home", _, ".local", "share"] | ["Users", _, "Library", "Application Support"]
    );
    let known_prefix = prefix_path.starts_with("/opt/homebrew")
        || prefix_path.starts_with("/usr/local")
        || prefix_path.starts_with("/nix/store");
    let matches_xdg = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && !is_temp_path(p))
        .is_some_and(|xdg| prefix_path == xdg);
    let matches_home = |subpath: &str| {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(subpath))
            .filter(|p| p.is_absolute() && !is_temp_path(p))
            .is_some_and(|dir| prefix_path == dir)
    };
    known_suffix
        || known_prefix
        || matches_xdg
        || matches_home(".local/share")
        || matches_home("Library/Application Support")
}

/// Checks whether the owning OS process matches the rule's `command[0]`, by its OS executable
/// path (never by its process name, which the process can change). `program` is its launch
/// `argv[0]`, `script` an interpreter's script operand (see [`interpreter_script`]).
pub(super) fn process_matches_command(
    want: &str,
    process_exe: &str,
    program: Option<&str>,
    script: Option<&str>,
) -> bool {
    if process_exe.is_empty() {
        return false;
    }
    if want.starts_with('/') {
        if process_exe == want {
            return true;
        }
        if let (Ok(a), Ok(b)) = (
            std::fs::canonicalize(process_exe),
            std::fs::canonicalize(want),
        ) && a == b
        {
            return true;
        }
        // An interpreted program runs as its interpreter: its script is the file named.
        if is_interpreter(thurm_config::executable_name(process_exe))
            && let Some(script) = script
            && script.starts_with('/')
            && let (Ok(a), Ok(b)) = (std::fs::canonicalize(script), std::fs::canonicalize(want))
        {
            return a == b && a.is_file();
        }
        return false;
    }
    let exe_base = thurm_config::executable_name(process_exe);
    if exe_base == want {
        return true;
    }
    // Versioned native binaries symlinked under a bare name (e.g. `~/.local/bin/claude` ->
    // `~/.local/share/claude/versions/2.1.332`): match only via PATH symlink resolution,
    // verified non-temp argv[0] canonical match, or a known versioned install layout.
    if let Some(arg0) = program
        && thurm_config::executable_name(arg0) == want
    {
        if let Some(resolved) = thurm_config::which(want)
            && let (Ok(a), Ok(b)) = (
                std::fs::canonicalize(&resolved),
                std::fs::canonicalize(process_exe),
            )
            && a == b
        {
            return true;
        }
        if arg0.starts_with('/')
            && !is_temp_path(Path::new(arg0))
            && let (Ok(a), Ok(b)) = (
                std::fs::canonicalize(arg0),
                std::fs::canonicalize(process_exe),
            )
            && !is_temp_path(&a)
            && a == b
        {
            return true;
        }
        if is_versioned_install_exe(want, process_exe) {
            return true;
        }
    }
    // Interpreters (`node /opt/homebrew/bin/claude`, `python3 ...`): the script operand must be
    // an existing file named `want`, or one inside the program's known package.
    if is_interpreter(exe_base)
        && let Some(script) = script
        && script.starts_with('/')
        && let Ok(canon) = std::fs::canonicalize(script)
        && canon.is_file()
    {
        return thurm_config::executable_name(script) == want
            || known_interpreter_marker(want, &canon.display().to_string());
    }
    false
}

/// Where the script operand of an interpreter launch is in `argv`: the interpreter is
/// `process_exe`'s name, else `argv[0]`'s. Skips the interpreter's own options, with the
/// values of those that take a separate one; `None` for a mode that runs no script file
/// (`node -e`, `python -m`, `deno task`...), for an interpreter whose launches Thurm cannot
/// parse (`npx`, `uv`), and when no script follows.
pub(super) fn interpreter_script(process_exe: &str, argv: &[String]) -> Option<usize> {
    let exe_name = thurm_config::executable_name(process_exe);
    let name = if is_interpreter(exe_name) {
        exe_name
    } else {
        thurm_config::executable_name(argv.first()?)
    };
    // Options taking a separate value, and options that mean no script file runs.
    let (with_value, no_script): (&[&str], &[&str]) = match name {
        "node" | "nodejs" => (
            &[
                "-r",
                "--require",
                "--import",
                "--loader",
                "--experimental-loader",
                "-C",
                "--conditions",
                "--input-type",
                "--env-file",
                "--env-file-if-exists",
                "--inspect-port",
                "--title",
                "--redirect-warnings",
                "--openssl-config",
                "--icu-data-dir",
                "--diagnostic-dir",
                "--report-dir",
                "--disable-warning",
                "--watch-path",
            ],
            &[
                "-e",
                "--eval",
                "-p",
                "--print",
                "-i",
                "--interactive",
                "-c",
                "--check",
                "--test",
                "-v",
                "--version",
                "-h",
                "--help",
                "--run",
            ],
        ),
        "bun" => (
            &[
                "--cwd",
                "-c",
                "--config",
                "-r",
                "--preload",
                "--env-file",
                "--tsconfig-override",
                "--port",
            ],
            &["-e", "--eval", "-p", "--print"],
        ),
        "deno" => (
            &[
                "-c",
                "--config",
                "--import-map",
                "--lock",
                "--cert",
                "--location",
                "--seed",
                "--env-file",
                "-L",
                "--log-level",
            ],
            &[],
        ),
        "ruby" => (
            &["-r", "-I", "-C", "-E", "--encoding"],
            &["-e", "-v", "--version", "-h", "--help"],
        ),
        "perl" => (&["-I"], &["-e", "-E", "-v", "-h"]),
        "npx" | "uv" => return None,
        n if is_python_exe(n) => (
            &["-W", "-X", "-Q", "--check-hash-based-pycs"],
            &["-c", "-m", "-V", "--version", "-h", "--help"],
        ),
        _ => (&[], &[]),
    };
    let mut i = 1;
    // `deno run [options] script`: anything else runs no script file of the user's.
    if name == "deno" {
        if argv.get(1).map(String::as_str) != Some("run") {
            return None;
        }
        i = 2;
    }
    // `bun run script` or `bun script`; `bun x`, `bun install`... run none.
    let bun_subcommands = [
        "x", "install", "i", "add", "remove", "rm", "update", "test", "build", "create", "init",
        "upgrade", "pm", "link", "unlink", "repl", "exec", "outdated", "publish", "patch",
    ];
    while let Some(arg) = argv.get(i) {
        if arg == "--" {
            return (i + 1 < argv.len()).then_some(i + 1);
        }
        if arg == "-" {
            return None;
        }
        if !arg.starts_with('-') {
            if name == "bun" {
                if arg == "run" {
                    i += 1;
                    continue;
                }
                if bun_subcommands.contains(&arg.as_str()) {
                    return None;
                }
            }
            return Some(i);
        }
        i += 1;
        if arg.starts_with("--") {
            let flag = arg.split_once('=').map_or(arg.as_str(), |(f, _)| f);
            if no_script.contains(&flag) {
                return None;
            }
            if flag == arg && with_value.contains(&flag) {
                i += 1;
            }
            continue;
        }
        // Short options, possibly grouped (`-uc code`, `-Ilib`): one taking a value ends the
        // group, with the rest of it as the value or else the next argument.
        for (pos, c) in arg.char_indices().skip(1) {
            let mut buf = [0u8; 4];
            let opt = format!("-{}", c.encode_utf8(&mut buf));
            if no_script.contains(&opt.as_str()) {
                return None;
            }
            if with_value.contains(&opt.as_str()) {
                if pos + c.len_utf8() == arg.len() {
                    i += 1;
                }
                break;
            }
        }
    }
    None
}

fn is_python_exe(exe: &str) -> bool {
    // macOS Framework / Homebrew Python bundles exec `.../Python.app/Contents/MacOS/Python`.
    exe.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("python"))
}

pub(super) fn is_interpreter(exe: &str) -> bool {
    matches!(
        exe,
        "node" | "bun" | "deno" | "ruby" | "perl" | "uv" | "npx"
    ) || is_python_exe(exe)
}

pub(super) fn known_interpreter_marker(want: &str, script: &str) -> bool {
    match want {
        "claude" => {
            script.contains("@anthropic-ai/claude-code") || script.contains("claude-code/cli")
        }
        "codex" => script.contains("@openai/codex"),
        "gemini" => script.contains("@google/gemini-cli"),
        "opencode" => script.contains("opencode-ai"),
        "pi" => script.contains("@earendil-works/pi-coding-agent"),
        "agy" => script.contains("antigravity-cli"),
        _ => false,
    }
}

/// Finds the first enabled rule matching `argv` (full `command` prefix match, or fallback to
/// `command[0]` when `detected` is false so `drop_flags` still sanitize untrusted records).
pub fn matching_rule<'a>(
    argv: &[String],
    detected: bool,
    rules: &'a [ResumeRule],
) -> Option<&'a ResumeRule> {
    let prog = argv.first()?;
    if detected {
        return rules
            .iter()
            .find(|r| r.enabled && r.detect && r.command.first() == Some(prog));
    }
    rules
        .iter()
        .find(|r| {
            r.enabled
                && !r.command.is_empty()
                && argv.len() >= r.command.len()
                && r.command
                    .iter()
                    .zip(argv.iter())
                    .all(|(pat, actual)| match_element(pat, actual, false))
        })
        .or_else(|| {
            rules
                .iter()
                .find(|r| r.enabled && r.command.first() == Some(prog))
        })
}

/// Strictly parses extra reported flags against `allowed` using the shared flag tokenizer.
/// Rejects positional args, `--`, unlisted flags, or wrong value counts.
pub(super) fn parse_reported_flags(
    extra: &[String],
    allowed: &std::collections::BTreeMap<String, FlagArity>,
) -> Result<Vec<(String, Vec<String>)>, &'static str> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < extra.len() {
        let tok = &extra[i];
        if tok == "--" || !tok.starts_with('-') || tok == "-" {
            return Err("flag_not_listed");
        }
        let (_, pieces) = thurm_config::tokenize_flag_arg(tok, allowed, |_| false);
        i += 1;
        let n_pieces = pieces.len();
        for (idx, piece) in pieces.into_iter().enumerate() {
            let Some(&arity) = allowed.get(&piece.flag) else {
                return Err("flag_not_listed");
            };
            let is_last = idx + 1 == n_pieces;
            match (arity, piece.inline_val) {
                (FlagArity::None, Some(_)) => return Err("flag_value"),
                (FlagArity::None, None) => out.push((piece.flag, Vec::new())),
                (FlagArity::One, Some(v)) => out.push((piece.flag, vec![v.to_owned()])),
                (FlagArity::One, None) => {
                    if !is_last {
                        return Err("flag_value");
                    }
                    let Some(v) = extra.get(i) else {
                        return Err("flag_value");
                    };
                    i += 1;
                    out.push((piece.flag, vec![v.clone()]));
                }
                (FlagArity::Optional, Some(v)) => out.push((piece.flag, vec![v.to_owned()])),
                (FlagArity::Optional, None) => {
                    if is_last
                        && let Some(v) = extra.get(i)
                        && !v.starts_with('-')
                    {
                        i += 1;
                        out.push((piece.flag, vec![v.clone()]));
                    } else {
                        out.push((piece.flag, Vec::new()));
                    }
                }
                (FlagArity::Many, Some(v)) => out.push((piece.flag, vec![v.to_owned()])),
                (FlagArity::Many, None) => {
                    if !is_last {
                        return Err("flag_value");
                    }
                    let mut vals = Vec::new();
                    while let Some(v) = extra.get(i) {
                        if v.starts_with('-') {
                            break;
                        }
                        vals.push(v.clone());
                        i += 1;
                    }
                    if vals.is_empty() {
                        return Err("flag_value");
                    }
                    out.push((piece.flag, vals));
                }
            }
        }
    }
    Ok(out)
}

/// Where an owner's own arguments start in its launch `argv`: after an interpreter's script
/// (none at all when it ran no script file Thurm can find).
pub(super) fn launch_args_start(process_exe: &str, process_argv: &[String]) -> usize {
    let interpreted = is_interpreter(thurm_config::executable_name(process_exe))
        || process_argv
            .first()
            .is_some_and(|a| is_interpreter(thurm_config::executable_name(a)));
    if interpreted {
        interpreter_script(process_exe, process_argv).map_or(process_argv.len(), |k| k + 1)
    } else {
        1
    }
}

/// Extracts occurrences of `allowed` flags from a detected foreground process's argument slice
/// (stops at `--`, skips positional arguments).
fn extract_detected_flags(
    args: &[String],
    allowed: &BTreeMap<String, FlagArity>,
) -> Vec<(String, Vec<String>)> {
    extract_flags_from_slice(args, 0, allowed)
}

/// Occurrences of the listed flags on the owning process's launch `argv`, in order, each with
/// its values (empty for a flag without one).
pub(super) fn extract_launch_flags(
    process_exe: &str,
    process_argv: &[String],
    allowed: &BTreeMap<String, FlagArity>,
) -> Vec<(String, Vec<String>)> {
    let start = launch_args_start(process_exe, process_argv);
    extract_flags_from_slice(process_argv, start, allowed)
}

fn extract_flags_from_slice(
    argv: &[String],
    mut i: usize,
    allowed: &BTreeMap<String, FlagArity>,
) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    while i < argv.len() {
        let tok = &argv[i];
        if tok == "--" {
            break;
        }
        i += 1;
        if !tok.starts_with('-') || tok == "-" {
            continue;
        }
        let (_, pieces) = thurm_config::tokenize_flag_arg(tok, allowed, |_| false);
        let n_pieces = pieces.len();
        for (idx, piece) in pieces.into_iter().enumerate() {
            let Some(&arity) = allowed.get(&piece.flag) else {
                continue;
            };
            let is_last = idx + 1 == n_pieces;
            let mut vals = Vec::new();
            match (arity, piece.inline_val) {
                (FlagArity::None, Some(_)) => continue,
                (FlagArity::None, None) => {}
                (_, Some(v)) => vals.push(v.to_owned()),
                (FlagArity::One, None) => {
                    if !is_last {
                        continue;
                    }
                    let Some(v) = argv.get(i) else {
                        continue;
                    };
                    i += 1;
                    vals.push(v.clone());
                }
                (FlagArity::Optional, None) => {
                    if is_last
                        && let Some(v) = argv.get(i)
                        && !v.starts_with('-')
                    {
                        i += 1;
                        vals.push(v.clone());
                    }
                }
                (FlagArity::Many, None) => {
                    if !is_last {
                        continue;
                    }
                    while let Some(v) = argv.get(i) {
                        if v.starts_with('-') {
                            break;
                        }
                        vals.push(v.clone());
                        i += 1;
                    }
                }
            }
            out.push((piece.flag, vals));
        }
    }
    out
}

/// Whether the reported flags agree with the launch. The occurrences of `preserve` flags must
/// be the launch's, in the same order with the same values (a program may let the last one win,
/// so a reordered list is a different restriction); every other reported occurrence uses up a
/// distinct identical launch occurrence, in any order, and those may be left out.
/// A file flag's value that means the same wherever the program starts: an absolute path,
/// exactly as given, or for a flag that takes it (`json`) the content itself, an inline JSON
/// object or array (as Claude's `--settings` and `--mcp-config` take).
fn absolute_or_inline(value: &str, json: bool) -> bool {
    value.starts_with('/')
        || (json
            && serde_json::from_str::<serde_json::Value>(value)
                .is_ok_and(|v| v.is_object() || v.is_array()))
}

pub(super) fn flags_match_launch(
    reported: &[(String, Vec<String>)],
    launch: &[(String, Vec<String>)],
    preserve: &BTreeMap<String, FlagArity>,
) -> bool {
    let preserved = |occ: &&(String, Vec<String>)| preserve.contains_key(&occ.0);
    if !reported
        .iter()
        .filter(preserved)
        .eq(launch.iter().filter(preserved))
    {
        return false;
    }
    let mut unused: Vec<&(String, Vec<String>)> = launch.iter().filter(|o| !preserved(o)).collect();
    for occ in reported.iter().filter(|o| !preserved(o)) {
        let Some(pos) = unused.iter().position(|l| *l == occ) else {
            return false;
        };
        unused.swap_remove(pos);
    }
    true
}

/// What restore needs of a launch `argv` to re-check trust for the reported `argv`: the
/// program, an interpreter's script, and for each distinct set of flags (with arities) an
/// enabled rule for that command checks, the launch occurrences of those flags parsed with
/// that rule's arities, their values digested with `key`. Everything else (other arguments can
/// hold credentials) stays out of `session.json`.
pub fn launch_evidence(
    process_exe: &str,
    process_argv: &[String],
    argv: &[String],
    rules: &[ResumeRule],
    key: &[u8; 32],
) -> SavedLaunchEvidence {
    let script = interpreter_script(process_exe, process_argv)
        .filter(|_| launch_args_start(process_exe, process_argv) > 1)
        .map(|k| process_argv[k].clone());
    let mut flags: Vec<SavedFlagEvidence> = Vec::new();
    for rule in rules
        .iter()
        .filter(|r| r.enabled && r.command.first().is_some_and(|c| argv.first() == Some(c)))
    {
        let checked = rule.all_checked_flags();
        if checked.is_empty() || flags.iter().any(|f| f.checked == checked) {
            continue;
        }
        let occurrences = extract_launch_flags(process_exe, process_argv, &checked)
            .into_iter()
            .map(|(flag, vals)| (flag, vals.iter().map(|v| digest_value(key, v)).collect()))
            .collect();
        flags.push(SavedFlagEvidence {
            checked,
            occurrences,
        });
    }
    SavedLaunchEvidence {
        program: process_argv.first().cloned().unwrap_or_default(),
        script,
        script_target: None,
        flags,
    }
}

/// A keyed digest (HMAC-SHA256, hex) of a launch flag value, as saved in place of the value.
pub fn digest_value(key: &[u8; 32], value: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
    mac.update(value.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The key saved launch evidence is digested with, and saved records sealed under (see
/// [`load_or_create_key`] in [`thurm_config::resume_key_dir`]). `None` when it can be neither
/// read nor made: records are then not saved, and saved ones fail closed.
pub fn evidence_key() -> Option<[u8; 32]> {
    static KEY: std::sync::Mutex<Option<[u8; 32]>> = std::sync::Mutex::new(None);
    let mut cached = KEY.lock().unwrap_or_else(|e| e.into_inner());
    if cached.is_none() {
        match thurm_config::resume_key_dir()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
            .and_then(|dir| load_or_create_key(&dir))
        {
            Ok(key) => *cached = Some(key),
            Err(e) => log::warn!("program resume evidence key unavailable: {e}"),
        }
    }
    *cached
}

pub(super) const KEY_FILE: &str = "resume-evidence.key";

/// Reads the 32-byte key in `dir/resume-evidence.key`, creating the directory (0700) and the
/// key (0600, random) when missing. Both must be private to this user, the key a regular file.
/// A new key is written and synced under a temporary name and only then linked to its own
/// (never replacing one another daemon made meanwhile), so a crash never leaves a short key.
pub(super) fn load_or_create_key(dir: &Path) -> std::io::Result<[u8; 32]> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    let uid = unsafe { libc::geteuid() };
    let private = |e: &str| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_owned());
    if std::fs::symlink_metadata(dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(private("key directory is not private to current user"));
    }
    let path = dir.join(KEY_FILE);
    if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        let mut key = [0u8; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
        let mut tag = [0u8; 8];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut tag)?;
        let tag: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        let tmp = dir.join(format!(".{KEY_FILE}.{}-{tag}", std::process::id()));
        let published = (|| {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&key)?;
            f.sync_all()?;
            // A link never replaces: when another daemon published first, its key is read.
            match std::fs::hard_link(&tmp, &path) {
                Ok(()) => std::fs::File::open(dir)?.sync_all().map(|()| true),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(e),
            }
        })();
        let _ = std::fs::remove_file(&tmp);
        if published? {
            return Ok(key);
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    let meta = f.metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 || meta.len() != 32 {
        return Err(private(
            "key file is not a private 32-byte file of current user",
        ));
    }
    let mut key = [0u8; 32];
    f.read_exact(&mut key)?;
    Ok(key)
}
