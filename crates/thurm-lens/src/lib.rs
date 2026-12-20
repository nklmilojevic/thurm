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
    CaptureAbort, LENS_MAX_CAPTURE_BYTES, LensLine, LensLink, normalize_lines,
    normalize_lines_with_cols, normalize_plain_lines, validate_osc8_url,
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
    fn line_normalizer_joins_soft_wraps_when_cols_given() {
        let raw = b"12345678901234567890\ncontinuation\n";
        let lines = normalize_lines_with_cols(raw, Some(20)).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "12345678901234567890continuation");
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
}
