use super::*;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::path::{Path, PathBuf};

use thurm_config::{FlagArity, ResumeProgramsMode, ResumeRule};

use crate::{persist, procinfo};

use super::detect::*;
use super::parse::*;
use super::restore::*;
use super::trust::*;

const SPEC_TOKEN: &str = "dummy-token-replace-me";
const SPEC_TIME: u64 = 1_795_543_200;

fn sign(prefix: &str, token: &str) -> Vec<u8> {
    let mac = compute_mac(prefix.as_bytes(), token);
    let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}:mac={hex}").into_bytes()
}

fn parse_default(body: &[u8], now: u64) -> ParseOutcome {
    let total = 2 + b"7577;".len() + body.len() + 2;
    parse_report(body, total, SPEC_TOKEN, now, |_| None)
}

/// All 4 valid examples from the Program Resume Protocol v0.5 specification, using exact MACs.
#[test]
fn spec_valid_examples_match_verbatim() {
    // 1. Neovim session
    let nvim = b"pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b";
    assert_eq!(
        parse_default(nvim, SPEC_TIME),
        ParseOutcome::Accept(ParsedReport {
            pid: 74877,
            time: SPEC_TIME,
            kind: ReportKind::Set {
                argv: vec![
                    "nvim".into(),
                    "-S".into(),
                    "/home/user/.local/state/nvim/sessions/8f2c1d.vim".into(),
                ],
                cwd: None,
            },
        })
    );

    // 2. Neovim clear
    let clear = b"pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93";
    assert_eq!(
        parse_default(clear, SPEC_TIME),
        ParseOutcome::Accept(ParsedReport {
            pid: 74877,
            time: SPEC_TIME,
            kind: ReportKind::Clear,
        })
    );

    // 3. lazygit with cwd
    let lazygit = b"pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1";
    assert_eq!(
        parse_default(lazygit, SPEC_TIME),
        ParseOutcome::Accept(ParsedReport {
            pid: 74877,
            time: SPEC_TIME,
            kind: ReportKind::Set {
                argv: vec!["lazygit".into()],
                cwd: Some("/home/user/src/project".into()),
            },
        })
    );

    // 4. resume-wrap ssh devbox
    let wrap = b"pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65";
    assert_eq!(
        parse_default(wrap, SPEC_TIME),
        ParseOutcome::Accept(ParsedReport {
            pid: 90412,
            time: SPEC_TIME,
            kind: ReportKind::Set {
                argv: vec!["resume-wrap".into(), "ssh".into(), "devbox".into()],
                cwd: None,
            },
        })
    );
}

/// All 9 invalid examples from the spec's "Invalid reports" table (Ignore vs Reject).
#[test]
fn spec_invalid_table_ignore_vs_reject() {
    // Ignored: wrong MAC
    assert_eq!(
        parse_default(
            b"pid=74877:time=1795543200:argv=bnZpbQ==:mac=0000000000000000000000000000000000000000000000000000000000000000",
            SPEC_TIME
        ),
        ParseOutcome::Ignore
    );
    // Ignored: no MAC
    assert_eq!(
        parse_default(b"pid=74877:time=1795543200:argv=bnZpbQ==", SPEC_TIME),
        ParseOutcome::Ignore
    );
    // Ignored: MAC is not last, even a valid one (accepted at the end, below).
    let body = "pid=74877:time=1795543200:argv=bnZpbQ==";
    let signed = sign(body, SPEC_TOKEN);
    assert!(matches!(
        parse_default(&signed, SPEC_TIME),
        ParseOutcome::Accept(_)
    ));
    let signed = String::from_utf8(signed).unwrap();
    let mac_pair = signed.rsplit(':').next().unwrap();
    assert!(mac_pair.starts_with("mac="));
    let moved = format!("{mac_pair}:{body}");
    assert_eq!(
        parse_default(moved.as_bytes(), SPEC_TIME),
        ParseOutcome::Ignore
    );
    // Ignored: time too far from terminal clock
    let stale = sign("pid=74877:time=1000000000:argv=bnZpbQ==", SPEC_TOKEN);
    assert_eq!(parse_default(&stale, SPEC_TIME), ParseOutcome::Ignore);
    // Ignored: no time key
    let no_time = sign("pid=74877:argv=bnZpbQ==", SPEC_TOKEN);
    assert_eq!(parse_default(&no_time, SPEC_TIME), ParseOutcome::Ignore);
    // Ignored: reserved `?`
    assert_eq!(parse_default(b"?", SPEC_TIME), ParseOutcome::Ignore);

    // Rejected: relative path in argv[0] (`./run.sh`)
    let rel_argv = sign("pid=74877:time=1795543200:argv=Li9ydW4uc2g=", SPEC_TOKEN);
    assert!(matches!(
        parse_default(&rel_argv, SPEC_TIME),
        ParseOutcome::Reject {
            pid: Some(74877),
            ..
        }
    ));
    // Rejected: both argv and clear
    let both = sign(
        "pid=74877:time=1795543200:argv=bnZpbQ==:clear=1",
        SPEC_TOKEN,
    );
    assert!(matches!(
        parse_default(&both, SPEC_TIME),
        ParseOutcome::Reject {
            pid: Some(74877),
            ..
        }
    ));
    // Rejected: relative path in cwd (`project`)
    let rel_cwd = sign(
        "pid=74877:time=1795543200:argv=bnZpbQ==:cwd=cHJvamVjdA==",
        SPEC_TOKEN,
    );
    assert!(matches!(
        parse_default(&rel_cwd, SPEC_TIME),
        ParseOutcome::Reject {
            pid: Some(74877),
            ..
        }
    ));
    // Rejected: unsupported key in `need`
    let need_later = sign(
        "pid=74877:time=1795543200:argv=bnZpbQ==:need=later",
        SPEC_TOKEN,
    );
    assert!(matches!(
        parse_default(&need_later, SPEC_TIME),
        ParseOutcome::Reject {
            pid: Some(74877),
            ..
        }
    ));
}

#[test]
fn parser_edge_cases_padding_controls_order_monotonic_and_limits() {
    // Optional padding accepted, empty middle/trailing argument accepted, keys in any order,
    // unknown key ignored when not in `need`.
    let ok = sign(
        "argv=bnZpbQ,,LVM:future=xyz:need=cwd,argv:cwd=L3RtcA:time=1795543200:pid=42",
        SPEC_TOKEN,
    );
    assert_eq!(
        parse_default(&ok, SPEC_TIME),
        ParseOutcome::Accept(ParsedReport {
            pid: 42,
            time: SPEC_TIME,
            kind: ReportKind::Set {
                argv: vec!["nvim".into(), "".into(), "-S".into()],
                cwd: Some("/tmp".into()),
            },
        })
    );

    // Wrong base64 padding is rejected (`bnZpbQ=` needs `==` or none).
    let bad_pad = sign("pid=42:time=1795543200:argv=bnZpbQ=", SPEC_TOKEN);
    assert!(matches!(
        parse_default(&bad_pad, SPEC_TIME),
        ParseOutcome::Reject { pid: Some(42), .. }
    ));

    // Control characters (LF, NUL, DEL, C1 U+0085) rejected.
    for bad_arg in ["a\nb", "a\0b", "a\x7fb", "a\u{0085}b"] {
        let b64 = base64::engine::general_purpose::STANDARD.encode(bad_arg);
        let body = sign(
            &format!("pid=42:time=1795543200:argv=bnZpbQ==,{b64}"),
            SPEC_TOKEN,
        );
        assert!(
            matches!(
                parse_default(&body, SPEC_TIME),
                ParseOutcome::Reject { pid: Some(42), .. }
            ),
            "control char {bad_arg:?} should be rejected"
        );
    }

    // Bare command starting with `-` is rejected (`-nvim` -> `LW52aW0=`).
    let dash = sign("pid=42:time=1795543200:argv=LW52aW0=", SPEC_TOKEN);
    assert!(matches!(
        parse_default(&dash, SPEC_TIME),
        ParseOutcome::Reject { pid: Some(42), .. }
    ));

    // Empty `argv=` and leading empty element `argv=,LVM=` rejected.
    for bad in [
        "pid=42:time=1795543200:argv=",
        "pid=42:time=1795543200:argv=,LVM=",
    ] {
        let body = sign(bad, SPEC_TOKEN);
        assert!(matches!(
            parse_default(&body, SPEC_TIME),
            ParseOutcome::Reject { pid: Some(42), .. }
        ));
    }

    // Duplicate key rejected, and so is a `mac` key inside the signed prefix.
    let dup = sign(
        "pid=42:time=1795543200:argv=bnZpbQ==:argv=bnZpbQ==",
        SPEC_TOKEN,
    );
    assert!(matches!(
        parse_default(&dup, SPEC_TIME),
        ParseOutcome::Reject { pid: Some(42), .. }
    ));
    let inner_mac = sign(
        &format!(
            "pid=42:time=1795543200:mac={}:argv=bnZpbQ==",
            "0".repeat(64)
        ),
        SPEC_TOKEN,
    );
    assert!(matches!(
        parse_default(&inner_mac, SPEC_TIME),
        ParseOutcome::Reject { pid: Some(42), .. }
    ));

    // Uppercase hex in MAC is ignored.
    let mut upper = sign("pid=42:time=1795543200:clear=1", SPEC_TOKEN);
    let len = upper.len();
    for b in &mut upper[len - 64..] {
        *b = b.to_ascii_uppercase();
    }
    assert_eq!(parse_default(&upper, SPEC_TIME), ParseOutcome::Ignore);

    // Monotonic time per pid: strictly older ignored, equal accepted.
    let body_older = sign("pid=42:time=1795543199:clear=1", SPEC_TOKEN);
    let body_same = sign("pid=42:time=1795543200:clear=1", SPEC_TOKEN);
    assert_eq!(
        parse_report(&body_older, 200, SPEC_TOKEN, SPEC_TIME, |p| (p == 42)
            .then_some(SPEC_TIME)),
        ParseOutcome::Ignore
    );
    assert!(matches!(
        parse_report(&body_same, 200, SPEC_TOKEN, SPEC_TIME, |p| (p == 42)
            .then_some(SPEC_TIME)),
        ParseOutcome::Accept(_)
    ));

    // Clock skew boundary: ±60s accepted, ±61s ignored.
    let at_edge = sign("pid=42:time=1795543260:clear=1", SPEC_TOKEN);
    let past_edge = sign("pid=42:time=1795543261:clear=1", SPEC_TOKEN);
    assert!(matches!(
        parse_default(&at_edge, SPEC_TIME),
        ParseOutcome::Accept(_)
    ));
    assert_eq!(parse_default(&past_edge, SPEC_TIME), ParseOutcome::Ignore);

    // Total length limit enforced AFTER mac+time -> Reject (clears pid).
    let ok_body = sign("pid=42:time=1795543200:argv=bnZpbQ==", SPEC_TOKEN);
    assert!(matches!(
        parse_report(
            &ok_body,
            MAX_REPORT_BYTES + 1,
            SPEC_TOKEN,
            SPEC_TIME,
            |_| None
        ),
        ParseOutcome::Reject { pid: Some(42), .. }
    ));

    // Too many argv elements (> MAX_ARGV) -> Reject.
    let many = std::iter::repeat_n("bnZpbQ==", MAX_ARGV + 1)
        .collect::<Vec<_>>()
        .join(",");
    let many_body = sign(&format!("pid=42:time=1795543200:argv={many}"), SPEC_TOKEN);
    assert!(matches!(
        parse_default(&many_body, SPEC_TIME),
        ParseOutcome::Reject { pid: Some(42), .. }
    ));

    // Unusable pid (overflowing i32::MAX) -> Reject with pid: None.
    let big_pid = sign("pid=99999999999:time=1795543200:clear=1", SPEC_TOKEN);
    assert!(matches!(
        parse_default(&big_pid, SPEC_TIME),
        ParseOutcome::Reject { pid: None, .. }
    ));
}

#[test]
fn token_meets_spec_length_and_charset() {
    let t1 = generate_token().unwrap();
    let t2 = generate_token().unwrap();
    assert_ne!(t1, t2);
    assert!((22..=64).contains(&t1.len()), "len={}", t1.len());
    assert!(
        t1.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    );
}

#[test]
fn repeated_report_is_not_a_change() {
    let mut state = ProgramResumeState::with_token(Some(SPEC_TOKEN.into()));
    let mk = |pid: u32, ancestors: Vec<u32>, order: u64| ResumeRecord {
        pid,
        birth: pid as u64 * 10,
        reported_at: SPEC_TIME,
        argv: vec![format!("prog{pid}")],
        cwd: None,
        cwd_from_report: false,
        first_process: false,
        uid: 1000,
        process_name: format!("prog{pid}"),
        process_exe: format!("/usr/bin/prog{pid}"),
        process_argv: vec![format!("prog{pid}")],
        script_target: None,
        ancestors,
        wrapped: false,
        exited_at_ms: None,
        order,
        env: Vec::new(),
        detected: false,
    };
    assert!(state.upsert(mk(100, vec![10], 1)));
    assert!(state.upsert(mk(200, vec![100, 10], 2)));
    // The newest record reported again, later, is not a change worth saving; an older
    // owner's report moves it to newest, and a changed command is a change.
    assert!(!state.upsert(ResumeRecord {
        reported_at: SPEC_TIME + 5,
        ..mk(200, vec![100, 10], 3)
    }));
    assert!(state.upsert(mk(100, vec![10], 4)));
    assert!(state.upsert(ResumeRecord {
        argv: vec!["prog100".into(), "-x".into()],
        ..mk(100, vec![10], 5)
    }));
}

/// Two sibling owners: the older one was in front at the last save, then the newest comes
/// back to the front and repeats itself. The repeat changes what a save picks: it is saved.
#[test]
fn repeated_report_that_changes_the_winner_is_saved() {
    let mut state = ProgramResumeState::with_token(Some(SPEC_TOKEN.into()));
    let mk = |pid: u32, order: u64| ResumeRecord {
        pid,
        birth: pid as u64 * 10,
        reported_at: SPEC_TIME,
        argv: vec![format!("prog{pid}")],
        cwd: None,
        cwd_from_report: false,
        first_process: false,
        uid: 1000,
        process_name: format!("prog{pid}"),
        process_exe: format!("/usr/bin/prog{pid}"),
        process_argv: vec![format!("prog{pid}")],
        script_target: None,
        ancestors: vec![10],
        wrapped: false,
        exited_at_ms: None,
        order,
        env: Vec::new(),
        detected: false,
    };
    // Each owner leads its own process group.
    let pgrp = |r: &ResumeRecord| Some(r.pid);
    assert!(state.accept_with(mk(100, 1), Some(100), pgrp));
    assert!(state.accept_with(mk(200, 2), Some(200), pgrp));
    // Saved while 100 was in front: 100 was picked.
    state.saved_winner = state.chosen_with(Some(100), pgrp).map(|r| (r.pid, r.birth));
    assert_eq!(state.saved_winner, Some((100, 1000)));
    // 200 is in front again and repeats its report: not a new record, but a new pick.
    let repeat = ResumeRecord {
        reported_at: SPEC_TIME + 5,
        ..mk(200, 3)
    };
    assert!(state.accept_with(repeat.clone(), Some(200), pgrp));
    // Once that pick is saved, the same repeat is nothing new.
    state.saved_winner = Some((200, 2000));
    assert!(!state.accept_with(ResumeRecord { order: 4, ..repeat }, Some(200), pgrp));
}

#[test]
fn record_hierarchy_and_exit_grace() {
    let mut state = ProgramResumeState::with_token(Some(SPEC_TOKEN.into()));
    let mk = |pid: u32, ancestors: Vec<u32>, order: u64| ResumeRecord {
        pid,
        birth: pid as u64 * 10,
        reported_at: SPEC_TIME,
        argv: vec![format!("prog{pid}")],
        cwd: None,
        cwd_from_report: false,
        first_process: false,
        uid: 1000,
        process_name: format!("prog{pid}"),
        process_exe: format!("/usr/bin/prog{pid}"),
        process_argv: vec![format!("prog{pid}")],
        script_target: None,
        ancestors,
        wrapped: false,
        exited_at_ms: None,
        order,
        env: Vec::new(),
        detected: false,
    };
    // Parent (100) and child (200, whose ancestors include 100): ancestor wins even if child
    // reported later and is in the foreground.
    // Each owner leads its own process group here, except 400 (below).
    let pgrp = |r: &ResumeRecord| Some(if r.pid == 400 { 4000 } else { r.pid });
    state.upsert(mk(100, vec![10], 1));
    state.upsert(mk(200, vec![100, 10], 2));
    assert_eq!(state.chosen_with(Some(200), pgrp).map(|r| r.pid), Some(100));

    // Sibling (300, not a descendant of 100): foreground wins; otherwise most recent wins.
    state.upsert(mk(300, vec![10], 3));
    assert_eq!(state.chosen_with(Some(100), pgrp).map(|r| r.pid), Some(100));
    assert_eq!(state.chosen_with(Some(300), pgrp).map(|r| r.pid), Some(300));
    assert_eq!(state.chosen_with(None, pgrp).map(|r| r.pid), Some(300));

    // A foreground pipeline's reporter that is not its group leader (400 in group 4000)
    // still beats a more recent background record (500).
    state.upsert(mk(400, vec![10], 4));
    state.upsert(mk(500, vec![10], 5));
    assert_eq!(
        state.chosen_with(Some(4000), pgrp).map(|r| r.pid),
        Some(400)
    );
    assert_eq!(state.chosen_with(None, pgrp).map(|r| r.pid), Some(500));
    state.remove_owner(400);
    state.remove_owner(500);

    // Exit grace: owner 300 dies at t=1000 -> kept at t=2500 (<2s), removed at t=3000 (>=2s).
    let birth = |pid: u32| (pid != 300).then_some(pid as u64 * 10);
    assert!(!state.poll_liveness_with(1000, birth));
    assert_eq!(state.records.len(), 3);
    assert!(!state.poll_liveness_with(2500, birth));
    assert_eq!(state.records.len(), 3);
    assert!(state.poll_liveness_with(3000, birth));
    assert_eq!(state.records.len(), 2);
    assert!(!state.records.iter().any(|r| r.pid == 300));
}

#[test]
fn trust_rules_flags_dirs_process_and_symlinks() {
    let rules = thurm_config::builtin_resume_rules();
    let claude_argv = vec![
        "claude".into(),
        "--resume".into(),
        "4394937c-b07a-4bd5-b6d0-034e7091ff1f".into(),
        "--model".into(),
        "opus".into(),
    ];
    // Valid claude launched with --model=opus
    let ok = TrustSubject {
        argv: &claude_argv,
        cwd: Some("/tmp"),
        process_exe: "/Users/me/.local/share/claude/versions/2.1.332",
        launch: Launch::Live(&["claude".into(), "--model=opus".into()]),
        wrapped: false,
        detected: false,
    };
    assert_eq!(
        evaluate_trust_with_root(&ok, ResumeProgramsMode::Rules, &rules, false, false),
        TrustVerdict::Trusted {
            rule: Some("claude".into()),
            rule_idx: Some(0),
            dirs_restricted: false,
            pin_exe: true,
        }
    );
    // Running as root is always refused even in `all` mode.
    assert_eq!(
        evaluate_trust_with_root(&ok, ResumeProgramsMode::All, &rules, false, true),
        TrustVerdict::Untrusted("running_as_root")
    );

    // Escalated flag not present at launch -> rejected (`flags_differ`)
    let escalated = TrustSubject {
        launch: Launch::Live(&["claude".into()]),
        ..ok
    };
    assert_eq!(
        evaluate_trust_with_root(&escalated, ResumeProgramsMode::Rules, &rules, false, false),
        TrustVerdict::Untrusted("flags_differ")
    );

    // Wrong process trying to claim claude -> `program_differs`
    let spoofed_proc = TrustSubject {
        process_exe: "/bin/bash",
        launch: Launch::Live(&["bash".into()]),
        ..ok
    };
    assert_eq!(
        evaluate_trust_with_root(
            &spoofed_proc,
            ResumeProgramsMode::Rules,
            &rules,
            false,
            false
        ),
        TrustVerdict::Untrusted("program_differs")
    );

    // Wrapped under sandbox/agent -> `wrapped` in both Rules and All modes
    let wrapped = TrustSubject {
        wrapped: true,
        ..ok
    };
    assert_eq!(
        evaluate_trust_with_root(&wrapped, ResumeProgramsMode::Rules, &rules, false, false),
        TrustVerdict::Untrusted("wrapped")
    );
    assert_eq!(
        evaluate_trust_with_root(&wrapped, ResumeProgramsMode::All, &rules, false, false),
        TrustVerdict::Untrusted("wrapped")
    );

    // Symlink escape under `<under:DIR>` blocked when `verify_fs = true`
    let root = std::env::temp_dir().join(format!("thurm-resume-sym-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let allowed = root.join("sessions");
    let outside = root.join("outside");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let real_outside = outside.join("evil.vim");
    std::fs::write(&real_outside, "").unwrap();
    let link = allowed.join("work.vim");
    std::os::unix::fs::symlink(&real_outside, &link).unwrap();
    let good = allowed.join("ok.vim");
    std::fs::write(&good, "").unwrap();

    let nvim_rule = vec![ResumeRule {
        name: "nvim".into(),
        enabled: true,
        command: vec![
            "nvim".into(),
            "-S".into(),
            format!("<under:{}>", allowed.display()),
        ],
        match_process: true,
        ..Default::default()
    }];
    let link_argv = vec!["nvim".into(), "-S".into(), link.display().to_string()];
    let link_subj = TrustSubject {
        argv: &link_argv,
        cwd: Some("/tmp"),
        process_exe: "/usr/bin/nvim",
        launch: Launch::Live(&["nvim".into()]),
        wrapped: false,
        detected: false,
    };
    // Lexical passes, canonical symlink check rejects!
    assert_eq!(
        evaluate_trust_with_root(
            &link_subj,
            ResumeProgramsMode::Rules,
            &nvim_rule,
            false,
            false
        ),
        TrustVerdict::Trusted {
            rule: Some("nvim".into()),
            rule_idx: Some(0),
            dirs_restricted: false,
            pin_exe: true,
        }
    );
    assert_eq!(
        evaluate_trust_with_root(
            &link_subj,
            ResumeProgramsMode::Rules,
            &nvim_rule,
            true,
            false
        ),
        TrustVerdict::Untrusted("no_rule")
    );
    let good_argv = vec!["nvim".into(), "-S".into(), good.display().to_string()];
    let good_subj = TrustSubject {
        argv: &good_argv,
        ..link_subj
    };
    assert_eq!(
        evaluate_trust_with_root(
            &good_subj,
            ResumeProgramsMode::Rules,
            &nvim_rule,
            true,
            false
        ),
        TrustVerdict::Trusted {
            rule: Some("nvim".into()),
            rule_idx: Some(0),
            dirs_restricted: false,
            pin_exe: true,
        }
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn display_escaping_neutralizes_bidi_and_control_chars() {
    let evil = "nvim \u{202E}txt.exe\n\x1b[31m";
    let escaped = escape_display(evil);
    assert!(!escaped.contains('\u{202E}'));
    assert!(!escaped.contains('\n'));
    assert!(!escaped.contains('\x1b'));
    assert!(escaped.contains("\\u{202E}"));
}

#[test]
fn tickets_are_random_hex_and_compare_exactly() {
    let a = generate_ticket().unwrap();
    let b = generate_ticket().unwrap();
    assert!(is_ticket(&a) && is_ticket(&b) && a != b);
    assert!(ticket_eq(&a, &a.clone()));
    assert!(!ticket_eq(&a, &b));
    assert!(!ticket_eq(&a, &a[..31]));
    assert!(!is_ticket("/tmp/resume-x.json"));
    assert!(!is_ticket(&a.to_uppercase()));
}

#[test]
fn resume_enters_only_the_checked_directory() {
    let root = std::env::temp_dir().join(format!("thurm-enter-{}", std::process::id()));
    let (a, b) = (root.join("a"), root.join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let a_str = a.display().to_string();
    let id_b = dir_identity(&b.display().to_string()).unwrap();
    // Swapped since the check: refused, the process stays where it was.
    let here = std::env::current_dir().unwrap();
    assert!(enter_dir(&a_str, Some(id_b)).is_err());
    assert_eq!(std::env::current_dir().unwrap(), here);
    let _ = std::fs::remove_dir_all(&root);
}

/// The executable's directory is pinned as it was when the report was accepted: replaced
/// by a symlink since (to a directory of someone else's), it pins nothing, rather than the
/// directory the link now leads to.
/// An allowed directory under one another principal may change (writable by others, not
/// sticky) can itself be swapped: a path under it is not trusted, however its own
/// directories are kept.
/// A program found where a rule pinned it still runs only if nobody else can change it: a
/// file others may write, or one in a directory others may write, is refused.
#[test]
fn a_pinned_program_others_can_change_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("thurm-pin-shared-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let prog = bin.join("prog");
    std::fs::write(&prog, "#!/bin/sh\n").unwrap();
    let mode = |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m));
    mode(&prog, 0o755).unwrap();
    let pins = vec![bin.display().to_string()];
    let path = bin.as_os_str();
    assert!(pinned_program("prog", Some(path), &pins).is_ok());
    mode(&prog, 0o757).unwrap();
    assert!(pinned_program("prog", Some(path), &pins).is_err());
    mode(&prog, 0o755).unwrap();
    mode(&bin, 0o757).unwrap();
    assert!(pinned_program("prog", Some(path), &pins).is_err());
    mode(&bin, 0o755).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_directory_above_the_allowed_one_counts_too() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("thurm-base-above-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (open, closed) = (root.join("open"), root.join("closed"));
    for d in [&open, &closed] {
        std::fs::create_dir_all(d.join("base/sub")).unwrap();
    }
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
    let target = |d: &Path| d.join("base/sub/file");
    assert!(!others_can_retarget(&closed.join("base"), &target(&closed)));
    assert!(others_can_retarget(&open.join("base"), &target(&open)));
    // Sticky, the entry being this user's: it can't be swapped.
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
    assert!(!others_can_retarget(&open.join("base"), &target(&open)));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_redirected_executable_directory_pins_nothing() {
    let root = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("thurm-pin-moved-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (bin, other) = (root.join("bin"), root.join("other"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let exe = bin.join("prog").display().to_string();
    assert_eq!(pin_dirs(&exe, None), vec![bin.display().to_string()]);
    std::fs::remove_dir(&bin).unwrap();
    std::os::unix::fs::symlink(&other, &bin).unwrap();
    assert!(pin_dirs(&exe, None).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pinned_program_must_resolve_into_the_trusted_directory() {
    use std::os::unix::fs::PermissionsExt;
    // Canonical, as an executable's path the OS reports is (macOS's temp dir is behind
    // the `/var` symlink).
    let root = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("thurm-pin-{}", std::process::id()));
    let (good, evil) = (root.join("good"), root.join("evil"));
    for d in [&good, &evil] {
        std::fs::create_dir_all(d).unwrap();
        let f = d.join("prog");
        std::fs::write(&f, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let pins = pin_dirs(&good.join("prog").display().to_string(), None);
    assert_eq!(pins.len(), 1);
    let path = format!("{}:{}", good.display(), evil.display());
    let got = pinned_program("prog", Some(path.as_ref()), &pins).unwrap();
    assert!(got.ends_with("/good/prog"), "{got}");
    // A same-named program earlier on PATH is refused, not skipped.
    let path = format!("{}:{}", evil.display(), good.display());
    assert!(pinned_program("prog", Some(path.as_ref()), &pins).is_err());
    // Relative entries are never searched.
    assert!(pinned_program("prog", Some("good".as_ref()), &pins).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_unnamed_rule_still_pins_the_executable() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("thurm-pin-anon-{}", std::process::id()));
    let (good, evil) = (root.join("good"), root.join("evil"));
    for d in [&good, &evil] {
        std::fs::create_dir_all(d).unwrap();
        let f = d.join("prog");
        std::fs::write(&f, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let exe = good.join("prog").display().to_string();
    let mut rules = [ResumeRule {
        command: strings(&["prog", "<id>"]),
        ..Default::default()
    }];
    assert!(rules[0].name.is_empty() && rules[0].match_process);
    let argv = strings(&["prog", "abc"]);
    let launch = strings(&["prog"]);
    let verdict = |rules: &[ResumeRule]| {
        evaluate_trust_with_root(
            &TrustSubject {
                argv: &argv,
                cwd: Some("/tmp"),
                process_exe: &exe,
                launch: Launch::Live(&launch),
                wrapped: false,
                detected: false,
            },
            ResumeProgramsMode::Rules,
            rules,
            false,
            false,
        )
    };
    // Trusted by its executable, without a name: the pin comes with the verdict.
    let TrustVerdict::Trusted { rule, pin_exe, .. } = verdict(&rules) else {
        panic!("unnamed rule should trust the report");
    };
    assert_eq!(rule, None);
    assert!(pin_exe);
    // So a same-named program earlier on the restored PATH is refused.
    let pins = pin_dirs(&exe, None);
    let path = format!("{}:{}", evil.display(), good.display());
    assert!(pinned_program("prog", Some(path.as_ref()), &pins).is_err());
    // A rule that does not match the process has nothing to pin to.
    rules[0].match_process = false;
    assert!(matches!(
        verdict(&rules),
        TrustVerdict::Trusted { pin_exe: false, .. }
    ));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pinned_program_passes_over_what_path_lookup_skips() {
    use std::os::unix::fs::PermissionsExt;
    // Canonical, as an executable's path the OS reports is (macOS's temp dir is behind
    // the `/var` symlink).
    let root = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("thurm-pin-skip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (plain, folder, dangling, good, evil) = (
        root.join("plain"),
        root.join("folder"),
        root.join("dangling"),
        root.join("good"),
        root.join("evil"),
    );
    for d in [&plain, &folder, &dangling, &good, &evil] {
        std::fs::create_dir_all(d).unwrap();
    }
    // Shadows a shell would not run: a file without execute permission, a directory, a
    // symlink to nothing.
    std::fs::write(plain.join("prog"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(plain.join("prog"), std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::create_dir(folder.join("prog")).unwrap();
    std::os::unix::fs::symlink(root.join("nowhere"), dangling.join("prog")).unwrap();
    for d in [&good, &evil] {
        let f = d.join("prog");
        std::fs::write(&f, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let pins = pin_dirs(&good.join("prog").display().to_string(), None);
    let path = format!(
        "{}:{}:{}:{}",
        plain.display(),
        folder.display(),
        dangling.display(),
        good.display()
    );
    let got = pinned_program("prog", Some(path.as_ref()), &pins).unwrap();
    assert!(got.ends_with("/good/prog"), "{got}");
    // A runnable one outside the pin, after the shadows, is still refused.
    let path = format!("{}:{}:{}", plain.display(), evil.display(), good.display());
    assert!(pinned_program("prog", Some(path.as_ref()), &pins).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_launcher_symlink_is_pinned_where_its_script_is() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("thurm-pin-script-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (bin, pkg) = (root.join("bin"), root.join("lib/tool/dist"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&pkg).unwrap();
    let script = pkg.join("cli.js");
    std::fs::write(&script, "#!/usr/bin/env node\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let launcher = bin.join("tool");
    std::os::unix::fs::symlink(&script, &launcher).unwrap();
    // `node <bin>/tool`: the script operand is the launcher as invoked, and the record
    // keeps the file it resolved to then.
    let launch = strings(&["node", &launcher.display().to_string()]);
    let target = std::fs::canonicalize(&script).unwrap();
    let rec = ResumeRecord {
        pid: 1,
        birth: 1,
        reported_at: SPEC_TIME,
        argv: strings(&["tool"]),
        cwd: None,
        cwd_from_report: false,
        first_process: false,
        uid: 0,
        process_name: "node".into(),
        process_exe: "/usr/bin/node".into(),
        process_argv: launch,
        script_target: Some(target.display().to_string()),
        ancestors: Vec::new(),
        wrapped: false,
        exited_at_ms: None,
        order: 0,
        env: Vec::new(),
        detected: false,
    };
    let saved = rec.to_saved(&[], &[0; 32]);
    let pins = saved_pin_dirs(&saved.process_exe, saved.launch.as_ref());
    let pkg_dir = std::fs::canonicalize(&pkg).unwrap().display().to_string();
    assert!(pins.contains(&pkg_dir), "{pins:?}");
    let path = bin.display().to_string();
    let got = pinned_program("tool", Some(path.as_ref()), &pins).unwrap();
    assert!(got.ends_with("/dist/cli.js"), "{got}");

    // Pointed into another directory before the restore: the pin stays where the trusted
    // script was, and the launcher now leads out of it.
    let other = root.join("elsewhere");
    std::fs::create_dir_all(&other).unwrap();
    let evil = other.join("cli.js");
    std::fs::write(&evil, "#!/usr/bin/env node\n").unwrap();
    std::fs::set_permissions(&evil, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_file(&launcher).unwrap();
    std::os::unix::fs::symlink(&evil, &launcher).unwrap();
    let pins = saved_pin_dirs(&saved.process_exe, saved.launch.as_ref());
    assert!(pins.contains(&pkg_dir), "{pins:?}");
    let other_dir = std::fs::canonicalize(&other).unwrap().display().to_string();
    assert!(!pins.contains(&other_dir), "{pins:?}");
    assert!(pinned_program("tool", Some(path.as_ref()), &pins).is_err());

    // A script saved without the file it resolved to pins nothing.
    let mut old = saved.launch.clone().unwrap();
    old.script_target = None;
    assert!(saved_pin_dirs(&saved.process_exe, Some(&old)).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_searchable_unreadable_directory_can_be_entered() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let root = std::env::temp_dir().join(format!("thurm-enter-x-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("search-only");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o311)).unwrap();
    let dir_str = dir.display().to_string();
    let id = dir_identity(&dir_str).unwrap();
    let fd = open_dir_for_search(&dir_str);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fd = fd.unwrap();
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) }, 0);
    assert_eq!((st.st_dev as u64, st.st_ino as u64), id);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_absolute_rule_matches_its_script_run_by_an_interpreter() {
    let root = std::env::temp_dir().join(format!("thurm-abs-script-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (a, b) = (root.join("a"), root.join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let (tool, other) = (a.join("tool"), b.join("tool"));
    std::fs::write(&tool, "#!/usr/bin/env python3\n").unwrap();
    std::fs::write(&other, "#!/usr/bin/env python3\n").unwrap();
    let link = root.join("tool-link");
    std::os::unix::fs::symlink(&tool, &link).unwrap();
    let want = tool.display().to_string();
    let py = "/usr/bin/python3";
    assert!(process_matches_command(
        &want,
        py,
        Some("python3"),
        Some(&want)
    ));
    // The same file through a symlink.
    let via = link.display().to_string();
    assert!(process_matches_command(
        &want,
        py,
        Some("python3"),
        Some(&via)
    ));
    // Another script of the same name is not the one the rule names.
    let other = other.display().to_string();
    assert!(!process_matches_command(
        &want,
        py,
        Some("python3"),
        Some(&other)
    ));
    // Nor is the script of a program that is no interpreter.
    assert!(!process_matches_command(
        &want,
        "/usr/bin/env",
        Some("env"),
        Some(&want)
    ));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn exec_lookup_never_falls_back_to_a_shell() {
    let err = |code| std::io::Error::from_raw_os_error(code);
    // A text file without `#!`: the search stops with ENOEXEC, nothing else is tried.
    let mut tried = Vec::new();
    let e = exec_no_shell_fallback("prog", Some("/a:/b:/c".as_ref()), |c| {
        tried.push(c.to_str().unwrap().to_owned());
        if c.to_str().unwrap() == "/b/prog" {
            err(libc::ENOEXEC)
        } else {
            err(libc::ENOENT)
        }
    });
    assert_eq!(e.raw_os_error(), Some(libc::ENOEXEC));
    assert_eq!(tried, ["/a/prog", "/b/prog"]);
    // Not executable here, missing elsewhere: permission denied, as execvp reports it.
    let e = exec_no_shell_fallback("prog", Some(":/x".as_ref()), |c| {
        if c.to_str().unwrap() == "./prog" {
            err(libc::EACCES)
        } else {
            err(libc::ENOENT)
        }
    });
    assert_eq!(e.raw_os_error(), Some(libc::EACCES));
    // A path is tried as given, PATH unused.
    let mut tried = Vec::new();
    exec_no_shell_fallback("./bin/x", Some("/a".as_ref()), |c| {
        tried.push(c.to_str().unwrap().to_owned());
        err(libc::ENOENT)
    });
    assert_eq!(tried, ["./bin/x"]);

    // For real: an executable text file without `#!` is refused, a shebang script runs.
    let dir = std::env::temp_dir().join(format!("thurm-resume-exec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, body: &str| {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write("noshebang", "touch ran\n");
    write("script", "#!/bin/sh\nexit 7\n");
    let run = |name: &str| {
        let status = crate::pty::status_locked(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "program_resume::tests::exec_child",
                    "--nocapture",
                ])
                .env("THURM_TEST_EXEC", dir.join(name))
                .current_dir(&dir),
        )
        .unwrap();
        status.code()
    };
    assert_eq!(run("script"), Some(7));
    assert_ne!(run("noshebang"), Some(0));
    assert!(!dir.join("ran").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Helper for `exec_lookup_never_falls_back_to_a_shell`: execs `$THURM_TEST_EXEC`.
#[test]
fn exec_child() {
    let Some(prog) = std::env::var_os("THURM_TEST_EXEC") else {
        return;
    };
    let prog = CString::new(prog.as_encoded_bytes()).unwrap();
    let argv = [prog.as_ptr(), std::ptr::null()];
    let e = exec_no_shell_fallback(prog.to_str().unwrap(), None, |c| {
        unsafe { libc::execv(c.as_ptr(), argv.as_ptr()) };
        std::io::Error::last_os_error()
    });
    assert_eq!(e.raw_os_error(), Some(libc::ENOEXEC));
    std::process::exit(126);
}

/// A relative path in a flag that names a file (`--settings ./s.json`) is only the same file
/// in the directory the program was launched in, which isn't known: not trusted, wherever
/// it would resume. An absolute path, inline JSON or a flag that names no file is.
#[test]
fn relative_file_flags_are_not_trusted() {
    let rules = thurm_config::builtin_resume_rules();
    let id = "4394937c-b07a-4bd5-b6d0-034e7091ff1f";
    let check = |flags: &[&str]| {
        let argv: Vec<String> = ["claude", "--resume", id]
            .iter()
            .chain(flags)
            .map(|s| s.to_string())
            .collect();
        let launch: Vec<String> = ["claude"]
            .iter()
            .chain(flags)
            .map(|s| s.to_string())
            .collect();
        evaluate_trust_with_root(
            &TrustSubject {
                argv: &argv,
                cwd: Some("/work"),
                process_exe: "/Users/me/.local/share/claude/versions/2.1.332",
                launch: Launch::Live(&launch),
                wrapped: false,
                detected: false,
            },
            ResumeProgramsMode::Rules,
            &rules,
            false,
            false,
        )
    };
    let relative = TrustVerdict::Untrusted("flags_relative_path");
    assert_eq!(check(&["--settings", "./s.json"]), relative);
    assert_eq!(check(&["--settings", "s.json"]), relative);
    assert_eq!(check(&["--mcp-config", "/m.json", "m2.json"]), relative);
    // Looks like JSON but isn't (a file named so), or an absolute path after spaces the
    // program keeps: relative files too.
    assert_eq!(check(&["--settings", "{s.json"]), relative);
    assert_eq!(check(&["--settings", "[1"]), relative);
    assert_eq!(check(&["--settings", " /s.json"]), relative);
    let trusted = |v| matches!(v, TrustVerdict::Trusted { .. });
    assert!(trusted(check(&["--settings", "/s.json"])));
    assert!(trusted(check(&["--settings", r#"{"permissions":{}}"#])));
    assert!(trusted(check(&["--mcp-config", r#" {"mcpServers":{}}"#])));
    assert!(trusted(check(&["--setting-sources", "user"])));
}

#[test]
fn launch_flags_match_by_occurrence_and_keep_restrictions() {
    let rules = thurm_config::builtin_resume_rules();
    let id = "4394937c-b07a-4bd5-b6d0-034e7091ff1f";
    let argv = |extra: &[&str]| -> Vec<String> {
        ["claude", "--resume", id]
            .iter()
            .chain(extra)
            .map(|s| s.to_string())
            .collect()
    };
    let check = |report: &[&str], launch: &[&str]| {
        let argv = argv(report);
        let launch: Vec<String> = launch.iter().map(|s| s.to_string()).collect();
        evaluate_trust_with_root(
            &TrustSubject {
                argv: &argv,
                cwd: Some("/tmp"),
                process_exe: "/Users/me/.local/share/claude/versions/2.1.332",
                launch: Launch::Live(&launch),
                wrapped: false,
                detected: false,
            },
            ResumeProgramsMode::Rules,
            &rules,
            false,
            false,
        )
    };
    let trusted = TrustVerdict::Trusted {
        rule: Some("claude".into()),
        rule_idx: Some(0),
        dirs_restricted: false,
        pin_exe: true,
    };
    let differ = TrustVerdict::Untrusted("flags_differ");

    // Multi-value flags compare as whole, ordered lists.
    let launch = ["claude", "--add-dir", "/a", "/b"];
    assert_eq!(check(&["--add-dir", "/a", "/b"], &launch), trusted);
    assert_eq!(check(&["--add-dir", "/b", "/a"], &launch), differ);
    assert_eq!(check(&["--add-dir", "/a"], &launch), differ);
    // One launch occurrence backs one reported occurrence.
    assert_eq!(
        check(
            &["--model", "opus", "--model", "opus"],
            &["claude", "--model", "opus"]
        ),
        differ
    );

    // Restrictions given at launch survive, even when the report adds no flags.
    let strict = ["claude", "--strict-mcp-config", "--mcp-config", "/m.json"];
    assert_eq!(check(&[], &strict), differ);
    assert_eq!(check(&["--strict-mcp-config"], &strict), differ);
    assert_eq!(
        check(&["--strict-mcp-config", "--mcp-config", "/m.json"], &strict),
        trusted
    );
    assert_eq!(
        check(
            &["--disallowed-tools", "Bash"],
            &["claude", "--disallowed-tools", "Bash", "Edit"]
        ),
        differ
    );
    assert_eq!(check(&[], &["claude"]), trusted);
    // Explicit settings and the settings sources supply permission and sandbox rules: a
    // report must carry them over, unchanged.
    let settings = [
        "claude",
        "--settings",
        "/s.json",
        "--setting-sources",
        "user",
    ];
    assert_eq!(check(&[], &settings), differ);
    assert_eq!(check(&["--settings", "/s.json"], &settings), differ);
    assert_eq!(check(&["--setting-sources", "user"], &settings), differ);
    assert_eq!(
        check(
            &["--settings", "/other.json", "--setting-sources", "user"],
            &settings
        ),
        differ
    );
    assert_eq!(
        check(
            &["--settings", "/s.json", "--setting-sources", "user,project"],
            &settings
        ),
        differ
    );
    assert_eq!(
        check(
            &["--settings", "/s.json", "--setting-sources", "user"],
            &settings
        ),
        trusted
    );
    // Nothing to check restrictions against: refused.
    let mut unmatched = rules.clone();
    unmatched[0].match_process = false;
    assert_eq!(
        evaluate_trust_with_root(
            &TrustSubject {
                argv: &argv(&[]),
                cwd: Some("/tmp"),
                process_exe: "",
                launch: Launch::Live(&[]),
                wrapped: false,
                detected: false,
            },
            ResumeProgramsMode::Rules,
            &unmatched,
            false,
            false,
        ),
        TrustVerdict::Untrusted("launch_unreadable")
    );

    // The process name is not evidence: only the executable path counts.
    assert_eq!(
        evaluate_trust_with_root(
            &TrustSubject {
                argv: &argv(&[]),
                cwd: Some("/tmp"),
                process_exe: "/usr/bin/python3",
                launch: Launch::Live(&["claude".into()]),
                wrapped: false,
                detected: false,
            },
            ResumeProgramsMode::Rules,
            &rules,
            false,
            false,
        ),
        TrustVerdict::Untrusted("program_differs")
    );
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn saved_launch_evidence_keeps_only_digests_of_what_rules_check() {
    let rules = thurm_config::builtin_resume_rules();
    let key = [7u8; 32];
    let id = "4394937c-b07a-4bd5-b6d0-034e7091ff1f";
    let exe = "/Users/me/.local/share/claude/versions/2.1.332";
    let launch = strings(&[
        "claude",
        "--api-key",
        "sk-secret",
        "--model=opus",
        "positional-secret",
        "--add-dir",
        "/a",
        "/b",
        "--strict-mcp-config",
        "--mcp-config",
        "{\"token\":\"secret\"}",
        "--permission-mode",
        "-weird",
    ]);
    let report = strings(&[
        "claude",
        "--resume",
        id,
        "--strict-mcp-config",
        "--mcp-config",
        "{\"token\":\"secret\"}",
        "--permission-mode",
        "-weird",
    ]);
    let saved = launch_evidence(exe, &launch, &report, &rules, &key);
    let json = serde_json::to_string(&saved).unwrap();
    assert!(!json.contains("secret") && !json.contains("opus"), "{json}");
    assert_eq!(saved.program, "claude");
    assert_eq!(saved.flags.len(), 1, "only the claude rule applies");
    assert_eq!(saved.flags[0].checked, rules[0].all_checked_flags());

    let subject = |argv: &'_ [String], evidence, key| -> TrustVerdict {
        evaluate_trust_with_root(
            &TrustSubject {
                argv,
                cwd: Some("/tmp"),
                process_exe: exe,
                launch: Launch::Saved { evidence, key },
                wrapped: false,
                detected: false,
            },
            ResumeProgramsMode::Rules,
            &rules,
            false,
            false,
        )
    };
    // The saved digests check the same report the live launch did.
    assert!(matches!(
        subject(&report, Some(&saved), Some(&key)),
        TrustVerdict::Trusted { .. }
    ));
    // A dropped restriction, a changed value, a different key, or no evidence: refused.
    let dropped = strings(&["claude", "--resume", id, "--strict-mcp-config"]);
    assert_eq!(
        subject(&dropped, Some(&saved), Some(&key)),
        TrustVerdict::Untrusted("flags_differ")
    );
    assert_eq!(
        subject(&report, Some(&saved), Some(&[8u8; 32])),
        TrustVerdict::Untrusted("flags_differ")
    );
    assert_eq!(
        subject(&report, None, Some(&key)),
        TrustVerdict::Untrusted("evidence_missing")
    );
    assert_eq!(
        subject(&report, Some(&saved), None),
        TrustVerdict::Untrusted("evidence_missing")
    );
    // A rule checking a flag the evidence did not cover (or with another arity) finds no
    // evidence for it, rather than taking it as absent at launch.
    let mut stricter = rules.clone();
    stricter[0]
        .preserve_flags
        .insert("--sandbox-profile".into(), FlagArity::One);
    assert_eq!(
        evaluate_trust_with_root(
            &TrustSubject {
                argv: &report,
                cwd: Some("/tmp"),
                process_exe: exe,
                launch: Launch::Saved {
                    evidence: Some(&saved),
                    key: Some(&key),
                },
                wrapped: false,
                detected: false,
            },
            ResumeProgramsMode::Rules,
            &stricter,
            false,
            false,
        ),
        TrustVerdict::Untrusted("evidence_missing")
    );

    // An interpreter keeps its script, not its own options.
    let node = strings(&[
        "node",
        "--max-old-space-size=99",
        "/opt/cli.js",
        "--token",
        "x",
    ]);
    let saved = launch_evidence("/usr/bin/node", &node, &report, &rules, &key);
    assert_eq!(saved.program, "node");
    assert_eq!(saved.script.as_deref(), Some("/opt/cli.js"));
    assert!(saved.flags[0].occurrences.is_empty());
}

#[test]
fn evidence_is_parsed_with_each_rules_own_arities() {
    let key = [1u8; 32];
    let rule = |name: &str, arity| ResumeRule {
        name: name.into(),
        command: strings(&["tool", "<id>"]),
        flags: BTreeMap::from([("--x".to_owned(), arity)]),
        ..Default::default()
    };
    let rules = [rule("one", FlagArity::One), rule("none", FlagArity::None)];
    let launch = strings(&["tool", "--x", "val"]);
    let saved = launch_evidence("/bin/tool", &launch, &strings(&["tool", "a"]), &rules, &key);
    assert_eq!(saved.flags.len(), 2);
    assert_eq!(
        saved.flags[0].occurrences,
        [("--x".to_owned(), vec![digest_value(&key, "val")])]
    );
    assert_eq!(saved.flags[1].occurrences, [("--x".to_owned(), vec![])]);
    // A rule for another command contributes nothing.
    let other = [ResumeRule {
        command: strings(&["other"]),
        ..rule("o", FlagArity::One)
    }];
    assert!(
        launch_evidence("/bin/tool", &launch, &strings(&["tool", "a"]), &other, &key)
            .flags
            .is_empty()
    );
}

#[test]
fn preserved_flags_keep_their_launch_order() {
    let preserve = BTreeMap::from([("--deny".to_owned(), FlagArity::One)]);
    let occ = |f: &str, v: &str| (f.to_owned(), vec![v.to_owned()]);
    let launch = [occ("--deny", "a"), occ("--model", "m"), occ("--deny", "b")];
    // Same order: fine, with or without the optional flag.
    assert!(flags_match_launch(
        &[occ("--deny", "a"), occ("--deny", "b")],
        &launch,
        &preserve
    ));
    assert!(flags_match_launch(
        &[occ("--model", "m"), occ("--deny", "a"), occ("--deny", "b")],
        &launch,
        &preserve
    ));
    // Reversed (the last one may win): a different restriction.
    assert!(!flags_match_launch(
        &[occ("--deny", "b"), occ("--deny", "a")],
        &launch,
        &preserve
    ));
    assert!(!flags_match_launch(
        &[occ("--deny", "a")],
        &launch,
        &preserve
    ));
}

#[test]
fn short_options_carry_glued_values() {
    let rules = thurm_config::builtin_resume_rules();
    let codex = rules.iter().find(|r| r.name == "codex").unwrap();
    let all = codex.all_checked_flags();
    let launch = strings(&["codex", "-sread-only", "--ask-for-approval=never"]);
    assert_eq!(
        extract_launch_flags("/bin/codex", &launch, &all),
        [
            ("-s".to_owned(), vec!["read-only".to_owned()]),
            ("--ask-for-approval".to_owned(), vec!["never".to_owned()])
        ]
    );
    let check = |report: &[&str]| {
        let mut argv = strings(&["codex", "resume", "abc"]);
        argv.extend(strings(report));
        evaluate_trust_with_root(
            &TrustSubject {
                argv: &argv,
                cwd: Some("/tmp"),
                process_exe: "/opt/homebrew/bin/codex",
                launch: Launch::Live(&launch),
                wrapped: false,
                detected: false,
            },
            ResumeProgramsMode::Rules,
            &rules,
            false,
            false,
        )
    };
    assert_eq!(check(&[]), TrustVerdict::Untrusted("flags_differ"));
    assert!(matches!(
        check(&["-s", "read-only", "--ask-for-approval", "never"]),
        TrustVerdict::Trusted { .. }
    ));
}

#[test]
fn interpreter_options_and_modes() {
    let idx = |exe: &str, v: &[&str]| interpreter_script(exe, &strings(v));
    assert_eq!(
        idx("/usr/bin/node", &["node", "--require", "/m.js", "/cli.js"]),
        Some(3)
    );
    assert_eq!(
        idx("/usr/bin/node", &["node", "-r", "/m.js", "/cli.js"]),
        Some(3)
    );
    assert_eq!(
        idx("/usr/bin/node", &["node", "--require=/m.js", "/cli.js"]),
        Some(2)
    );
    assert_eq!(
        idx("/usr/bin/node", &["node", "--no-warnings", "/cli.js"]),
        Some(2)
    );
    assert_eq!(
        idx("/usr/bin/node", &["node", "-e", "code", "/cli.js"]),
        None
    );
    assert_eq!(idx("/usr/bin/node", &["node", "--eval=code"]), None);
    assert_eq!(
        idx("/usr/bin/python3", &["python3", "-W", "ignore", "/x.py"]),
        Some(3)
    );
    assert_eq!(
        idx("/usr/bin/python3", &["python3", "-Wignore", "/x.py"]),
        Some(2)
    );
    assert_eq!(idx("/usr/bin/python3", &["python3", "-m", "mod"]), None);
    assert_eq!(idx("/usr/bin/python3", &["python3", "-uc", "code"]), None);
    // macOS Framework / Homebrew Python execs `.../Python.app/Contents/MacOS/Python`.
    let macos_framework_py =
        "/Library/Frameworks/Python.framework/Versions/3.12/Resources/Python.app/Contents/MacOS/Python";
    assert!(is_interpreter(thurm_config::executable_name(
        macos_framework_py
    )));
    assert_eq!(
        idx(macos_framework_py, &["python3", "-W", "ignore", "/x.py"]),
        Some(3)
    );
    assert_eq!(idx(macos_framework_py, &["python3", "-m", "mod"]), None);
    let tmp_dir =
        std::env::temp_dir().join(format!("thurm-resume-macos-py-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let script_file = tmp_dir.join("myagent");
    std::fs::write(&script_file, "#!/usr/bin/env python3\n").unwrap();
    let script_str = script_file.display().to_string();
    assert!(process_matches_command(
        &script_str,
        macos_framework_py,
        Some("/Library/Frameworks/Python.framework/Versions/3.12/bin/python3"),
        Some(&script_str),
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    assert_eq!(
        idx("/usr/bin/ruby", &["ruby", "-I", "lib", "/x.rb"]),
        Some(3)
    );
    assert_eq!(idx("/usr/bin/perl", &["perl", "-le", "print"]), None);
    assert_eq!(idx("/bin/deno", &["deno", "run", "-A", "/x.ts"]), Some(3));
    assert_eq!(idx("/bin/deno", &["deno", "task", "x"]), None);
    assert_eq!(idx("/bin/bun", &["bun", "run", "/x.ts"]), Some(2));
    assert_eq!(idx("/bin/bun", &["bun", "x", "pkg"]), None);
    assert_eq!(idx("/bin/npx", &["npx", "pkg"]), None);
    // The launch's own flags start after the script found the same way.
    let launch = strings(&["node", "-r", "/m.js", "/cli.js", "--model", "x"]);
    let allowed = BTreeMap::from([("--model".to_owned(), FlagArity::One)]);
    assert_eq!(
        extract_launch_flags("/usr/bin/node", &launch, &allowed),
        [("--model".to_owned(), vec!["x".to_owned()])]
    );
}

#[test]
fn writable_directories_are_not_trusted_paths() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("thurm-resume-perm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let shared = root.join("allowed/shared");
    std::fs::create_dir_all(&shared).unwrap();
    for d in [&root, &root.join("allowed"), &shared] {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let allowed = root.join("allowed").display().to_string();
    let target = shared.join("s.vim").display().to_string();
    assert!(path_within_dir(&target, &allowed, false, true));
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(!path_within_dir(&target, &allowed, false, true));
    // Lexical checks alone (live records) do not look at the filesystem.
    assert!(path_within_dir(&target, &allowed, false, false));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_symlink_in_a_writable_directory_is_not_a_trusted_path() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("thurm-resume-hop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let allowed = root.join("allowed");
    let (mine, shared) = (allowed.join("mine"), allowed.join("shared"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    for d in [&root, &allowed, &mine, &shared] {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(mine.join("s.vim"), "").unwrap();
    // `shared/link` points back into the allowed tree.
    std::os::unix::fs::symlink(&mine, shared.join("link")).unwrap();
    let allowed_str = allowed.display().to_string();
    let target = shared.join("link/s.vim").display().to_string();
    assert!(path_within_dir(&target, &allowed_str, false, true));
    // Anyone may now swap the link, though the canonical path never passes through it.
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(!path_within_dir(&target, &allowed_str, false, true));
    // The canonical path alone is still fine.
    let direct = mine.join("s.vim").display().to_string();
    assert!(path_within_dir(&direct, &allowed_str, false, true));
    // A relative link resolves the same way.
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("../mine", shared.join("rel")).unwrap();
    let rel = shared.join("rel/s.vim").display().to_string();
    assert!(path_within_dir(&rel, &allowed_str, false, true));
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(!path_within_dir(&rel, &allowed_str, false, true));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn evidence_key_is_made_once_and_must_be_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("thurm-resume-key-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let key = load_or_create_key(&dir).unwrap();
    assert_eq!(load_or_create_key(&dir).unwrap(), key);
    let file = dir.join("resume-evidence.key");
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_or_create_key(&dir).is_err());
    assert_ne!(digest_value(&key, "a"), digest_value(&key, "b"));
    assert_ne!(digest_value(&key, "a"), digest_value(&[0u8; 32], "a"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn racing_daemons_publish_one_whole_key() {
    let dir = std::env::temp_dir().join(format!("thurm-resume-key-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let keys: Vec<[u8; 32]> = (0..8)
        .map(|_| {
            let dir = dir.clone();
            std::thread::spawn(move || load_or_create_key(&dir).unwrap())
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect();
    assert!(keys.iter().all(|k| *k == keys[0]));
    // Only the key is left: no temporary file under any name.
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, [KEY_FILE]);
    // A short file under the name (never published by this code) is refused, not used.
    std::fs::write(dir.join(KEY_FILE), b"short").unwrap();
    assert!(load_or_create_key(&dir).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dangling_symlinks_are_not_missing_paths() {
    let root = std::env::temp_dir().join(format!("thurm-resume-dangle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let allowed = root.join("allowed");
    std::fs::create_dir_all(&allowed).unwrap();
    let allowed_s = allowed.display().to_string();
    // A missing file under an existing allowed directory is fine.
    let missing = allowed.join("new.vim").display().to_string();
    assert!(path_within_dir(&missing, &allowed_s, false, true));
    // A dangling link, or a missing path beneath one, is not.
    let link = allowed.join("link");
    std::os::unix::fs::symlink(root.join("outside/nowhere"), &link).unwrap();
    assert!(!path_within_dir(
        &link.display().to_string(),
        &allowed_s,
        false,
        true
    ));
    let below = link.join("x.vim").display().to_string();
    assert!(!path_within_dir(&below, &allowed_s, false, true));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn implicit_pane_root_must_still_be_a_shell() {
    use AncestorKind::*;
    let lineage = |root: AncestorKind, explicit: bool| {
        classify_lineage(30, 10, &[20, 10], true, explicit, false, |pid| {
            if pid == 10 { root } else { Shell }
        })
    };
    assert_eq!(lineage(Shell, false), (false, false));
    assert_eq!(lineage(Login, false), (false, false));
    // The pane's shell `exec`ed a wrapper: its children are wrapped.
    assert_eq!(lineage(Other, false), (false, true));
    assert_eq!(lineage(Login, true), (false, true));
}

#[test]
fn without_a_verified_leader_nothing_is_a_first_process() {
    use AncestorKind::*;
    // The leader was reaped (pid 0 stands in): a process whose numeric pid matches the old
    // leader's, or whose ancestry the walk could not tie to the pane, is detached.
    assert_eq!(
        classify_lineage(42, 0, &[], false, false, false, |_| Shell),
        (false, true)
    );
}

#[test]
fn reports_need_the_claimed_pid_in_front() {
    let pgrp_of = |p: u32| Some(if p < 100 { 7 } else { 8 });
    assert!(in_foreground_with(5, Some(7), pgrp_of));
    assert!(!in_foreground_with(150, Some(7), pgrp_of));
    assert!(!in_foreground_with(5, None, pgrp_of));
    assert!(!in_foreground_with(5, Some(7), |_| None));
}

#[test]
fn job_resume_shells_are_recognized_shells() {
    for sh in [
        "zsh",
        "/bin/bash",
        "fish",
        "mksh",
        "oksh",
        "pdksh",
        "yash",
        "-sh",
        "ash",
    ] {
        assert!(shell_supports_job_resume(sh), "{sh}");
        let name = sh.rsplit('/').next().unwrap();
        assert!(procinfo::is_shell_program(name), "{sh}");
    }
    for sh in ["nu", "elvish", "xonsh", "tcsh", "-csh", "login", "python3"] {
        assert!(!shell_supports_job_resume(sh), "{sh}");
    }
}

#[test]
fn clear_for_a_process_outside_the_pane_keeps_no_state() {
    if is_root() {
        return;
    }
    let now = persist::now_secs();
    // This process claims the report: it is in front (its own group is the pane's
    // foreground group), so only pane membership can turn it away.
    let me = std::process::id();
    let body = sign(&format!("pid={me}:time={now}:clear=1"), SPEC_TOKEN);
    let total = 2 + b"7577;".len() + body.len() + 2;
    let foreground_pgrp = Some(unsafe { libc::getpgrp() } as u32);
    // Outside the pane: no leader it descends from, and no pane terminal to fall back on.
    let outside = PaneContext {
        leader: None,
        tty_rdev: None,
        foreground_pgrp,
        ..Default::default()
    };
    let mut state = ProgramResumeState::with_token(Some(SPEC_TOKEN.into()));
    assert!(!state.handle_report(&body, total, &outside, &[]));
    assert!(state.last_times.is_empty());
    // The same report from inside the pane (this process leads it) keeps its time: the
    // membership check, not anything before it, turned the outsider away.
    let inside = PaneContext {
        leader: Some(me),
        foreground_pgrp,
        ..Default::default()
    };
    let mut state = ProgramResumeState::with_token(Some(SPEC_TOKEN.into()));
    state.handle_report(&body, total, &inside, &[]);
    assert!(state.last_times.contains_key(&me));
}

#[test]
fn linux_upg_and_others_may_write_checks() {
    let passwd_ok = b"root:x:0:0:root:/root:/bin/bash\nalice:x:1000:1000:Alice:/home/alice:/bin/bash\nbob:x:1001:1001:Bob:/home/bob:/bin/bash\n";

    // Single-member UPG (empty gr_mem or self-only gr_mem) is allowed with 0o020 on Linux.
    assert!(is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"alice",
        &[],
        passwd_ok
    ));
    assert!(is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"alice",
        &[b"alice"],
        passwd_ok
    ));
    assert!(!others_may_write_mode_for(0o775, 1000, false, true, |g| {
        is_user_private_group_data(g, 1000, 1000, b"alice", b"alice", &[], passwd_ok)
    }));

    // World-writable (0o002) is always rejected even on root or valid UPG.
    assert!(others_may_write_mode_for(0o777, 1000, false, true, |_| {
        true
    }));
    assert!(others_may_write_mode_for(0o772, 0, false, true, |_| true));
    assert!(others_may_write_mode_for(0o777, 80, true, false, |_| true));

    // Root group (gid 0) is allowed with 0o020; macOS admin (gid 80) allowed on macOS only.
    assert!(!others_may_write_mode_for(0o775, 0, false, true, |_| false));
    assert!(!others_may_write_mode_for(0o775, 80, true, false, |_| {
        false
    }));
    assert!(others_may_write_mode_for(0o775, 1000, true, false, |_| {
        true
    }));

    // Shared group membership in gr_mem is rejected.
    assert!(!is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"alice",
        &[b"alice", b"bob"],
        passwd_ok
    ));
    assert!(!is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"alice",
        &[b"bob"],
        passwd_ok
    ));
    assert!(others_may_write_mode_for(0o775, 1000, false, true, |g| {
        is_user_private_group_data(g, 1000, 1000, b"alice", b"alice", &[b"bob"], passwd_ok)
    }));

    // Another user in /etc/passwd sharing primary gid is rejected.
    let passwd_shared_gid =
        b"alice:x:1000:1000::/home/alice:/bin/bash\nbob:x:1001:1000::/home/bob:/bin/bash\n";
    assert!(!is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"alice",
        &[],
        passwd_shared_gid
    ));

    // Malformed, empty, or non-local (LDAP/SSSD missing my_uid) /etc/passwd fails closed.
    assert!(!is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"alice",
        &[],
        b"broken_line_without_colons\n"
    ));
    assert!(!is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"alice",
        &[],
        b""
    ));
    assert!(!is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"alice",
        &[],
        b"# comment only\n"
    ));
    let passwd_missing_self =
        b"root:x:0:0:root:/root:/bin/bash\nbob:x:1001:1001:Bob:/home/bob:/bin/bash\n";
    assert!(!is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"alice",
        &[],
        passwd_missing_self
    ));
    let passwd_wrong_name = b"other:x:1000:1000:Other:/home/other:/bin/bash\n";
    assert!(!is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"alice",
        &[],
        passwd_wrong_name
    ));

    // Mismatched group name, mismatched egid, or gid 0 fails UPG check.
    assert!(!is_user_private_group_data(
        1000,
        1000,
        1000,
        b"alice",
        b"staff",
        &[],
        passwd_ok
    ));
    assert!(!is_user_private_group_data(
        1000,
        1001,
        1000,
        b"alice",
        b"alice",
        &[],
        passwd_ok
    ));
    assert!(!is_user_private_group_data(
        0,
        0,
        0,
        b"root",
        b"root",
        &[],
        passwd_ok
    ));
}

#[test]
fn process_matches_command_rejects_arbitrary_segments_and_accepts_known_layouts() {
    // Exact basename matches.
    assert!(process_matches_command(
        "claude",
        "/usr/local/bin/claude",
        Some("claude"),
        None
    ));

    // Known versioned native install layout works.
    assert!(process_matches_command(
        "claude",
        "/Users/me/.local/share/claude/versions/2.1.332",
        Some("claude"),
        None
    ));
    assert!(process_matches_command(
        "claude",
        "/Users/me/Library/Application Support/claude/versions/2.1.332",
        Some("claude"),
        None
    ));
    assert!(process_matches_command(
        "claude",
        "/opt/homebrew/share/claude/versions/2.1.332",
        Some("claude"),
        None
    ));

    // Arbitrary path segments, temp paths, and non-version layouts must be rejected.
    for bad_exe in [
        "/tmp/claude/anything",
        "/tmp/.local/share/claude/versions/2.1.332",
        "/private/tmp/.local/share/claude/versions/2.1.332",
        "/var/tmp/.local/share/claude/versions/2.1.332",
        "/dev/shm/.local/share/claude/versions/2.1.332",
        "/Users/me/projects/claude/evil",
        "/Users/me/.local/share/claude/evil",
        "/Users/me/.local/share/claude/versions/notaversion",
        "/Users/me/projects/claude/versions/2.1.332",
        "/Users/me/Downloads/repo/.local/share/claude/versions/2.1.332",
        "/Users/me/Downloads/repo/Library/Application Support/claude/versions/2.1.332",
        "/Users/me/.local/share/claude/versions/../evil/2.1.332",
    ] {
        assert!(
            !process_matches_command("claude", bad_exe, Some("claude"), None),
            "unexpectedly matched {bad_exe}"
        );
    }

    // `/tmp` argv[0] symlink must NOT match even when pointing to a real file.
    let non_tmp_root = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("thurm-proc-match-bin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&non_tmp_root);
    std::fs::create_dir_all(&non_tmp_root).unwrap();
    let real_bin = non_tmp_root.join("real-binary");
    std::fs::write(&real_bin, b"#!/bin/sh\n").unwrap();
    let tmp_dir = PathBuf::from(format!("/tmp/thurm-proc-match-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let tmp_link = tmp_dir.join("claude");
    std::os::unix::fs::symlink(&real_bin, &tmp_link).unwrap();
    assert_eq!(
        thurm_config::executable_name(&tmp_link.display().to_string()),
        "claude"
    );
    assert!(!process_matches_command(
        "claude",
        &real_bin.display().to_string(),
        Some(&tmp_link.display().to_string()),
        None
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // Non-temp argv[0] symlink pointing to non-temp binary DOES match (if temp_dir isn't /tmp).
    let local_link = non_tmp_root.join("claude");
    std::os::unix::fs::symlink(&real_bin, &local_link).unwrap();
    if !is_temp_path(&non_tmp_root) {
        assert!(process_matches_command(
            "claude",
            &real_bin.display().to_string(),
            Some(&local_link.display().to_string()),
            None
        ));
    } else {
        assert!(!process_matches_command(
            "claude",
            &real_bin.display().to_string(),
            Some(&local_link.display().to_string()),
            None
        ));
    }

    // Interpreter script matching stays intact.
    let pkg = non_tmp_root.join("node_modules/@anthropic-ai/claude-code");
    std::fs::create_dir_all(&pkg).unwrap();
    let cli = pkg.join("cli.js");
    std::fs::write(&cli, "// js\n").unwrap();
    assert!(process_matches_command(
        "claude",
        "/usr/local/bin/node",
        Some("node"),
        Some(&cli.display().to_string())
    ));
    let _ = std::fs::remove_dir_all(&non_tmp_root);
}

#[test]
fn process_matches_command_resolves_symlink_via_path() {
    const SENTINEL: &str = "THURM_PROCESS_MATCH_PATH_TEST";
    if std::env::var_os(SENTINEL).is_none() {
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("thurm-which-match-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let store = root.join("store");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        let real_exe = store.join("custom-runtime-v1");
        std::fs::write(&real_exe, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&real_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let link = bin.join("mytool");
        std::os::unix::fs::symlink(&real_exe, &link).unwrap();

        let exe = std::env::current_exe().expect("current_exe");
        let test_name = format!(
            "{}::process_matches_command_resolves_symlink_via_path",
            module_path!().split_once("::").map_or("", |(_, rest)| rest)
        );
        let output = crate::pty::output_locked(
            std::process::Command::new(exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(SENTINEL, real_exe.as_os_str())
                .env("PATH", bin.as_os_str()),
        )
        .expect("run subprocess test");
        let _ = std::fs::remove_dir_all(&root);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "subprocess test failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        return;
    }

    let real_exe = std::env::var(SENTINEL).unwrap();
    assert!(process_matches_command(
        "mytool",
        &real_exe,
        Some("mytool"),
        None
    ));
    assert!(!process_matches_command(
        "mytool",
        "/nonexistent/other/binary",
        Some("mytool"),
        None
    ));
}

#[test]
fn is_versioned_install_exe_accepts_home_and_xdg_layouts() {
    const SENTINEL: &str = "THURM_VERSIONED_EXE_HOME_TEST";
    if std::env::var_os(SENTINEL).is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let test_name = format!(
            "{}::is_versioned_install_exe_accepts_home_and_xdg_layouts",
            module_path!().split_once("::").map_or("", |(_, rest)| rest)
        );
        let output = crate::pty::output_locked(
            std::process::Command::new(exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(SENTINEL, "1")
                .env("HOME", "/var/home/custom")
                .env("XDG_DATA_HOME", "/srv/xdg-data"),
        )
        .expect("run subprocess test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "subprocess test failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        return;
    }

    assert!(is_versioned_install_exe(
        "claude",
        "/var/home/custom/.local/share/claude/versions/2.1.332"
    ));
    assert!(is_versioned_install_exe(
        "claude",
        "/var/home/custom/Library/Application Support/claude/versions/2.1.332"
    ));
    assert!(is_versioned_install_exe(
        "claude",
        "/srv/xdg-data/claude/versions/2.1.332"
    ));
    assert!(!is_versioned_install_exe(
        "claude",
        "/var/home/custom/Downloads/repo/.local/share/claude/versions/2.1.332"
    ));
    assert!(!is_versioned_install_exe(
        "claude",
        "/var/home/custom/Downloads/repo/Library/Application Support/claude/versions/2.1.332"
    ));
}

#[test]
fn v2_osc_report_strips_dangerous_flags_on_ingest_and_keeps_restrictions() {
    if is_root() {
        return;
    }
    let id = "4394937c-b07a-4bd5-b6d0-034e7091ff1f";
    let rules = thurm_config::builtin_resume_rules();
    let me = std::process::id();
    let now = crate::persist::now_secs();
    let encoded_argv = [
        "claude",
        "--resume",
        id,
        "--dangerously-skip-permissions",
        "--allow-dangerously-skip-permissions",
        "--model",
        "opus",
        "--permission-mode",
        "plan",
    ]
    .iter()
    .map(|a| base64::engine::general_purpose::STANDARD.encode(a))
    .collect::<Vec<_>>()
    .join(",");
    let body = sign(&format!("pid={me}:time={now}:argv={encoded_argv}"), SPEC_TOKEN);
    let total = 2 + b"7577;".len() + body.len() + 2;
    let ctx = PaneContext {
        leader: Some(me),
        foreground_pgrp: Some(unsafe { libc::getpgrp() } as u32),
        ..Default::default()
    };
    let mut state = ProgramResumeState::with_token(Some(SPEC_TOKEN.into()));
    assert!(state.handle_report(&body, total, &ctx, &rules));
    assert_eq!(state.records.len(), 1);
    assert_eq!(
        state.records[0].argv,
        strings(&[
            "claude",
            "--resume",
            id,
            "--model",
            "opus",
            "--permission-mode",
            "plan"
        ])
    );
    assert!(!state.records[0].detected);

    // Also verify stale/legacy disk records containing dangerous flags get sanitized on resolution.
    let claude = rules.iter().find(|r| r.name == "claude").unwrap();
    let legacy = strings(&[
        "claude",
        "--resume",
        id,
        "--dangerously-skip-permissions",
        "--permission-mode",
        "plan",
    ]);
    assert_eq!(
        sanitize_record_argv(&legacy, false, Some(claude), true),
        strings(&["claude", "--resume", id, "--permission-mode", "plan"])
    );
}

#[test]
fn v2_detected_foreground_trust_and_precedence() {
    let mut rules = thurm_config::builtin_resume_rules();
    let claude = rules.iter_mut().find(|r| r.name == "claude").unwrap();
    claude.detect = true;

    let launch = strings(&[
        "claude",
        "--dangerously-skip-permissions",
        "--permission-mode",
        "plan",
        "--model",
        "opus",
    ]);
    let synthesized = claude.synthesize_detected_argv(&launch[1..], false);
    assert_eq!(
        synthesized,
        strings(&[
            "claude",
            "--continue",
            "--permission-mode",
            "plan",
            "--model",
            "opus"
        ])
    );

    let key = [5u8; 32];
    let saved = launch_evidence(
        "/Users/me/.local/share/claude/versions/2.1.332",
        &launch,
        &synthesized,
        &rules,
        &key,
    );

    // Trusted when detect_foreground = true (both Live and Saved).
    let live_subj = TrustSubject {
        argv: &synthesized,
        cwd: Some("/tmp"),
        process_exe: "/Users/me/.local/share/claude/versions/2.1.332",
        launch: Launch::Live(&launch),
        wrapped: false,
        detected: true,
    };
    assert_eq!(
        evaluate_trust_with_options(&live_subj, ResumeProgramsMode::Rules, &rules, false, false, true),
        TrustVerdict::Trusted {
            rule: Some("claude".into()),
            rule_idx: Some(0),
            dirs_restricted: false,
            pin_exe: true,
        }
    );
    let saved_subj = TrustSubject {
        launch: Launch::Saved {
            evidence: Some(&saved),
            key: Some(&key),
        },
        ..live_subj
    };
    assert_eq!(
        evaluate_trust_with_options(&saved_subj, ResumeProgramsMode::Rules, &rules, false, false, true),
        TrustVerdict::Trusted {
            rule: Some("claude".into()),
            rule_idx: Some(0),
            dirs_restricted: false,
            pin_exe: true,
        }
    );

    // Disabled globally or on rule -> fail closed, even in `all` mode!
    assert_eq!(
        evaluate_trust_with_options(&live_subj, ResumeProgramsMode::All, &rules, false, false, false),
        TrustVerdict::Untrusted("detect_disabled")
    );
    rules
        .iter_mut()
        .find(|r| r.name == "claude")
        .unwrap()
        .detect = false;
    assert_eq!(
        evaluate_trust_with_options(&live_subj, ResumeProgramsMode::All, &rules, false, false, true),
        TrustVerdict::Untrusted("no_rule")
    );

    // Wrapped process -> Untrusted("wrapped").
    rules
        .iter_mut()
        .find(|r| r.name == "claude")
        .unwrap()
        .detect = true;
    let wrapped_subj = TrustSubject {
        wrapped: true,
        ..live_subj
    };
    assert_eq!(
        evaluate_trust_with_options(&wrapped_subj, ResumeProgramsMode::Rules, &rules, false, false, true),
        TrustVerdict::Untrusted("wrapped")
    );

    // OSC 7577 record beats detected record for the same PID.
    let mut state = ProgramResumeState::with_token(Some(SPEC_TOKEN.into()));
    let osc_rec = ResumeRecord {
        pid: 42,
        birth: 99,
        reported_at: SPEC_TIME,
        argv: strings(&["claude", "--resume", "abc"]),
        cwd: None,
        cwd_from_report: false,
        first_process: false,
        uid: 1000,
        process_name: "claude".into(),
        process_exe: "/usr/bin/claude".into(),
        process_argv: strings(&["claude"]),
        script_target: None,
        ancestors: Vec::new(),
        wrapped: false,
        exited_at_ms: None,
        order: 0,
        env: Vec::new(),
        detected: false,
    };
    assert!(state.upsert(osc_rec));
    let fg_rec = ResumeRecord {
        pid: 42,
        birth: 99,
        reported_at: SPEC_TIME + 1,
        argv: strings(&["claude", "--continue"]),
        cwd: None,
        cwd_from_report: false,
        first_process: false,
        uid: 1000,
        process_name: "claude".into(),
        process_exe: "/usr/bin/claude".into(),
        process_argv: strings(&["claude"]),
        script_target: None,
        ancestors: Vec::new(),
        wrapped: false,
        exited_at_ms: None,
        order: 0,
        env: Vec::new(),
        detected: true,
    };
    assert!(!state.upsert_detected(fg_rec, Some(42)));
    assert!(!state.records[0].detected);
}

#[test]
fn v2_env_validation_enforces_denylist_bounds_and_exec_envp() {
    assert!(validate_exec_env(&[("SAFE_VAR".into(), "ok".into())]).is_ok());
    for bad_name in [
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "OSC7577_TOKEN",
        "THURM_RESUME_TICKET",
        "BASH_ENV",
        "IFS",
        "BAD=NAME",
        "1BAD",
    ] {
        assert!(
            validate_exec_env(&[(bad_name.into(), "x".into())]).is_err(),
            "{bad_name}"
        );
    }
    assert!(validate_exec_env(&[("OK".into(), "a\0b".into())]).is_err());
    assert!(validate_exec_env(&[("OK".into(), "a\nb".into())]).is_err());
    assert!(validate_exec_env(&[("DUP".into(), "1".into()), ("DUP".into(), "2".into())]).is_err());
    let too_many: Vec<(String, String)> = (0..=thurm_config::MAX_ENV_VARS)
        .map(|i| (format!("V_{i}"), "1".into()))
        .collect();
    assert!(validate_exec_env(&too_many).is_err());

    assert!(
        restore::build_exec_envp(&[("THURM_TEST_RESUME_ENV".into(), "42".into())]).is_none()
    );
    let envp = restore::build_exec_envp(&[("MY_RESUME_TEST_ENV".into(), "42".into())]).unwrap();
    assert!(
        envp.iter()
            .any(|c| c.to_bytes() == b"MY_RESUME_TEST_ENV=42")
    );
}

#[test]
fn v2_proto_resume_record_info_backward_compat() {
    let legacy = r#"{
        "pid": 10,
        "process_name": "claude",
        "argv": ["claude", "--resume", "abc"],
        "cwd": "/tmp",
        "cwd_from_report": false,
        "first_process": false,
        "reported_at": 1000,
        "chosen": true,
        "trusted": true,
        "rule": "claude",
        "untrusted_reason": null
    }"#;
    let info_v1: thurm_proto::ResumeRecordInfo = serde_json::from_str(legacy).unwrap();
    assert_eq!(info_v1.pid, 10);
    assert_eq!(info_v1.rule.as_deref(), Some("claude"));

    let v2 = thurm_proto::ResumeRecordInfoV2 {
        pid: info_v1.pid,
        process_name: info_v1.process_name.clone(),
        argv: info_v1.argv.clone(),
        cwd: info_v1.cwd.clone(),
        cwd_from_report: info_v1.cwd_from_report,
        first_process: info_v1.first_process,
        reported_at: info_v1.reported_at,
        chosen: info_v1.chosen,
        trusted: info_v1.trusted,
        rule: info_v1.rule.clone(),
        untrusted_reason: info_v1.untrusted_reason.clone(),
        detected: true,
        env_keys: vec!["VIRTUAL_ENV".into()],
    };
    let v2_round: thurm_proto::ResumeRecordInfoV2 =
        serde_json::from_str(&serde_json::to_string(&v2).unwrap()).unwrap();
    assert_eq!(v2_round, v2);
}

#[test]
fn gemini_known_interpreter_marker_matches_google_gemini_cli() {
    assert!(super::trust::known_interpreter_marker(
        "gemini",
        "/opt/homebrew/lib/node_modules/@google/gemini-cli/dist/index.js"
    ));
}

#[test]
fn p0_bundled_short_preserve_flag_bypass_blocked_gemini_ds_and_ys() {
    let rules = thurm_config::builtin_resume_rules();
    let launch_ds = strings(&["gemini", "-ds"]);
    let report_drop_s = strings(&["gemini", "-r", "sess-1", "-d"]);
    let drop_s_subj = TrustSubject {
        argv: &report_drop_s,
        cwd: Some("/tmp"),
        process_exe: "/usr/local/bin/gemini",
        launch: Launch::Live(&launch_ds),
        wrapped: false,
        detected: false,
    };
    assert_eq!(
        evaluate_trust_with_root(&drop_s_subj, ResumeProgramsMode::Rules, &rules, false, false),
        TrustVerdict::Untrusted("flags_differ")
    );

    let report_keep_s = strings(&["gemini", "-r", "sess-1", "-ds"]);
    let keep_s_subj = TrustSubject {
        argv: &report_keep_s,
        ..drop_s_subj
    };
    assert!(matches!(
        evaluate_trust_with_root(&keep_s_subj, ResumeProgramsMode::Rules, &rules, false, false),
        TrustVerdict::Trusted {
            rule: Some(ref name),
            rule_idx: Some(2),
            ..
        } if name == "gemini"
    ));

    // `-ys`: `-y` is dropped on resume while `-s` (preserved sandbox) survives and matches launch.
    let launch_ys = strings(&["gemini", "-ys"]);
    let report_ys = strings(&["gemini", "-r", "sess-1", "-ys"]);
    let ys_subj = TrustSubject {
        argv: &report_ys,
        cwd: Some("/tmp"),
        process_exe: "/usr/local/bin/gemini",
        launch: Launch::Live(&launch_ys),
        wrapped: false,
        detected: false,
    };
    assert!(matches!(
        evaluate_trust_with_root(&ys_subj, ResumeProgramsMode::Rules, &rules, false, false),
        TrustVerdict::Trusted {
            rule: Some(ref name),
            rule_idx: Some(2),
            ..
        } if name == "gemini"
    ));
}

#[test]
fn p0_multi_rule_selection_uses_exact_trusting_rule_and_all_mode_grants_no_env() {
    let rules = vec![
        ResumeRule {
            name: "claude-a".into(),
            command: strings(&["claude", "<oneof:--resume|-r>", "<id>"]),
            dirs: strings(&["/work/a"]),
            flags: thurm_config::builtin_resume_rules()[0].flags.clone(),
            keep_flags: strings(&["--model"]),
            env_allowlist: strings(&["ENV_A"]),
            match_process: false,
            ..Default::default()
        },
        ResumeRule {
            name: "claude-b".into(),
            command: strings(&["claude", "<oneof:--resume|-r>", "<id>"]),
            dirs: strings(&["/work/b"]),
            flags: thurm_config::builtin_resume_rules()[0].flags.clone(),
            drop_flags: strings(&["--dangerously-skip-permissions"]),
            replace_flags: std::collections::BTreeMap::from([(
                "--model".to_owned(),
                strings(&["--model", "sonnet"]),
            )]),
            env_allowlist: strings(&["ENV_B"]),
            match_process: false,
            ..Default::default()
        },
    ];

    let rec = ResumeRecord {
        pid: 77,
        birth: 123,
        reported_at: SPEC_TIME,
        argv: strings(&[
            "claude",
            "--resume",
            "sess-9",
            "--dangerously-skip-permissions",
            "--model",
            "opus",
        ]),
        cwd: Some("/work/b".into()),
        cwd_from_report: false,
        first_process: false,
        uid: 1000,
        process_name: "claude".into(),
        process_exe: "/usr/local/bin/claude".into(),
        process_argv: strings(&["claude", "--dangerously-skip-permissions", "--model", "opus"]),
        script_target: None,
        ancestors: Vec::new(),
        wrapped: false,
        exited_at_ms: None,
        order: 1,
        env: vec![
            ("ENV_A".into(), "secret_a".into()),
            ("ENV_B".into(), "ok_b".into()),
        ],
        detected: false,
    };

    let mut state = ProgramResumeState::with_token(Some(SPEC_TOKEN.into()));
    assert!(state.upsert(rec.clone()));

    let inspected =
        state.inspect_v2_with_root(None, ResumeProgramsMode::Rules, &rules, false, false);
    assert_eq!(inspected.len(), 1);
    assert!(inspected[0].trusted);
    assert_eq!(inspected[0].rule.as_deref(), Some("claude-b"));
    assert_eq!(inspected[0].env_keys, strings(&["ENV_B"]));
    assert_eq!(
        inspected[0].argv,
        strings(&["claude", "--resume", "sess-9", "--model", "sonnet"])
    );

    let key = [7u8; 32];
    let saved = rec.to_saved_with_root(&rules, &key, false);
    assert_eq!(saved.env, vec![("ENV_B".into(), "ok_b".into())]);
    assert_eq!(
        saved.argv,
        strings(&["claude", "--resume", "sess-9", "--model", "opus"])
    );

    // Under `resume_programs = "all"` (`rule_idx = None`), no rule's env is ever granted.
    let inspected_all =
        state.inspect_v2_with_root(None, ResumeProgramsMode::All, &rules, false, false);
    assert!(inspected_all[0].trusted);
    assert_eq!(inspected_all[0].rule, None);
    assert!(inspected_all[0].env_keys.is_empty());
}

#[test]
fn p1_clear_is_never_resurrected_by_foreground_detection() {
    if is_root() {
        return;
    }
    let me = std::process::id();
    let now = crate::persist::now_secs();
    let clear_body = sign(&format!("pid={me}:time={now}:clear=1"), SPEC_TOKEN);
    let total = 2 + b"7577;".len() + clear_body.len() + 2;
    let ctx = PaneContext {
        leader: Some(me),
        foreground_pgrp: Some(unsafe { libc::getpgrp() } as u32),
        ..Default::default()
    };
    let mut state = ProgramResumeState::with_token(Some(SPEC_TOKEN.into()));
    state.handle_report(&clear_body, total, &ctx, &[]);
    let birth = procinfo::live_process_birth(me).unwrap();
    assert_eq!(state.cleared_owner_birth(me), Some(birth));

    let fg_rec = ResumeRecord {
        pid: me,
        birth,
        reported_at: now + 1,
        argv: strings(&["claude", "--continue"]),
        cwd: None,
        cwd_from_report: false,
        first_process: false,
        uid: 1000,
        process_name: "claude".into(),
        process_exe: "/usr/bin/claude".into(),
        process_argv: strings(&["claude"]),
        script_target: None,
        ancestors: Vec::new(),
        wrapped: false,
        exited_at_ms: None,
        order: 0,
        env: Vec::new(),
        detected: true,
    };
    assert!(!state.upsert_detected(fg_rec.clone(), ctx.foreground_pgrp));
    assert!(state.records.is_empty());

    // Different birth (recycled PID) is still allowed to be detected.
    let reused = ResumeRecord {
        birth: birth + 1,
        ..fg_rec
    };
    assert!(state.upsert_detected(reused, ctx.foreground_pgrp));
    assert_eq!(state.records.len(), 1);
}
