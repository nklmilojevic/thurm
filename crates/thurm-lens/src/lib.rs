//! Declarative Command Lenses over OSC 133 command blocks.
//!
//! Pure, OS-free crate that compiles on desktop, `aarch64-apple-ios`, and
//! `wasm32-unknown-unknown`. Transforms normalized simple command output into
//! validated [`thurm_proto::ext::WidgetNode`] trees while respecting SGR 8 concealed
//! text blanking, interactive-mode aborts, and protocol size bounds.

pub mod bounds;
pub mod builtin;
pub mod command;
pub mod lines;

pub use bounds::{clean_short, clean_text, clean_title, count_nodes, finalize_nodes, truncate_utf8};
pub use builtin::{BUILTIN_LENSES, BuiltinLens, match_builtin, run_builtin};
pub use command::{NormalizedCommand, match_glob, normalize_command, split_simple_command};
pub use lines::{
    CaptureAbort, LENS_MAX_CAPTURE_BYTES, LENS_MAX_NORMALIZED_LINES, LensLine, LensLink,
    normalize_grid_rows, normalize_lines, normalize_lines_with_cols, normalize_plain_lines,
    validate_osc8_url,
};

use thurm_proto::ext::WidgetNode;

/// Result of attempting to apply a built-in lens to a finished command block.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedLens {
    pub lens_id: &'static str,
    pub title: &'static str,
    pub nodes: Vec<WidgetNode>,
}

/// Normalizes `command`, finds the first enabled matching built-in lens, normalizes `raw_output`,
/// and parses it into a bounded [`WidgetNode`] tree.
///
/// Returns `Ok(None)` when the command is non-simple, disabled, unmatched, or unparseable.
/// Returns `Err(CaptureAbort)` when the output contains alt-screen/interactive escapes or exceeds
/// [`LENS_MAX_CAPTURE_BYTES`].
pub fn apply_builtin_lens(
    command: &str,
    raw_output: &[u8],
    exit_code: Option<i32>,
    disabled: &[String],
) -> Result<Option<ParsedLens>, CaptureAbort> {
    let Some(cmd) = normalize_command(command) else {
        return Ok(None);
    };
    let Some(lens) = match_builtin(&cmd, disabled) else {
        return Ok(None);
    };
    let lines = normalize_lines(raw_output)?;
    let Some(nodes) = run_builtin(lens, &cmd, &lines, exit_code) else {
        return Ok(None);
    };
    Ok(Some(ParsedLens {
        lens_id: lens.id,
        title: lens.title,
        nodes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use thurm_proto::ext::{
        BLOCK_MAX_NODES, BadgeTone, BlockRenderParams, TextStyle, validate_block_render_params,
    };

    fn assert_valid_nodes(id: &str, nodes: &[WidgetNode]) {
        let params = BlockRenderParams {
            id: id.into(),
            title: None,
            icon: None,
            nodes: nodes.to_vec(),
            dock: Vec::new(),
        };
        validate_block_render_params(&params)
            .unwrap_or_else(|e| panic!("lens {id} emitted invalid WidgetNode tree: {e}"));
    }

    #[test]
    fn command_normalizer_strips_env_wrappers_paths_and_safe_redirs() {
        let c = normalize_command("FOO=1 BAR=\"a b\" sudo -u root /usr/bin/git status -s 2>&1")
            .expect("should normalize");
        assert_eq!(c.program, "git");
        assert_eq!(c.args, vec!["status", "-s"]);
        assert_eq!(c.line, "git status -s");

        let c2 = normalize_command("env -i TERM=xterm-256color time -p nice -n 5 cargo test --lib 2>/dev/null")
            .expect("should normalize");
        assert_eq!(c2.program, "cargo");
        assert_eq!(c2.line, "cargo test --lib");

        let c3 = normalize_command("nohup caffeinate -di bunx vitest run < /dev/null")
            .expect("should normalize");
        assert_eq!(c3.program, "vitest");
        assert_eq!(c3.line, "vitest run");

        let c4 = normalize_command("command -- /opt/homebrew/bin/rg \"hello world\" src/")
            .expect("should normalize");
        assert_eq!(c4.program, "rg");
        assert_eq!(c4.args, vec!["hello world", "src/"]);
        let c5 = normalize_command("rg '' src/").expect("empty quoted arg must normalize");
        assert_eq!(c5.program, "rg");
        assert_eq!(c5.args, vec!["", "src/"]);
    }

    #[test]
    fn command_normalizer_rejects_non_simple_commands() {
        for raw in [
            "",
            "   ",
            "git status | cat",
            "git status && echo ok",
            "git status || true",
            "git status; ls",
            "git diff > out.patch",
            "git diff >> out.patch",
            "git diff 1> out.patch",
            "git status '' > out.txt",
            "git status\nrm -rf /tmp/x",
            "git status\rrm -rf /tmp/x",
            "git status\u{2028}rm -rf /tmp/x",
            "git status\u{2029}rm -rf /tmp/x",
            "echo $(git status)",
            "echo \"$(git status)\"",
            "echo `git status`",
            "(git status)",
            "cat <<EOF",
            "cat <<<hi",
            "sudo -l",
            "env",
            "env -S 'git status'",
            "env --split-string='git status'",
            "git 'unclosed",
        ] {
            assert!(
                normalize_command(raw).is_none(),
                "expected None for {raw:?}"
            );
        }
    }

    #[test]
    fn glob_matcher_edge_cases() {
        assert!(match_glob("git status", "git status"));
        assert!(match_glob("git status *", "git status --short"));
        assert!(!match_glob("git status *", "git status"));
        assert!(match_glob("cargo test*", "cargo test"));
        assert!(match_glob("cargo test*", "cargo test --workspace"));
        assert!(match_glob("ls ?", "ls a"));
        assert!(!match_glob("ls ?", "ls ab"));
        assert!(match_glob("a*b*c", "axxxbyyyc"));
        assert!(!match_glob("a*b*c", "axxxbyyyd"));
    }

    #[test]
    fn line_normalizer_blanks_sgr8_and_handles_subparams() {
        // SGR 8 conceals `SECRET`; `:8` in truecolor SGR and `8` in `38;5;8` / `38;2;8;8;8` must NOT enable conceal.
        let raw = b"token=\x1b[8mSECRET\x1b[28m end\n\x1b[38:2:8:8:8mvisible\x1b[0m\n\x1b[38;5;8mvisible\x1b[0m\n\x1b[38;2;8;8;8mvisible\x1b[0m\niso=\x1b[38;2;0;8;8;8;8mhidden\x1b[0m\nsec=\x1b[8msecret\x1b[0m\n";
        let lines = normalize_lines(raw).unwrap();
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0].text, "token=       end");
        assert!(!lines[0].text.contains("SECRET"));
        assert_eq!(lines[1].text, "visible");
        assert_eq!(lines[2].text, "visible");
        assert_eq!(lines[3].text, "visible");
        assert_eq!(lines[4].text, "iso=");
        assert_eq!(lines[5].text, "sec=");

        // Semicolon truecolor consumes 3 params (r;g;b), or 4 when the colorspace slot is explicitly empty.
        let tc = concat!(
            "\x1b[38;2;0;0;0;8;48;2;0;0;0mSECRET\x1b[0m\n",
            "\x1b[38;2;255;0;0;8;1mSECRET\x1b[0m\n",
            "\x1b[38;2;8;8;8mvisible\x1b[0m\n",
            "\x1b[38;2;;8;8;8mvisible\x1b[0m\n",
        );
        let tc_lines = normalize_lines(tc.as_bytes()).unwrap();
        assert_eq!(tc_lines.len(), 4);
        assert_eq!(tc_lines[0].text, "");
        assert!(!tc_lines[0].text.contains("SECRET"));
        assert_eq!(tc_lines[1].text, "");
        assert!(!tc_lines[1].text.contains("SECRET"));
        assert_eq!(tc_lines[2].text, "visible");
        assert_eq!(tc_lines[3].text, "visible");
    }

    #[test]
    fn line_normalizer_resolves_cr_overwrites_and_osc8_links() {
        let raw = b"10%\r50%\r100% done\n\x1b]8;;https://example.com/docs\x07docs\x1b]8;;\x07 \x1b]8;;javascript:alert(1)\x07bad\x1b]8;;\x07\n";
        let lines = normalize_lines(raw).unwrap();
        assert_eq!(lines[0].text, "100% done");
        assert_eq!(lines[1].text, "docs bad");
        assert_eq!(lines[1].links.len(), 1);
        assert_eq!(lines[1].links[0].url, "https://example.com/docs");
        assert_eq!(lines[1].links[0].start_col, 0);
        assert_eq!(lines[1].links[0].end_col, 4);

        // file:// and userinfo URLs are rejected.
        let file_link = b"\x1b]8;;file:///tmp/a.rs\x07a.rs\x1b]8;;\x07";
        let flines = normalize_lines(file_link).unwrap();
        assert!(flines[0].links.is_empty());
        assert!(validate_osc8_url("https://user:pass@example.com/path").is_none());
    }

    #[test]
    fn line_normalizer_aborts_on_alt_screen_interactive_and_cap() {
        assert_eq!(
            normalize_lines(b"hi\x1b[?1049h"),
            Err(CaptureAbort::AltScreen)
        );
        assert_eq!(
            normalize_lines(b"\x1b[?47h"),
            Err(CaptureAbort::AltScreen)
        );
        assert_eq!(
            normalize_lines(b"\x1b[?1047h"),
            Err(CaptureAbort::AltScreen)
        );
        assert_eq!(
            normalize_lines(b"\x1b[?1000h"),
            Err(CaptureAbort::InteractiveMode)
        );
        assert_eq!(
            normalize_lines(b"\x1b[?1006h"),
            Err(CaptureAbort::InteractiveMode)
        );
        assert_eq!(
            normalize_lines(b"\x1b[6n"),
            Err(CaptureAbort::InteractiveMode)
        );
        assert_eq!(
            normalize_lines(b"\x1b="),
            Err(CaptureAbort::InteractiveMode)
        );
        let huge = vec![b'a'; LENS_MAX_CAPTURE_BYTES + 1];
        assert_eq!(
            normalize_lines(&huge),
            Err(CaptureAbort::Oversized {
                bytes: LENS_MAX_CAPTURE_BYTES + 1
            })
        );
    }

    #[test]
    fn line_normalizer_preserves_explicit_newline_at_margin_and_joins_explicit_wrap() {
        let raw = b"12345678901234567890\ncontinuation\n";
        let lines = normalize_lines_with_cols(raw, Some(20)).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "12345678901234567890");
        assert_eq!(lines[1].text, "continuation");

        let wrapped = normalize_grid_rows(&[
            (b"12345678901234567890".as_slice(), true),
            (b"continuation".as_slice(), false),
        ])
        .unwrap();
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].text, "12345678901234567890continuation");
    }

    #[test]
    fn batch1_bounds_command_and_lines_regressions() {
        // #65: contiguous leading prefix in finalize_nodes
        let small = |t: &str| WidgetNode::Text {
            text: t.into(),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        };
        let big = WidgetNode::Row {
            children: (0..4).map(|i| small(&format!("c{i}"))).collect(),
        };
        let out = finalize_nodes(vec![small("lead"), big, small("tail")], 4, None);
        assert_eq!(out.len(), 2); // "lead" + truncation note; "tail" must not survive
        assert!(matches!(&out[0], WidgetNode::Text { text, .. } if text == "lead"));
        assert!(matches!(&out[1], WidgetNode::Text { text, .. } if text.contains("truncated")));

        // #34: double-quoted backslash preservation & line continuation
        assert_eq!(
            normalize_command(r#"rg "\d+""#).unwrap().args,
            vec![r"\d+"]
        );
        assert_eq!(
            normalize_command("rg \"foo\\\nbar\"").unwrap().args,
            vec!["foobar"]
        );
        // #35: sudo -k standalone vs sudo -k <cmd>
        assert_eq!(normalize_command("sudo -k"), None);
        assert_eq!(normalize_command("sudo -k git status").unwrap().line, "git status");
        assert_eq!(normalize_command("sudo -K git status"), None);
        // #36: sudo -e / --edit rejected
        assert_eq!(normalize_command("sudo -e git status"), None);
        assert_eq!(normalize_command("sudo --edit git status"), None);
        // #37: env -v <cmd> allowed
        assert_eq!(normalize_command("env -v git status").unwrap().line, "git status");
        // #38: escaped trailing space preserved
        assert_eq!(normalize_command(r"rg pattern\ ").unwrap().args, vec!["pattern "]);
        // #39: glob star wildcard when text has star
        assert!(match_glob("rg *?", "rg *ab"));

        // #40: CR overwrite removes/clips OSC 8 links
        let overwritten = normalize_lines(
            b"\x1b]8;;https://example.com\x07hello world\x1b]8;;\x07\rHELLO",
        )
        .unwrap();
        assert_eq!(overwritten[0].text, "HELLO world");
        assert_eq!(overwritten[0].links.len(), 1);
        assert_eq!(overwritten[0].links[0].start_col, 5);
        assert_eq!(overwritten[0].links[0].end_col, 11);

        let full_overwrite = normalize_lines(
            b"\x1b]8;;https://example.com\x07hi\x1b]8;;\x07\rNO",
        )
        .unwrap();
        assert!(full_overwrite[0].links.is_empty());

        // #41: zero-padded SGR codes (08, 00, 028)
        let padded = normalize_lines(b"a\x1b[08mSECRET\x1b[028mb\x1b[08mHIDE\x1b[00mc").unwrap();
        assert!(!padded[0].text.contains("SECRET"));
        assert!(!padded[0].text.contains("HIDE"));
        assert!(padded[0].text.contains('a') && padded[0].text.contains('b') && padded[0].text.contains('c'));

        // #42: raw C1 bytes vs UTF-8 continuation bytes
        assert_eq!(normalize_lines(b"\x9b?1049h"), Err(CaptureAbort::AltScreen));
        assert_eq!(normalize_lines(b"\xc2\x9b?1049h"), Err(CaptureAbort::AltScreen));
        let utf8_u = normalize_lines("Û?1049h".as_bytes()).unwrap();
        assert_eq!(utf8_u[0].text, "Û?1049h");
        let c1_osc = normalize_lines(b"\x9d8;;https://example.com\x9clink\x9d8;;\x9c").unwrap();
        assert_eq!(c1_osc[0].text, "link");
        assert_eq!(c1_osc[0].links[0].url, "https://example.com");

        // #43: BEL must NOT terminate DCS/APC/PM/SOS
        let dcs = normalize_lines(b"pre\x1bPignored\x07still-ignored\x1b\\post").unwrap();
        assert_eq!(dcs[0].text, "prepost");
        let apc_c1 = normalize_lines(b"a\x9fhidden\x07more-hidden\x9cb").unwrap();
        assert_eq!(apc_c1[0].text, "ab");

        // #44: multiline OSC 8 carries across LF and CRLF
        let multi = normalize_lines(b"\x1b]8;;https://example.com\x07one\ntwo\r\nthree\x1b]8;;\x07").unwrap();
        assert_eq!(multi.len(), 3);
        assert_eq!((multi[0].links[0].start_col, multi[0].links[0].end_col), (0, 3));
        assert_eq!((multi[1].links[0].start_col, multi[1].links[0].end_col), (0, 3));
        assert_eq!((multi[2].links[0].start_col, multi[2].links[0].end_col), (0, 5));

        // #45: dense newlines don't allocate/fail and interior blank lines are preserved
        let newlines = vec![b'\n'; 200_000];
        assert!(normalize_lines(&newlines).unwrap().is_empty());
        let with_blank = normalize_lines(b"a\n\nb\n\n").unwrap();
        assert_eq!(with_blank.len(), 3);
        assert_eq!(with_blank[1].text, "");

        // #46: raw tab boundaries preserved when tab expands to one space
        let tabbed = normalize_lines(b"#42\tOne two\tabcde\tCLOSED").unwrap();
        assert_eq!(tabbed[0].tab_fields, vec!["#42", "One two", "abcde", "CLOSED"]);
    }

    #[test]
    fn finalize_nodes_caps_to_block_max_nodes_with_summary() {
        let many: Vec<WidgetNode> = (0..(BLOCK_MAX_NODES + 20))
            .map(|i| WidgetNode::Text {
                text: format!("line {i}"),
                tone: BadgeTone::Neutral,
                style: TextStyle::Caption,
                multiline: false,
            })
            .collect();
        let out = finalize_nodes(many, BLOCK_MAX_NODES, None);
        assert!(count_nodes(&out) <= BLOCK_MAX_NODES);
        assert_valid_nodes("cap.test", &out);
        match out.last() {
            Some(WidgetNode::Text { text, .. }) => assert!(text.contains("truncated")),
            other => panic!("expected truncation summary text, got {other:?}"),
        }
    }

    #[test]
    fn all_ten_builtin_lenses_parse_and_validate() {
        let cases: &[(&str, &str, &[u8], Option<i32>)] = &[
            (
                "git.status",
                "git status --short",
                b"## main...origin/main\nM  src/a.rs\n M src/b.rs\n?? new.txt\n",
                Some(0),
            ),
            (
                "git.diff",
                "git diff",
                b"diff --git a/src/a.rs b/src/a.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n",
                Some(0),
            ),
            (
                "git.log",
                "git log --oneline -n 2",
                b"abcdef1 feat: one\n1234567 fix: two\n",
                Some(0),
            ),
            (
                "cargo.test",
                "cargo test",
                b"running 3 tests\ntest ok_one ... ok\ntest bad_one ... FAILED\n\nfailures:\n\nfailures:\n    bad_one\n\ntest result: FAILED. 2 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out\n",
                Some(101),
            ),
            (
                "cargo.check",
                "cargo clippy --all-targets",
                b"Checking thurm-lens v0.40.0\nwarning: unused variable `x`\n --> src/lib.rs:10:9\nerror[E0425]: cannot find value `y`\n --> src/lib.rs:12:5\n",
                Some(101),
            ),
            (
                "gh.pr",
                "gh pr list",
                b"#42\tAdd lenses\tfeat/lenses\tOPEN\n#41\tPlugin blocks\tfeat/blocks\tMERGED\n",
                Some(0),
            ),
            (
                "search.rg",
                "rg WidgetNode crates/",
                b"crates/a.rs:10:pub enum WidgetNode {\ncrates/b.rs:22:use WidgetNode;\n",
                Some(0),
            ),
            (
                "docker.ps",
                "docker ps",
                b"CONTAINER ID   IMAGE     STATUS        NAMES\nabc123         nginx     Up 2 hours    web\n",
                Some(0),
            ),
            (
                "k8s.get",
                "kubectl get pods",
                b"NAME       READY   STATUS    RESTARTS   AGE\napi-0      1/1     Running   0          3h\nworker-1   0/1     Pending   0          5s\n",
                Some(0),
            ),
            (
                "files.ls",
                "ls -la",
                b"total 16\ndrwxr-xr-x  4 user staff  128 Dec 20 10:00 src\n-rw-r--r--  1 user staff  512 Dec 20 09:59 Cargo.toml\n",
                Some(0),
            ),
        ];

        for &(expected_id, cmd, out, code) in cases {
            let parsed = apply_builtin_lens(cmd, out, code, &[])
                .unwrap_or_else(|e| panic!("{expected_id} aborted unexpectedly: {e:?}"))
                .unwrap_or_else(|| panic!("{expected_id} returned None"));
            assert_eq!(parsed.lens_id, expected_id);
            assert!(!parsed.nodes.is_empty());
            assert_valid_nodes(expected_id, &parsed.nodes);
        }

        // Disabled lens returns None.
        let disabled = vec!["git.status".to_owned()];
        assert_eq!(
            apply_builtin_lens("git status", b"M  a.rs\n", Some(0), &disabled).unwrap(),
            None
        );

        // Plain single-column `ls` stays raw (returns None).
        assert_eq!(
            apply_builtin_lens("ls", b"Cargo.toml\nsrc\nREADME.md\n", Some(0), &[]).unwrap(),
            None
        );

        // `gh pr view` uses Badge + KeyValue.
        let pr_view = apply_builtin_lens(
            "gh pr view 42",
            b"title:\tAdd command lenses\nstate:\tOPEN\nauthor:\toctocat\n",
            Some(0),
            &[],
        )
        .unwrap()
        .expect("gh pr view should parse");
        assert_eq!(pr_view.lens_id, "gh.pr");
        assert_valid_nodes("gh.pr", &pr_view.nodes);
    }

    #[test]
    fn gh_pr_space_expanded_and_tab_rows_and_tones() {
        let spaced = apply_builtin_lens(
            "gh pr list",
            b"#42 Add lenses   feat/lenses OPEN\n#41   Plugin blocks   feat/blocks   MERGED\n#40 Old PR   old-branch CLOSED\n#39 WIP   feat/wip DRAFT\n",
            Some(0),
            &[],
        )
        .unwrap()
        .expect("space-expanded gh pr list should parse");
        assert_valid_nodes("gh.pr", &spaced.nodes);
        let WidgetNode::Table { rows, .. } = &spaced.nodes[0] else {
            panic!("expected Table node");
        };
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].cells, vec!["#42", "Add lenses", "feat/lenses", "OPEN"]);
        assert_eq!(rows[0].tone, BadgeTone::Success);
        assert_eq!(rows[1].cells, vec!["#41", "Plugin blocks", "feat/blocks", "MERGED"]);
        assert_eq!(rows[1].tone, BadgeTone::Accent);
        assert_eq!(rows[2].cells, vec!["#40", "Old PR", "old-branch", "CLOSED"]);
        assert_eq!(rows[2].tone, BadgeTone::Danger);
        assert_eq!(rows[3].cells, vec!["#39", "WIP", "feat/wip", "DRAFT"]);
        assert_eq!(rows[3].tone, BadgeTone::Warning);
    }

    #[test]
    fn duplicate_headers_dedup_column_ids_in_docker_and_k8s() {
        for (cmd, expected_id) in [("docker ps", "docker.ps"), ("kubectl get pods", "k8s.get")] {
            let parsed = apply_builtin_lens(cmd, b"COL_1  COL_1  COL_1\na      b      c\n", Some(0), &[])
                .unwrap()
                .expect("should parse");
            assert_eq!(parsed.lens_id, expected_id);
            assert_valid_nodes(expected_id, &parsed.nodes);
            let WidgetNode::Table { columns, .. } = &parsed.nodes[0] else {
                panic!("expected Table node");
            };
            let ids: std::collections::HashSet<&str> = columns.iter().map(|c| c.id.as_str()).collect();
            assert_eq!(ids.len(), columns.len(), "duplicate column IDs in {expected_id}: {columns:?}");
        }
    }

    #[test]
    fn git_status_empty_nonzero_and_cargo_test_failures_status() {
        // Non-zero exit code with empty stdout must NOT claim clean working tree.
        assert_eq!(
            apply_builtin_lens("git status", b"", Some(128), &[]).unwrap(),
            None
        );
        // Zero exit code with empty stdout still reports clean.
        assert!(apply_builtin_lens("git status", b"", Some(0), &[]).unwrap().is_some());

        // `cargo test` with failure line but exit_code 0 / missing summary failed count must report FAIL.
        let parsed = apply_builtin_lens(
            "cargo test",
            b"test alpha::boom ... FAILED\ntest result: ok. 1 passed; 0 failed; 0 ignored\n",
            Some(0),
            &[],
        )
        .unwrap()
        .expect("should parse");
        assert_valid_nodes("cargo.test", &parsed.nodes);
        let WidgetNode::Stats { items } = &parsed.nodes[0] else {
            panic!("expected Stats node");
        };
        assert_eq!(items[0].value, "FAIL");
        assert_eq!(items[0].tone, BadgeTone::Danger);
    }

    #[test]
    fn batch2_builtin_lens_regressions() {
        // #9: cargo.check build-script warning vs generated footer
        let cc = apply_builtin_lens(
            "cargo check",
            b"warning: foo@0.1.0: codegen generated 2 warnings\nwarning: `foo` (lib) generated 1 warning\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Stats { items } = &cc.nodes[0] else { panic!() };
        assert_eq!(items[2].value, "1");

        // #10: cargo.test overflow rejected
        let overflow = format!(
            "test result: ok. {} passed; 0 failed; 0 ignored\ntest result: ok. 1 passed; 0 failed; 0 ignored\n",
            usize::MAX
        );
        assert_eq!(
            apply_builtin_lens("cargo test", overflow.as_bytes(), Some(0), &[]).unwrap(),
            None
        );

        // #11: nextest singular `1 test run:`
        let nx1 = apply_builtin_lens(
            "cargo nextest run",
            b"Summary [   0.10s] 1 test run: 1 passed, 0 skipped\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Stats { items } = &nx1.nodes[0] else { panic!() };
        assert_eq!(items[0].value, "PASS");
        assert_eq!(items[1].value, "1");

        // #12 & #17: nextest mixed failure categories and Skipped label
        let nx_mix = apply_builtin_lens(
            "cargo nextest run",
            b"Summary [   1.20s] 10 tests run: 3 passed, 2 failed (1 leaky), 1 exec failed, 1 timed out, 3 skipped\n",
            Some(100),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Stats { items } = &nx_mix.nodes[0] else { panic!() };
        assert_eq!(items[2].value, "4");
        assert!(items.iter().any(|s| s.label == "Skipped" && s.value == "3"));
        assert!(!items.iter().any(|s| s.label == "Ignored"));

        // #14: nextest progress counter stripped before dedup
        let nx_dup = apply_builtin_lens(
            "cargo nextest run",
            b"FAIL [ 0.01s] (  9/100) pkg::bin test_one\nFAIL [ 0.02s] ( 28/100) pkg::bin test_one\n",
            Some(100),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Stats { items } = &nx_dup.nodes[0] else { panic!() };
        assert_eq!(items[2].value, "1");
        let WidgetNode::List { items: list, .. } = &nx_dup.nodes[1] else { panic!() };
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "pkg::bin test_one");

        // #15: libtest indented stdout word before second `failures:` is NOT a failed test
        let lt_stdout = concat!(
            "test real_fail ... FAILED\n",
            "\nfailures:\n",
            "\n---- real_fail stdout ----\n",
            "    indentedword\n",
            "\nfailures:\n",
            "    real_fail\n",
            "\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n"
        );
        let lt = apply_builtin_lens("cargo test", lt_stdout.as_bytes(), Some(101), &[])
            .unwrap()
            .unwrap();
        let WidgetNode::List { items: list, .. } = &lt.nodes[1] else { panic!() };
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "real_fail");
        let WidgetNode::Code { text, .. } = &lt.nodes[2] else { panic!() };
        assert!(text.contains("indentedword"));

        // #16: cargo.test failure output truncation does not splice a later short line
        let big_line = "X".repeat(thurm_proto::ext::WIDGET_MAX_CODE_BYTES + 100);
        let trunc_out = format!("failures:\n    {big_line}\n    SHORT_TAIL_SENTINEL\nfailures:\n    t\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n");
        let lt_trunc = apply_builtin_lens("cargo test", trunc_out.as_bytes(), Some(101), &[])
            .unwrap()
            .unwrap();
        let WidgetNode::Code { text, .. } = &lt_trunc.nodes[2] else { panic!() };
        assert!(!text.contains("SHORT_TAIL_SENTINEL"));
        assert!(matches!(lt_trunc.nodes.last(), Some(WidgetNode::Text { text, .. }) if text.contains("truncated")));

        // #18: docker ps paused container is Warning, not Success
        let dps = apply_builtin_lens(
            "docker ps",
            b"CONTAINER ID   IMAGE   STATUS\nabc123456789   nginx   Up 5 minutes (Paused)\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &dps.nodes[0] else { panic!() };
        assert_eq!(rows[0].tone, BadgeTone::Warning);

        // #19 & #20: eza -l with 3-word name & repeated spaces preserved
        let eza = apply_builtin_lens(
            "eza -l",
            b".rw-r--r-- 1.2k alice 1 Jan 12:00 my  spaced name.txt\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &eza.nodes[0] else { panic!() };
        assert_eq!(rows[0].cells[0], "my  spaced name.txt");
        assert_eq!(rows[0].cells[1], "1.2k");
        assert_eq!(rows[0].cells[2], "1 Jan 12:00");

        let ls_sp = apply_builtin_lens(
            "ls -l",
            b"-rw-r--r-- 1 alice staff 10 Jan 1 12:00 a b.txt\n-rw-r--r-- 1 alice staff 10 Jan 1 12:00 a  b.txt\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &ls_sp.nodes[0] else { panic!() };
        assert_eq!(rows[0].cells[0], "a b.txt");
        assert_eq!(rows[1].cells[0], "a  b.txt");

        // #21: gh pr list TTY omits state -> UNKNOWN / Neutral
        let gh_tty = apply_builtin_lens(
            "gh pr list --state merged",
            b"ID  TITLE          BRANCH      CREATED AT\n#7  Fix bug        fix/bug     about 2 hours ago\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &gh_tty.nodes[0] else { panic!() };
        assert_eq!(rows[0].cells[3], "UNKNOWN");
        assert_eq!(rows[0].tone, BadgeTone::Neutral);

        // #22: gh pr view body `state:` cannot override header or create lens
        let gh_body = apply_builtin_lens(
            "gh pr view",
            b"title:\tMy PR\nstate:\tMERGED\n--\nstate:\tCLOSED\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        assert!(matches!(&gh_body.nodes[0], WidgetNode::Badge { text, .. } if text == "MERGED"));
        assert_eq!(
            apply_builtin_lens("gh pr view", b"just prose\n\nstate: CLOSED\n", Some(0), &[]).unwrap(),
            None
        );

        // #23: gh pr status bracketed branch + explicit state
        let gh_st = apply_builtin_lens(
            "gh pr status",
            b"#42 Subject [feat/x] - Merged\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &gh_st.nodes[0] else { panic!() };
        assert_eq!(rows[0].cells, vec!["#42", "Subject", "feat/x", "Merged"]);
        assert_eq!(rows[0].tone, BadgeTone::Accent);

        // #46: gh pr list raw tabs expanding to 1 space
        let gh_tab = apply_builtin_lens(
            "gh pr list",
            b"#42\tOne two\tabcde\tCLOSED\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &gh_tab.nodes[0] else { panic!() };
        assert_eq!(rows[0].cells, vec!["#42", "One two", "abcde", "CLOSED"]);

        // #24: git diff counts +++ / --- inside hunk and ignores +subject outside hunk
        let gd = apply_builtin_lens(
            "git show",
            b"+subject line\ndiff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n--- old\n+++ new\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Stats { items } = &gd.nodes[0] else { panic!() };
        assert_eq!(items[1].value, "+1");
        assert_eq!(items[2].value, "-1");

        // #25: git log SHA-256 64-hex commit hash
        let sha256 = "a".repeat(64);
        let gl = apply_builtin_lens(
            "git log",
            format!("commit {sha256}\nAuthor: Alice <a@b>\n\n    sha256 commit\n").as_bytes(),
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &gl.nodes[0] else { panic!() };
        assert_eq!(rows[0].cells[0], "aaaaaaaaaa");
        assert_eq!(rows[0].cells[2], "sha256 commit");

        // #26: git status XY counts staged deletion & AM
        let gs_xy = apply_builtin_lens(
            "git status --short",
            b"D  old.txt\nAM new.txt\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Stats { items } = &gs_xy.nodes[0] else { panic!() };
        assert_eq!(items[0].value, "2"); // Staged: D and A
        assert_eq!(items[1].value, "1"); // Modified/unstaged: M

        // #27: git status filename containing clean message
        let gs_name = apply_builtin_lens(
            "git status --short",
            b" M nothing to commit, working tree clean.txt\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        assert!(matches!(&gs_name.nodes[1], WidgetNode::Table { rows, .. } if rows.len() == 1));

        // #28: git status long-format branch header with pending merge is NOT clean
        assert_eq!(
            apply_builtin_lens(
                "git status",
                b"On branch main\nAll conflicts fixed but you are still merging.\n",
                Some(0),
                &[],
            )
            .unwrap(),
            None
        );

        // #29: k8s 0/1 Completed is Success, 0/1 Running is Warning
        let k8 = apply_builtin_lens(
            "kubectl get pods",
            b"NAME   READY   STATUS\njob1   0/1     Completed\nweb1   0/1     Running\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &k8.nodes[0] else { panic!() };
        assert_eq!(rows[0].tone, BadgeTone::Success);
        assert_eq!(rows[1].tone, BadgeTone::Warning);

        // #30: k8s mixed resource groups keep separate tables
        let k8_mix = apply_builtin_lens(
            "kubectl get pods,services",
            b"NAME   READY   STATUS\np1     1/1     Running\n\nNAME   TYPE        CLUSTER-IP\ns1     ClusterIP   10.0.0.1\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        assert_eq!(k8_mix.nodes.len(), 2);

        // #31: k8s >16 columns keeps col 17 out of col 16
        let header: String = (1..=17).map(|i| format!("C{i:<4}")).collect::<Vec<_>>().join("  ");
        let row: String = (1..=17).map(|i| format!("V{i:<4}")).collect::<Vec<_>>().join("  ");
        let k8_wide = apply_builtin_lens(
            "kubectl get pods -o custom-columns=...",
            format!("{header}\n{row}\n").as_bytes(),
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { columns, rows, .. } = &k8_wide.nodes[0] else { panic!() };
        assert_eq!(columns.len(), 16);
        assert_eq!(rows[0].cells[15], "V16");

        // #32: search.rg path with spaces
        let rg_sp = apply_builtin_lens(
            "rg --no-heading -H -n foo",
            b"a.txt:1:foo\nmy notes.txt:2:foo bar\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &rg_sp.nodes[1] else { panic!() };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].cells[0], "my notes.txt");

        // #33: search.rg heading group switches to `Makefile` (no slash or dot)
        let rg_hdr = apply_builtin_lens(
            "rg foo",
            b"src/main.rs\n10:foo()\n\nMakefile\n3:all: foo\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &rg_hdr.nodes[1] else { panic!() };
        assert_eq!(rows[0].cells[0], "src/main.rs");
        assert_eq!(rows[1].cells[0], "Makefile");
    }

    #[test]
    fn kritika_round2_lens_regressions() {
        // cargo.test: literal `failures:` inside captured stdout stays in Code, not Failed Tests.
        let ct = apply_builtin_lens(
            "cargo test",
            concat!(
                "test real::failing ... FAILED\n\n",
                "failures:\n\n",
                "---- real::failing stdout ----\n",
                "failures:\n",
                "    diagnostic words from test output\n\n",
                "failures:\n",
                "    real::failing\n\n",
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
            )
            .as_bytes(),
            Some(101),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::List { items, .. } = ct
            .nodes
            .iter()
            .find(|n| matches!(n, WidgetNode::List { .. }))
            .expect("failed tests list")
        else {
            unreachable!()
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "real::failing");
        let code = ct
            .nodes
            .iter()
            .find_map(|n| match n {
                WidgetNode::Code { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .expect("failure output code");
        assert!(code.contains("diagnostic words from test output"), "{code:?}");

        // gh.pr view: capitalized TTY metadata labels rendered, body lines after blank ignored.
        let pr = apply_builtin_lens(
            "gh pr view 42",
            concat!(
                "Add command lenses\n",
                "Open • alice wants to merge 1 commit into main\n",
                "Reviewers: bob\n",
                "Labels: enhancement, ui\n",
                "\n",
                "Milestone: should-not-parse\n",
            )
            .as_bytes(),
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let kvs: Vec<(&str, &str)> = pr
            .nodes
            .iter()
            .filter_map(|n| match n {
                WidgetNode::KeyValue { key, value, .. } => Some((key.as_str(), value.as_str())),
                _ => None,
            })
            .collect();
        assert!(kvs.iter().any(|(k, v)| *k == "reviewers" && *v == "bob"), "{kvs:?}");
        assert!(kvs.iter().any(|(k, v)| *k == "labels" && *v == "enhancement, ui"), "{kvs:?}");
        assert!(!kvs.iter().any(|(k, _)| *k == "milestone"), "{kvs:?}");

        // git.diff: custom output indicator returns None instead of partial counts.
        assert_eq!(
            apply_builtin_lens(
                "git diff --output-indicator-context=.",
                b"diff --git a/a.rs b/a.rs\n@@ -1,3 +1,3 @@\n.ctx\n-old\n+new\n",
                Some(0),
                &[],
            )
            .unwrap(),
            None
        );

        // search.rg: heading group followed by leading context lines associates matches properly.
        let rg_ctx = apply_builtin_lens(
            "rg --heading -n -B 1 needle",
            b"src/a.rs\n9-before\n10:needle here\n\nsrc/b.rs\n1:needle too\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Stats { items: stats } = &rg_ctx.nodes[0] else { panic!() };
        assert_eq!(stats[0].value, "2");
        assert_eq!(stats[1].value, "2");
        let WidgetNode::Table { rows, .. } = &rg_ctx.nodes[1] else { panic!() };
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].cells[0].as_str(), rows[0].cells[1].as_str()), ("src/a.rs", "10"));
        assert_eq!((rows[1].cells[0].as_str(), rows[1].cells[1].as_str()), ("src/b.rs", "1"));

        // sudo edit mode rejected inside grouped short options, while -u value is not misread.
        assert!(normalize_command("sudo -ne /etc/hosts").is_none());
        assert!(normalize_command("sudo -ke /etc/hosts").is_none());
        assert!(normalize_command("sudo -u root -ne /etc/hosts").is_none());
        assert_eq!(normalize_command("sudo -u edit ls").unwrap().line, "ls");
        assert_eq!(normalize_command("sudo -uefoo ls").unwrap().line, "ls");

        // normalize_grid_rows carries SGR 8 concealment across physical wrapped rows.
        let wrapped_hidden = normalize_grid_rows(&[
            (b"pub \x1b[8mSECRET_".as_slice(), true),
            (b"CONTINUED\x1b[28m end".as_slice(), false),
        ])
        .unwrap();
        assert_eq!(wrapped_hidden.len(), 1);
        assert!(!wrapped_hidden[0].text.contains("SECRET_"));
        assert!(!wrapped_hidden[0].text.contains("CONTINUED"));
        assert!(wrapped_hidden[0].text.contains("pub "));
        assert!(wrapped_hidden[0].text.contains(" end"));
    }

    #[test]
    fn kritika_round3_lens_regressions() {
        // cargo.test: captured prose and indented `test result:` lines are not summary boundaries.
        let ct = apply_builtin_lens(
            "cargo test",
            concat!(
                "test real::failing ... FAILED\n\n",
                "failures:\n\n",
                "---- real::failing stdout ----\n",
                "failures:\n",
                "    fake_from_stdout\n",
                "test result: prose mentioning 99 passed; 0 failed; 0 ignored\n",
                "    test result: ok. 50 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n\n",
                "failures:\n",
                "    real::failing\n\n",
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s\n",
            )
            .as_bytes(),
            Some(101),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Stats { items: ct_stats } = &ct.nodes[0] else { panic!() };
        assert_eq!(ct_stats[1].value, "0"); // Passed
        assert_eq!(ct_stats[2].value, "1"); // Failed
        let WidgetNode::List { items, .. } = ct
            .nodes
            .iter()
            .find(|n| matches!(n, WidgetNode::List { .. }))
            .expect("failed tests list")
        else {
            unreachable!()
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "real::failing");
        let code = ct
            .nodes
            .iter()
            .find_map(|n| match n {
                WidgetNode::Code { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .expect("failure output code");
        assert!(code.contains("test result: prose mentioning 99 passed"), "{code:?}");

        // git.diff: abbreviated --output-indicator-* options before `--` return None, after `--` stay parsed.
        let sample_diff = b"diff --git a/f.rs b/f.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n";
        for cmd in [
            "git diff --output-indicator-c=.",
            "git diff --output-indicator-c .",
            "git diff --output-indicator-n=+",
            "git diff --output-indicator-o=-",
            "git diff --output-indicator-new=x",
        ] {
            assert!(
                apply_builtin_lens(cmd, sample_diff, Some(0), &[])
                    .unwrap()
                    .is_none(),
                "expected None for {cmd}"
            );
        }
        assert!(
            apply_builtin_lens("git diff -- --output-indicator-c=.", sample_diff, Some(0), &[])
                .unwrap()
                .is_some()
        );

        // search.rg: explicit `--heading` with filenames enabled keeps `2026-notes.txt` heading.
        let rg_digits = apply_builtin_lens(
            "rg --heading -n needle",
            b"2026-notes.txt\n10:needle one\n\nsrc/lib.rs\n4:needle two\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Stats { items: rg_stats } = &rg_digits.nodes[0] else { panic!() };
        assert_eq!(rg_stats[0].value, "2");
        assert_eq!(rg_stats[1].value, "2");
        let WidgetNode::Table { rows, .. } = &rg_digits.nodes[1] else { panic!() };
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].cells[0].as_str(), rows[0].cells[1].as_str()), ("2026-notes.txt", "10"));
        assert_eq!((rows[1].cells[0].as_str(), rows[1].cells[1].as_str()), ("src/lib.rs", "4"));

        // Leading context before a match is still preserved when heading mode has context.
        let rg_digits_ctx = apply_builtin_lens(
            "rg --heading -n -B 1 needle",
            b"2026-notes.txt\n9-context line\n10:needle one\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &rg_digits_ctx.nodes[1] else { panic!() };
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].cells[0].as_str(), rows[0].cells[1].as_str()), ("2026-notes.txt", "10"));

        // Single explicit input without `-H` omits filenames in ripgrep; `9-context` must not become a heading.
        let rg_single_file = apply_builtin_lens(
            "rg --heading -n -B 1 needle file.txt",
            b"9-context\n10:needle\n",
            Some(0),
            &[],
        )
        .unwrap();
        assert!(rg_single_file.is_none());

        // With explicit `-e` and one path argument, filename emission is still ambiguous without `-H`.
        let rg_single_file_e = apply_builtin_lens(
            "rg --heading -n -B 1 -e needle file.txt",
            b"9-context\n10:needle\n",
            Some(0),
            &[],
        )
        .unwrap();
        assert!(rg_single_file_e.is_none());

        // With explicit `-H` / `--with-filename`, a digit-dash filename heading is still recognized.
        let rg_single_file_h = apply_builtin_lens(
            "rg --heading -H -n -B 1 needle 2026-notes.txt",
            b"2026-notes.txt\n9-context line\n10:needle one\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &rg_single_file_h.nodes[1] else { panic!() };
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].cells[0].as_str(), rows[0].cells[1].as_str()), ("2026-notes.txt", "10"));

        // Multiple explicit paths emit filenames by default in ripgrep.
        let rg_multi_file = apply_builtin_lens(
            "rg --heading -n -B 1 needle 2026-notes.txt src/lib.rs",
            b"2026-notes.txt\n9-context line\n10:needle one\n\nsrc/lib.rs\n4:needle two\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &rg_multi_file.nodes[1] else { panic!() };
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].cells[0].as_str(), rows[0].cells[1].as_str()), ("2026-notes.txt", "10"));
        assert_eq!((rows[1].cells[0].as_str(), rows[1].cells[1].as_str()), ("src/lib.rs", "4"));

        // Without explicit `--heading`, a bare `9-context` line is still not treated as a filename heading.
        let rg_no_heading = apply_builtin_lens(
            "rg -n -B 1 needle",
            b"9-context\n10:needle\n",
            Some(0),
            &[],
        )
        .unwrap();
        assert!(rg_no_heading.is_none());

        // Ripgrep options that take separate value arguments must not count those values as paths.
        for cmd in [
            "rg --heading -n -t rust needle file.txt",
            "rg --heading -n -d 2 needle file.txt",
            "rg --heading -n -E utf-8 needle file.txt",
            "rg --heading -n --glob '*.rs' needle file.txt",
            "rg --heading -n --ignore-file .rgignore needle file.txt",
            "rg --heading -n --unknown-future-flag val needle file.txt",
        ] {
            let res = apply_builtin_lens(cmd, b"9-context\n10:needle\n", Some(0), &[]).unwrap();
            assert!(res.is_none(), "expected None for `{cmd}`");
        }

        // Single directory argument without `-H` still preserves directory-qualified headings,
        // including digit-dash directory names like `2026-src/lib.rs`.
        let rg_single_dir = apply_builtin_lens(
            "rg --heading -n needle 2026-src",
            b"2026-src/lib.rs\n10:needle\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &rg_single_dir.nodes[1] else { panic!() };
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].cells[0].as_str(), rows[0].cells[1].as_str()),
            ("2026-src/lib.rs", "10")
        );

        let rg_single_dir_trailing_slash = apply_builtin_lens(
            "rg --heading -H -n -B 1 needle 2026-src/",
            b"2026-src/lib.rs\n9-context line\n10:needle\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &rg_single_dir_trailing_slash.nodes[1] else {
            panic!()
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].cells[0].as_str(), rows[0].cells[1].as_str()),
            ("2026-src/lib.rs", "10")
        );

        // Paths supplied via `--in` / `--in0` make filename emission ambiguous unless `-H` is explicit.
        for cmd in [
            "rg --heading -n --in paths.txt needle",
            "rg --heading -n --in=paths.txt needle",
            "rg --heading -n --in0 paths.txt needle",
            "rg --heading -n --in0=paths.txt needle",
        ] {
            let res = apply_builtin_lens(cmd, b"9-before\n10:needle\n", Some(0), &[]).unwrap();
            assert!(res.is_none(), "expected None for `{cmd}`");
        }
        let rg_in_with_h = apply_builtin_lens(
            "rg --heading -H -n --in paths.txt needle",
            b"2026-notes.txt\n9-before\n10:needle\n",
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Table { rows, .. } = &rg_in_with_h.nodes[1] else {
            panic!()
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].cells[0].as_str(), rows[0].cells[1].as_str()),
            ("2026-notes.txt", "10")
        );

        // Single-file input with leading context must not accept a digit-dash path prefix as a heading.
        for cmd in [
            "rg --heading -n -B 1 needle 9-notes.txt",
            "rg --heading -nB1 needle 9-notes.txt",
            "rg --heading -nC2 needle 9-notes.txt",
            "rg --heading -n --before-context=1 needle 9-notes.txt",
            "rg --heading -n --context=2 needle 9-notes.txt",
            "rg --heading -n --passthru needle 9-notes.txt",
        ] {
            let res = apply_builtin_lens(
                cmd,
                b"9-notes.txt/example\n10:needle\n",
                Some(0),
                &[],
            )
            .unwrap();
            assert!(res.is_none(), "expected None for `{cmd}`");
        }

        // Unqualified digit-dash context under a single digit-dash input path is still rejected.
        let rg_single_digit_file = apply_builtin_lens(
            "rg --heading -n -B 1 needle 2026-src",
            b"9-context\n10:needle\n",
            Some(0),
            &[],
        )
        .unwrap();
        assert!(rg_single_digit_file.is_none());

        // Mixed `--in paths.txt` output with an ambiguous digit-dash heading must fall back to raw
        // rather than emitting a partial Native view containing only `a.txt`.
        let mixed_in = b"a.txt\n1:needle\n\n2026-notes.txt\n10:needle\n";
        let rg_mixed_in = apply_builtin_lens(
            "rg --heading -n -B 1 --in paths.txt needle",
            mixed_in,
            Some(0),
            &[],
        )
        .unwrap();
        assert!(rg_mixed_in.is_none());

        let rg_mixed_in_h = apply_builtin_lens(
            "rg --heading -H -n -B 1 --in paths.txt needle",
            mixed_in,
            Some(0),
            &[],
        )
        .unwrap()
        .unwrap();
        let WidgetNode::Stats { items: mixed_stats } = &rg_mixed_in_h.nodes[0] else {
            panic!()
        };
        assert_eq!(mixed_stats[0].value, "2");
        assert_eq!(mixed_stats[1].value, "2");
        let WidgetNode::Table { rows, .. } = &rg_mixed_in_h.nodes[1] else {
            panic!()
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].cells[0].as_str(), rows[0].cells[1].as_str()),
            ("a.txt", "1")
        );
        assert_eq!(
            (rows[1].cells[0].as_str(), rows[1].cells[1].as_str()),
            ("2026-notes.txt", "10")
        );

        // Digit-dash directory group under SinglePath with `-B 1` must return None instead of
        // falling through to parse `10:12:needle` as flat match `file="10", line="12"`.
        let rg_single_dir_colon_match = apply_builtin_lens(
            "rg --heading -n -B 1 needle 2026-src",
            b"2026-src/lib.rs\n10:12:needle\n",
            Some(0),
            &[],
        )
        .unwrap();
        assert!(rg_single_dir_colon_match.is_none());

        // Explicit `--no-heading` with filenames enabled skips the heading probe so flat context
        // lines in numeric filenames do not abort the Native view.
        for cmd in [
            "rg --no-heading -H -n -B 1 needle 42",
            "rg --heading --no-heading -H -n -B 1 needle 42",
            "rg --no-heading -I -H -n -B 1 needle 42",
            "rg --no-heading --column --no-column -H -n -B 1 needle 42",
        ] {
            let res = apply_builtin_lens(cmd, b"42-1-before\n42:2:needle\n", Some(0), &[])
                .unwrap()
                .unwrap();
            let WidgetNode::Table { rows, .. } = &res.nodes[1] else {
                panic!("expected Table for `{cmd}`")
            };
            assert_eq!(rows.len(), 1, "expected 1 row for `{cmd}`");
            assert_eq!(
                (rows[0].cells[0].as_str(), rows[0].cells[1].as_str()),
                ("42", "2"),
                "unexpected row for `{cmd}`"
            );
        }

        // `--vimgrep` and `--column` emit `file:line:column:text` (and vimgrep emits multiple
        // matches per line), so fall back to raw instead of mangling the 3-column lens.
        for cmd in [
            "rg --vimgrep --heading -n -B 1 needle 42",
            "rg --vimgrep --no-column -H -n -B 1 needle 42",
            "rg --column -H -n -B 1 needle 42",
            "rg --heading --column -n needle",
        ] {
            let res =
                apply_builtin_lens(cmd, b"42-1-before\n42:2:1:needle\n", Some(0), &[]).unwrap();
            assert!(res.is_none(), "expected None for `{cmd}`");
        }

        // Effective `-I` / `--no-filename`, or `--no-heading` when filenames are not guaranteed
        // (single file, implicit stdin with 0 paths, explicit `-` stdin, or ambiguous flags),
        // must not run the filename-prefixed flat parser on filename-free output.
        for cmd in [
            "rg --no-heading -I -n -B 1 needle notes.txt",
            "rg --no-heading --no-filename -n -B 1 needle notes.txt",
            "rg --no-heading -H -I -n -B 1 needle notes.txt",
            "rg -I -n -B 1 needle notes.txt",
            "rg --heading -I -n -B 1 needle notes.txt",
            "rg --no-heading -n -B 1 needle notes.txt",
            "rg --no-heading -n needle",
            "rg --no-heading -n needle -",
            "rg --no-heading -n needle -- -",
            "rg --no-heading -n -B 1 --unknown-flag val needle",
        ] {
            let res = apply_builtin_lens(cmd, b"1-before\n2:123:needle\n", Some(0), &[]).unwrap();
            assert!(res.is_none(), "expected None for `{cmd}`");
        }

        // Flat search of a single directory keeps the Native view when every match row is rooted
        // under that directory (including when `-` is the pattern rather than stdin).
        for (cmd, output, expected_text) in [
            ("rg --no-heading -n needle src/", b"src/lib.rs:10:needle\n".as_slice(), "needle"),
            ("rg --no-heading -n needle src", b"src/lib.rs:10:needle\n".as_slice(), "needle"),
            ("rg --no-heading -n - src/", b"src/lib.rs:10:-\n".as_slice(), "-"),
        ] {
            let res = apply_builtin_lens(cmd, output, Some(0), &[])
                .unwrap()
                .unwrap_or_else(|| panic!("expected Native view for `{cmd}`"));
            let WidgetNode::Table { rows, .. } = &res.nodes[1] else {
                panic!("expected Table for `{cmd}`")
            };
            assert_eq!(rows.len(), 1, "expected 1 row for `{cmd}`");
            assert_eq!(
                (
                    rows[0].cells[0].as_str(),
                    rows[0].cells[1].as_str(),
                    rows[0].cells[2].as_str(),
                ),
                ("src/lib.rs", "10", expected_text),
                "unexpected row for `{cmd}`"
            );
        }

        // Mixed output under FlatSinglePath where any row escapes the directory falls back to raw.
        assert!(
            apply_builtin_lens(
                "rg --no-heading -n needle src/",
                b"src/lib.rs:10:needle\n2:123:needle\n",
                Some(0),
                &[],
            )
            .unwrap()
            .is_none()
        );
    }
}
