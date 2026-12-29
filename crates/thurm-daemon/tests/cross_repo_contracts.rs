//! Cross-repo wire JSON & capability contract tests between `thurm_proto` (emitted by `thurmd` /
//! `thurm-ffi`) and `thurm-ios` (`AgentStream.swift`, `GitDiffView.swift`, `HostSession.swift`,
//! `Models.swift`).

use std::collections::BTreeSet;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thurm_proto::{
    AgentItem, AgentItemKind, AgentItemV2, AgentMediaChunk, AgentMediaRef, AgentState, AgentStatus,
    AgentStreamDelta, AgentStreamSnapshot, AgentStreamV2Delta, AgentStreamV2Snapshot,
    CAP_AGENT_ACTIVITY, CAP_AGENT_INTERRUPT, CAP_AGENT_MEDIA, CAP_AGENT_STREAM, CAP_DELTA_ATTACH,
    CAP_GIT_DIFF,
    CAP_GIT_DIFF_SCOPES, CAP_HOST_BOOK_SYNC, CAP_MOBILE, CAP_MOBILE_EXT_FORWARDS,
    CAP_MOBILE_EXT_UI, CAP_PANE_TITLES, CAP_PENDING_PROMPT, CAP_PERMISSION_ACTIONS,
    CAP_PRESENCE, CAP_PUSH_RULES, CAP_PUSH_START, CAP_REMOTE_EXT_UI, CAP_SHARE,
    CAP_TAILNET_DISCOVER, CAPABILITIES, DEFAULT_SHARE_TTL_SECS, DiscoveredPeer, Envelope, Event,
    GitCommitInfo, GitDiff, GitDiffFile, GitDiffScope, GitFileStatus, GitInfo, HostBookPatch,
    HostBookWriterInfo, IngressPreamble, MAX_ACTIVE_SHARES, MAX_CONTROL_REASON_BYTES,
    MAX_PEERS_PER_SHARE, MAX_PRESENCE_PER_PANE, MAX_SHARE_LABEL_BYTES, MAX_SHARE_TTL_SECS,
    MIN_COMPATIBLE_PROTOCOL, MIN_SHARE_TTL_SECS, PROTOCOL_VERSION, PaneActivity, PaneInfo,
    PaneSize, PaneTitles, PeerPresence, PeerProbeStatus, PermissionAction, Principal,
    PrincipalKind, ProcessInfo, ProgramMatch, ProgramRecord, ProgramState, Progress,
    ProgressState, PushRules, Request, Response, SHARE_ID_LEN, SHARE_SECRET_LEN, ServerMessage,
    ShareControlRequest, ShareInfo, ShareMode, ShareScope, ShareSessionState, SignedHostBook,
    SyncedHostRecord, TailnetDiscoverOptions, TrustedWriter, canonical_host_book_bytes,
    canonical_host_book_patch_bytes, codec, ct_eq_32, ext, tailnet, validate_control_reason,
    validate_share_id, validate_share_label, validate_share_secret, validate_share_ttl,
};

fn assert_keys(value: &Value, expected: &[&str], context: &str) {
    let obj = value
        .as_object()
        .unwrap_or_else(|| panic!("{context}: expected JSON object, got {value}"));
    let actual: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    let expected_set: BTreeSet<&str> = expected.iter().copied().collect();
    assert_eq!(actual, expected_set, "{context}: key mismatch");
}

fn assert_variant<'a>(value: &'a Value, variant: &str, context: &str) -> &'a Value {
    let obj = value.as_object().unwrap_or_else(|| {
        panic!("{context}: expected externally tagged enum object, got {value}")
    });
    assert_eq!(
        obj.len(),
        1,
        "{context}: externally tagged enum must have 1 key, got {obj:?}"
    );
    obj.get(variant)
        .unwrap_or_else(|| panic!("{context}: missing variant {variant:?} in {obj:?}"))
}

fn json_roundtrip<T: Serialize + DeserializeOwned>(value: &T) -> T {
    let raw = serde_json::to_string(value).expect("json serialize");
    serde_json::from_str(&raw).expect("json deserialize")
}

fn postcard_roundtrip<T: Serialize + DeserializeOwned>(value: &T) -> T {
    let frame = codec::encode(value).expect("postcard encode");
    let mut slice = frame.as_slice();
    codec::read_message(&mut slice)
        .expect("postcard decode")
        .expect("expected postcard frame")
}

fn sample_agent_items() -> Vec<AgentItem> {
    vec![
        AgentItem {
            seq: 1,
            timestamp_ms: Some(1_700_000_000_001),
            kind: AgentItemKind::User {
                text: "Fix the failing test".into(),
            },
        },
        AgentItem {
            seq: 2,
            timestamp_ms: Some(1_700_000_000_002),
            kind: AgentItemKind::Thinking {
                text: "Checking the diff first".into(),
            },
        },
        AgentItem {
            seq: 3,
            timestamp_ms: Some(1_700_000_000_003),
            kind: AgentItemKind::ToolCall {
                call_id: "call_1".into(),
                name: "Edit".into(),
                summary: "src/lib.rs".into(),
                detail: Some("-old\n+new".into()),
                is_diff: true,
            },
        },
        AgentItem {
            seq: 4,
            timestamp_ms: None,
            kind: AgentItemKind::ToolCall {
                call_id: "call_2".into(),
                name: "Read".into(),
                summary: "README.md".into(),
                detail: None,
                is_diff: false,
            },
        },
        AgentItem {
            seq: 5,
            timestamp_ms: Some(1_700_000_000_005),
            kind: AgentItemKind::ToolResult {
                call_id: "call_1".into(),
                name: Some("Edit".into()),
                output: "updated".into(),
                is_error: false,
                truncated: false,
            },
        },
        AgentItem {
            seq: 6,
            timestamp_ms: None,
            kind: AgentItemKind::ToolResult {
                call_id: "call_2".into(),
                name: None,
                output: "permission denied".into(),
                is_error: true,
                truncated: true,
            },
        },
        AgentItem {
            seq: 7,
            timestamp_ms: Some(1_700_000_000_007),
            kind: AgentItemKind::Assistant {
                text: "Done — the test passes now.".into(),
            },
        },
        AgentItem {
            seq: 8,
            timestamp_ms: None,
            kind: AgentItemKind::Notice {
                text: "Session compacted".into(),
                is_error: false,
            },
        },
        AgentItem {
            seq: 9,
            timestamp_ms: Some(1_700_000_000_009),
            kind: AgentItemKind::Other {
                label: "Plan".into(),
                text: "Verify edge cases".into(),
            },
        },
    ]
}

#[test]
fn agent_stream_snapshot_and_item_kinds_wire_contract() {
    let items = sample_agent_items();
    let snap = AgentStreamSnapshot {
        pane: 9,
        supported: true,
        agent_kind: Some("claude".into()),
        session_id: Some("sess-1".into()),
        items: items.clone(),
        has_more: true,
        total_items: 25,
    };

    let resp = Response::AgentStream(snap.clone());
    let resp_json = serde_json::to_value(&resp).expect("serialize Response::AgentStream");
    let inner = assert_variant(&resp_json, "AgentStream", "Response::AgentStream");
    assert_keys(
        inner,
        &[
            "pane",
            "supported",
            "agent_kind",
            "session_id",
            "items",
            "has_more",
            "total_items",
        ],
        "AgentStreamSnapshot",
    );
    assert_eq!(inner["pane"].as_u64(), Some(9));
    assert_eq!(inner["supported"].as_bool(), Some(true));
    assert_eq!(inner["agent_kind"].as_str(), Some("claude"));
    assert_eq!(inner["session_id"].as_str(), Some("sess-1"));
    assert_eq!(inner["has_more"].as_bool(), Some(true));
    assert_eq!(inner["total_items"].as_u64(), Some(25));

    let json_items = inner["items"].as_array().expect("items array");
    assert_eq!(json_items.len(), 9);
    for (idx, item) in json_items.iter().enumerate() {
        assert_keys(
            item,
            &["seq", "timestamp_ms", "kind"],
            &format!("AgentItem[{idx}]"),
        );
    }
    assert_eq!(json_items[0]["seq"].as_u64(), Some(1));
    assert_eq!(
        json_items[0]["timestamp_ms"].as_u64(),
        Some(1_700_000_000_001)
    );
    assert!(json_items[3]["timestamp_ms"].is_null());

    // All 7 AgentItemKind variants with exact externally-tagged keys & optional field shapes.
    let user = assert_variant(&json_items[0]["kind"], "User", "User");
    assert_keys(user, &["text"], "User");

    let thinking = assert_variant(&json_items[1]["kind"], "Thinking", "Thinking");
    assert_keys(thinking, &["text"], "Thinking");

    let tool_call_with_detail =
        assert_variant(&json_items[2]["kind"], "ToolCall", "ToolCall(Some)");
    assert_keys(
        tool_call_with_detail,
        &["call_id", "name", "summary", "detail", "is_diff"],
        "ToolCall(Some)",
    );
    assert_eq!(tool_call_with_detail["detail"].as_str(), Some("-old\n+new"));
    assert_eq!(tool_call_with_detail["is_diff"].as_bool(), Some(true));

    let tool_call_no_detail = assert_variant(&json_items[3]["kind"], "ToolCall", "ToolCall(None)");
    assert_keys(
        tool_call_no_detail,
        &["call_id", "name", "summary", "detail", "is_diff"],
        "ToolCall(None)",
    );
    assert!(tool_call_no_detail["detail"].is_null());
    assert_eq!(tool_call_no_detail["is_diff"].as_bool(), Some(false));

    let tool_res_with_name =
        assert_variant(&json_items[4]["kind"], "ToolResult", "ToolResult(Some)");
    assert_keys(
        tool_res_with_name,
        &["call_id", "name", "output", "is_error", "truncated"],
        "ToolResult(Some)",
    );
    assert_eq!(tool_res_with_name["name"].as_str(), Some("Edit"));

    let tool_res_no_name = assert_variant(&json_items[5]["kind"], "ToolResult", "ToolResult(None)");
    assert_keys(
        tool_res_no_name,
        &["call_id", "name", "output", "is_error", "truncated"],
        "ToolResult(None)",
    );
    assert!(tool_res_no_name["name"].is_null());
    assert_eq!(tool_res_no_name["is_error"].as_bool(), Some(true));
    assert_eq!(tool_res_no_name["truncated"].as_bool(), Some(true));

    let assistant = assert_variant(&json_items[6]["kind"], "Assistant", "Assistant");
    assert_keys(assistant, &["text"], "Assistant");

    let notice = assert_variant(&json_items[7]["kind"], "Notice", "Notice");
    assert_keys(notice, &["text", "is_error"], "Notice");
    assert_eq!(notice["is_error"].as_bool(), Some(false));

    let other = assert_variant(&json_items[8]["kind"], "Other", "Other");
    assert_keys(other, &["label", "text"], "Other");

    // JSON & postcard roundtrips.
    assert_eq!(json_roundtrip(&snap), snap);
    assert_eq!(postcard_roundtrip(&snap), snap);

    let msg = ServerMessage::Response {
        id: 11,
        result: Ok(Response::AgentStream(snap.clone())),
    };
    let decoded_json: ServerMessage = json_roundtrip(&msg);
    assert!(matches!(
        decoded_json,
        ServerMessage::Response {
            id: 11,
            result: Ok(Response::AgentStream(ref s))
        } if s == &snap
    ));
    let decoded_postcard: ServerMessage = postcard_roundtrip(&msg);
    assert!(matches!(
        decoded_postcard,
        ServerMessage::Response {
            id: 11,
            result: Ok(Response::AgentStream(ref s))
        } if s == &snap
    ));
}

#[test]
fn agent_stream_delta_wire_contract() {
    let append_delta = AgentStreamDelta {
        pane: 9,
        supported: true,
        agent_kind: Some("claude".into()),
        session_id: Some("sess-1".into()),
        reset: false,
        items: vec![sample_agent_items().remove(6)],
        has_more: true,
        total_items: 26,
    };

    let ev_json = serde_json::to_value(Event::AgentStream(append_delta.clone()))
        .expect("serialize Event::AgentStream");
    let inner = assert_variant(&ev_json, "AgentStream", "Event::AgentStream");
    assert_keys(
        inner,
        &[
            "pane",
            "supported",
            "agent_kind",
            "session_id",
            "reset",
            "items",
            "has_more",
            "total_items",
        ],
        "AgentStreamDelta(append)",
    );
    assert_eq!(inner["reset"].as_bool(), Some(false));
    assert_eq!(inner["supported"].as_bool(), Some(true));
    assert_eq!(inner["items"].as_array().map(Vec::len), Some(1));

    // Session switch / unsupported shape (`reset: true`, `supported: false`).
    let reset_unsupported = AgentStreamDelta {
        pane: 9,
        supported: false,
        agent_kind: None,
        session_id: None,
        reset: true,
        items: Vec::new(),
        has_more: false,
        total_items: 0,
    };
    let reset_json = serde_json::to_value(Event::AgentStream(reset_unsupported.clone()))
        .expect("serialize reset delta");
    let reset_inner = assert_variant(&reset_json, "AgentStream", "Event::AgentStream(reset)");
    assert_keys(
        reset_inner,
        &[
            "pane",
            "supported",
            "agent_kind",
            "session_id",
            "reset",
            "items",
            "has_more",
            "total_items",
        ],
        "AgentStreamDelta(reset)",
    );
    assert_eq!(reset_inner["supported"].as_bool(), Some(false));
    assert_eq!(reset_inner["reset"].as_bool(), Some(true));
    assert!(reset_inner["agent_kind"].is_null());
    assert!(reset_inner["session_id"].is_null());
    assert_eq!(reset_inner["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(reset_inner["total_items"].as_u64(), Some(0));

    for delta in [&append_delta, &reset_unsupported] {
        assert_eq!(&json_roundtrip(delta), delta);
        assert_eq!(&postcard_roundtrip(delta), delta);
        let msg = ServerMessage::Event(Event::AgentStream(delta.clone()));
        let back: ServerMessage = postcard_roundtrip(&msg);
        assert!(matches!(
            back,
            ServerMessage::Event(Event::AgentStream(ref d)) if d == delta
        ));
    }
}

#[test]
fn git_diff_and_all_file_statuses_wire_contract() {
    let status_cases = [
        (GitFileStatus::Modified, "modified"),
        (GitFileStatus::Added, "added"),
        (GitFileStatus::Deleted, "deleted"),
        (GitFileStatus::Renamed, "renamed"),
        (GitFileStatus::Untracked, "untracked"),
        (GitFileStatus::Unmerged, "unmerged"),
        (GitFileStatus::Copied, "copied"),
        (GitFileStatus::TypeChanged, "type_changed"),
        (GitFileStatus::Other, "other"),
    ];
    for (status, expected_str) in status_cases {
        let v = serde_json::to_value(status).expect("serialize GitFileStatus");
        assert_eq!(v.as_str(), Some(expected_str), "{status:?}");
        assert_eq!(json_roundtrip(&status), status);
        assert_eq!(postcard_roundtrip(&status), status);
    }

    let diff = GitDiff {
        root: "/repo".into(),
        branch: "main".into(),
        files: vec![
            GitDiffFile {
                path: "src/lib.rs".into(),
                old_path: None,
                status: GitFileStatus::Modified,
                added: 4,
                removed: 1,
                patch: "@@ -1 +1 @@\n-old\n+new\n".into(),
                binary: false,
                truncated: false,
            },
            GitDiffFile {
                path: "src/new_name.rs".into(),
                old_path: Some("src/old_name.rs".into()),
                status: GitFileStatus::Renamed,
                added: 0,
                removed: 0,
                patch: String::new(),
                binary: false,
                truncated: false,
            },
            GitDiffFile {
                path: "assets/logo.png".into(),
                old_path: None,
                status: GitFileStatus::Added,
                added: 0,
                removed: 0,
                patch: String::new(),
                binary: true,
                truncated: true,
            },
        ],
        truncated: true,
    };

    let resp_json =
        serde_json::to_value(Response::GitDiff(diff.clone())).expect("serialize Response::GitDiff");
    let inner = assert_variant(&resp_json, "GitDiff", "Response::GitDiff");
    assert_keys(inner, &["root", "branch", "files", "truncated"], "GitDiff");
    assert_eq!(inner["root"].as_str(), Some("/repo"));
    assert_eq!(inner["branch"].as_str(), Some("main"));
    assert_eq!(inner["truncated"].as_bool(), Some(true));

    let files = inner["files"].as_array().expect("files array");
    assert_eq!(files.len(), 3);
    for (idx, f) in files.iter().enumerate() {
        assert_keys(
            f,
            &[
                "path",
                "old_path",
                "status",
                "added",
                "removed",
                "patch",
                "binary",
                "truncated",
            ],
            &format!("GitDiffFile[{idx}]"),
        );
    }

    assert_eq!(files[0]["status"].as_str(), Some("modified"));
    assert!(files[0]["old_path"].is_null());
    assert_eq!(files[0]["binary"].as_bool(), Some(false));
    assert_eq!(files[0]["truncated"].as_bool(), Some(false));

    assert_eq!(files[1]["status"].as_str(), Some("renamed"));
    assert_eq!(files[1]["old_path"].as_str(), Some("src/old_name.rs"));

    assert_eq!(files[2]["status"].as_str(), Some("added"));
    assert_eq!(files[2]["binary"].as_bool(), Some(true));
    assert_eq!(files[2]["truncated"].as_bool(), Some(true));

    assert_eq!(json_roundtrip(&diff), diff);
    assert_eq!(postcard_roundtrip(&diff), diff);

    let msg = ServerMessage::Response {
        id: 22,
        result: Ok(Response::GitDiff(diff.clone())),
    };
    let back: ServerMessage = postcard_roundtrip(&msg);
    assert!(matches!(
        back,
        ServerMessage::Response {
            id: 22,
            result: Ok(Response::GitDiff(ref d))
        } if d == &diff
    ));
}

#[test]
fn pane_info_activity_agent_state_and_metadata_wire_contract() {
    for (status, expected) in [
        (AgentStatus::Working, "Working"),
        (AgentStatus::Idle, "Idle"),
        (AgentStatus::NeedsInput, "NeedsInput"),
        (AgentStatus::Done, "Done"),
        (AgentStatus::Error, "Error"),
    ] {
        let v = serde_json::to_value(status).expect("serialize AgentStatus");
        assert_eq!(v.as_str(), Some(expected), "{status:?}");
        assert_eq!(json_roundtrip(&status), status);
    }

    for (state, expected) in [
        (ProgressState::Normal, "normal"),
        (ProgressState::Error, "error"),
        (ProgressState::Indeterminate, "indeterminate"),
        (ProgressState::Paused, "paused"),
    ] {
        let v = serde_json::to_value(state).expect("serialize ProgressState");
        assert_eq!(v.as_str(), Some(expected), "{state:?}");
        assert_eq!(json_roundtrip(&state), state);
    }

    let agent = AgentState {
        updated_at_ms: Some(1_700_000_000_500),
        status_since_ms: Some(1_700_000_000_100),
        name: "Claude Code".into(),
        kind: "claude".into(),
        status: AgentStatus::NeedsInput,
        session_id: Some("sess-1".into()),
        message: Some("Allow command?".into()),
        turn_ms: Some(1250),
        turns: 3,
        hooked: true,
        topic: Some("Fix tests".into()),
        permission: Some(9),
    };

    let agent_json = serde_json::to_value(&agent).expect("serialize AgentState");
    assert_keys(
        &agent_json,
        &[
            "name",
            "kind",
            "status",
            "session_id",
            "message",
            "turn_ms",
            "turns",
            "hooked",
            "topic",
            "permission",
        ],
        "AgentState",
    );
    assert!(agent_json.get("updated_at_ms").is_none());
    assert!(agent_json.get("status_since_ms").is_none());
    assert_eq!(agent_json["status"].as_str(), Some("NeedsInput"));
    assert_eq!(agent_json["permission"].as_u64(), Some(9));

    let git_info = GitInfo {
        root: "/repo".into(),
        branch: "main".into(),
        added: 12,
        removed: 3,
    };
    let git_json = serde_json::to_value(&git_info).expect("serialize GitInfo");
    assert_keys(
        &git_json,
        &["root", "branch", "added", "removed"],
        "GitInfo",
    );

    let program = ProgramMatch {
        id: "neovim".into(),
        name: "Neovim".into(),
        icon: "neovim".into(),
        color: Some(0x1e66f5),
        ink: Some(0xffffff),
    };
    let program_json = serde_json::to_value(&program).expect("serialize ProgramMatch");
    assert_keys(
        &program_json,
        &["id", "name", "icon", "color", "ink"],
        "ProgramMatch",
    );

    let progress = Progress {
        state: ProgressState::Normal,
        percent: Some(65),
    };
    let progress_json = serde_json::to_value(progress).expect("serialize Progress");
    assert_keys(&progress_json, &["state", "percent"], "Progress");
    assert_eq!(progress_json["state"].as_str(), Some("normal"));
    assert_eq!(progress_json["percent"].as_u64(), Some(65));

    let info = PaneInfo {
        id: 3,
        title: "studio".into(),
        cwd: Some("/repo".into()),
        pid: Some(4242),
        foreground: Some(ProcessInfo {
            pid: 4243,
            name: "claude".into(),
            argv: vec!["claude".into()],
        }),
        agent: Some(agent.clone()),
        alive: true,
        exit_code: None,
        size: PaneSize {
            cols: 120,
            rows: 40,
            cell_width: 9,
            cell_height: 18,
        },
        password_input: false,
        at_prompt: false,
        last_exit_status: Some(0),
        idle_ms: 250,
        restored: false,
        progress: Some(progress),
        git: Some(git_info),
        programs: vec![
            ProgramRecord {
                id: "build".into(),
                state: ProgramState::Working,
                kind: None,
                progress: Some(50),
                app: Some("cargo".into()),
                title: Some("Build".into()),
                message: Some("Compiling".into()),
                seen: false,
            },
            ProgramRecord {
                id: "deploy".into(),
                state: ProgramState::Blocked,
                kind: Some(thurm_proto::BlockedKind::Permission),
                progress: Some(75),
                app: Some("terraform".into()),
                title: Some("Prod".into()),
                message: Some("Apply?".into()),
                seen: false,
            },
        ],
        program: Some(program),
    };

    let pane_ev_json =
        serde_json::to_value(Event::PaneInfo(info.clone())).expect("serialize Event::PaneInfo");
    let pane_inner = assert_variant(&pane_ev_json, "PaneInfo", "Event::PaneInfo");
    assert_keys(
        pane_inner,
        &[
            "id",
            "title",
            "cwd",
            "pid",
            "foreground",
            "agent",
            "alive",
            "exit_code",
            "size",
            "password_input",
            "at_prompt",
            "last_exit_status",
            "idle_ms",
            "restored",
            "progress",
            "git",
            "programs",
            "program",
        ],
        "PaneInfo",
    );
    assert!(pane_inner["agent"].get("updated_at_ms").is_none());
    assert!(pane_inner["agent"].get("status_since_ms").is_none());

    let activity = PaneActivity::from(info.clone());
    assert_eq!(activity.updated_at_ms, Some(1_700_000_000_500));

    for (outer_val, label) in [
        (
            serde_json::to_value(Event::PaneActivity(activity.clone()))
                .expect("Event::PaneActivity"),
            "Event::PaneActivity",
        ),
        (
            serde_json::to_value(Response::PaneActivity(activity.clone()))
                .expect("Response::PaneActivity"),
            "Response::PaneActivity",
        ),
    ] {
        let act_inner = assert_variant(&outer_val, "PaneActivity", label);
        assert_keys(act_inner, &["info", "updated_at_ms"], label);
        assert_eq!(act_inner["updated_at_ms"].as_u64(), Some(1_700_000_000_500));
        assert!(act_inner["info"]["agent"].get("updated_at_ms").is_none());
        assert!(act_inner["info"]["agent"].get("status_since_ms").is_none());
    }

    // Roundtrip checks: skipped fields stay None after wire decoding.
    let decoded_agent: AgentState = postcard_roundtrip(&agent);
    assert_eq!(decoded_agent.updated_at_ms, None);
    assert_eq!(decoded_agent.status_since_ms, None);
    assert_eq!(decoded_agent.status, AgentStatus::NeedsInput);
    assert_eq!(decoded_agent.permission, Some(9));

    let msg = ServerMessage::Event(Event::PaneActivity(activity));
    let back: ServerMessage = postcard_roundtrip(&msg);
    assert!(matches!(
        back,
        ServerMessage::Event(Event::PaneActivity(ref a))
            if a.info.id == 3 && a.updated_at_ms == Some(1_700_000_000_500)
    ));
}

#[test]
fn client_request_json_envelopes_and_capability_constants_contract() {
    let requests = [
        (
            r#"{"SubscribeAgent":{"pane":9,"limit":50}}"#,
            "SubscribeAgent(with limit)",
        ),
        (
            r#"{"SubscribeAgent":{"pane":9}}"#,
            "SubscribeAgent(default limit)",
        ),
        (r#"{"UnsubscribeAgent":{"pane":9}}"#, "UnsubscribeAgent"),
        (
            r#"{"AgentStreamPage":{"pane":9,"before_seq":40,"limit":25}}"#,
            "AgentStreamPage(paged)",
        ),
        (
            r#"{"AgentStreamPage":{"pane":9,"before_seq":null,"limit":null}}"#,
            "AgentStreamPage(nulls)",
        ),
        (r#"{"GitDiff":{"pane":4}}"#, "GitDiff"),
        (
            r#"{"RegisterPushDevice":{"device":"dev-1","relay":"https://relay.example.com","secret":"00112233445566778899aabbccddeeff","host":"studio","name":"Phone"}}"#,
            "RegisterPushDevice",
        ),
        (
            r#"{"UnregisterPushDevice":{"device":"dev-1"}}"#,
            "UnregisterPushDevice",
        ),
        (
            r#"{"FollowAgent":{"device":"dev-1","pane":3,"token":"ab12cd"}}"#,
            "FollowAgent",
        ),
        (
            r#"{"UnfollowAgent":{"device":"dev-1","pane":3}}"#,
            "UnfollowAgent",
        ),
        (r#"{"GetPendingPrompt":{"pane":7}}"#, "GetPendingPrompt"),
        (
            r#"{"AnswerPermission":{"pane":7,"prompt":42,"allow":true}}"#,
            "AnswerPermission(allow)",
        ),
        (
            r#"{"AnswerPermission":{"pane":7,"prompt":42,"allow":false}}"#,
            "AnswerPermission(deny)",
        ),
    ];

    for (idx, (json, label)) in requests.iter().enumerate() {
        let req: Request = serde_json::from_str(json)
            .unwrap_or_else(|e| panic!("{label}: failed to decode {json}: {e}"));
        let env = Envelope {
            id: idx as u64 + 1,
            request: req,
        };
        let back = postcard_roundtrip(&env);
        assert_eq!(back.id, env.id, "{label}");
        assert_eq!(
            serde_json::to_value(&back.request).unwrap(),
            serde_json::to_value(&env.request).unwrap(),
            "{label}"
        );
    }

    assert!(matches!(
        serde_json::from_str::<Request>(requests[0].0).unwrap(),
        Request::SubscribeAgent {
            pane: 9,
            limit: Some(50)
        }
    ));
    assert!(matches!(
        serde_json::from_str::<Request>(requests[1].0).unwrap(),
        Request::SubscribeAgent {
            pane: 9,
            limit: None
        }
    ));
    assert!(matches!(
        serde_json::from_str::<Request>(requests[2].0).unwrap(),
        Request::UnsubscribeAgent { pane: 9 }
    ));
    assert!(matches!(
        serde_json::from_str::<Request>(requests[3].0).unwrap(),
        Request::AgentStreamPage {
            pane: 9,
            before_seq: Some(40),
            limit: Some(25)
        }
    ));
    assert!(matches!(
        serde_json::from_str::<Request>(requests[5].0).unwrap(),
        Request::GitDiff { pane: 4 }
    ));
    assert!(matches!(
        serde_json::from_str::<Request>(requests[6].0).unwrap(),
        Request::RegisterPushDevice {
            ref device,
            ref relay,
            ref host,
            ref name,
            ..
        } if device == "dev-1" && relay == "https://relay.example.com" && host == "studio" && name == "Phone"
    ));
    assert!(matches!(
        serde_json::from_str::<Request>(requests[7].0).unwrap(),
        Request::UnregisterPushDevice { ref device } if device == "dev-1"
    ));
    assert!(matches!(
        serde_json::from_str::<Request>(requests[8].0).unwrap(),
        Request::FollowAgent {
            ref device,
            pane: 3,
            ref token
        } if device == "dev-1" && token == "ab12cd"
    ));
    assert!(matches!(
        serde_json::from_str::<Request>(requests[9].0).unwrap(),
        Request::UnfollowAgent {
            ref device,
            pane: 3
        } if device == "dev-1"
    ));
    assert!(matches!(
        serde_json::from_str::<Request>(requests[10].0).unwrap(),
        Request::GetPendingPrompt { pane: 7 }
    ));
    assert!(matches!(
        serde_json::from_str::<Request>(requests[11].0).unwrap(),
        Request::AnswerPermission {
            pane: 7,
            prompt: 42,
            allow: true
        }
    ));

    assert_eq!(CAP_AGENT_STREAM, "agent-stream");
    assert_eq!(CAP_DELTA_ATTACH, "delta-attach");
    assert_eq!(CAP_GIT_DIFF, "git-diff");
    assert_eq!(CAP_AGENT_ACTIVITY, "agent-activity");
    assert_eq!(CAP_PENDING_PROMPT, "pending-prompt");
    assert_eq!(CAP_MOBILE, "mobile");

    assert!(CAPABILITIES.contains(&CAP_AGENT_STREAM));
    assert!(CAPABILITIES.contains(&CAP_DELTA_ATTACH));
    assert!(CAPABILITIES.contains(&CAP_GIT_DIFF));
}

#[test]
fn delta_attach_wire_and_json_contract() {
    let req_json = r#"{"SubscribeSince":{"pane":9,"since_seq":123456}}"#;
    let req: Request = serde_json::from_str(req_json).unwrap();
    let env = Envelope { id: 77, request: req };
    let back = postcard_roundtrip(&env);
    assert_eq!(back.id, 77);
    assert!(matches!(
        back.request,
        Request::SubscribeSince {
            pane: 9,
            since_seq: 123456
        }
    ));

    let ev = ServerMessage::Event(Event::AttachDelta {
        pane: 9,
        seq: 123500,
        data: b"missed bytes".to_vec(),
    });
    let ev_back: ServerMessage = postcard_roundtrip(&ev);
    assert!(matches!(
        ev_back,
        ServerMessage::Event(Event::AttachDelta { pane: 9, seq: 123500, ref data })
            if data == b"missed bytes"
    ));

    // Frozen positional indices must remain stable for v18 peers (`codec::encode` prepends a 4-byte length).
    assert_eq!(
        codec::encode(&Event::Attach {
            pane: 1,
            size: PaneSize::default(),
            state: vec![1],
        })
        .unwrap()[4],
        0
    );
    assert_eq!(
        codec::encode(&Event::Output {
            pane: 1,
            data: vec![1],
        })
        .unwrap()[4],
        1
    );
    assert_eq!(
        codec::encode(&Event::Resized {
            pane: 1,
            size: PaneSize::default(),
        })
        .unwrap()[4],
        2
    );
    assert_eq!(
        codec::encode(&Request::Subscribe { pane: 1 }).unwrap()[4],
        13
    );
    assert_eq!(
        codec::encode(&Response::Compressed { data: vec![1] }).unwrap()[4],
        31
    );
    assert_eq!(
        codec::encode(&Event::AttachChunk {
            pane: 1,
            size: PaneSize::default(),
            seq: 0,
            total: 1,
            data: vec![1],
        })
        .unwrap()[4],
        24
    );
    assert_eq!(
        codec::encode(&Request::SubscribeSince {
            pane: 1,
            since_seq: 1
        })
        .unwrap()[4],
        90
    );
    assert_eq!(
        codec::encode(&Event::AttachDelta {
            pane: 1,
            seq: 1,
            data: Vec::new()
        })
        .unwrap()[4],
        25
    );
}

#[test]
fn clip_spool_wire_and_json_contract() {
    assert_eq!(thurm_proto::CAP_CLIP_SPOOL, "clip-spool");
    assert!(thurm_proto::CAPABILITIES.contains(&thurm_proto::CAP_CLIP_SPOOL));
    assert_eq!(thurm_proto::CAP_MOBILE_CLIPBOARD, "mobile-clipboard");
    assert!(!CAPABILITIES.contains(&thurm_proto::CAP_MOBILE_CLIPBOARD));

    let req_json = r#"{"ClipboardReadChunk":{"pane":5,"id":42,"offset":49152,"max_bytes":983040}}"#;
    let req: Request = serde_json::from_str(req_json).unwrap();
    let env = Envelope { id: 88, request: req };
    let back = postcard_roundtrip(&env);
    assert_eq!(back.id, 88);
    assert!(matches!(
        back.request,
        Request::ClipboardReadChunk {
            pane: 5,
            id: 42,
            offset: 49_152,
            max_bytes: 983_040,
        }
    ));

    let resp = ServerMessage::Response {
        id: 88,
        result: Ok(Response::ClipboardChunk {
            data: b"chunk-bytes".to_vec(),
            eof: true,
        }),
    };
    let resp_back: ServerMessage = postcard_roundtrip(&resp);
    assert!(matches!(
        resp_back,
        ServerMessage::Response {
            id: 88,
            result: Ok(Response::ClipboardChunk { ref data, eof: true }),
        } if data == b"chunk-bytes"
    ));

    for ev in [
        Event::ClipboardSpoolReady {
            pane: 5,
            id: 0,
            bytes: 11,
            inline: Some("inline-text".into()),
        },
        Event::ClipboardSpoolReady {
            pane: 5,
            id: 42,
            bytes: 131_072,
            inline: None,
        },
    ] {
        let json = serde_json::to_string(&ev).unwrap();
        let parsed: Event = serde_json::from_str(&json).unwrap();
        let wire: ServerMessage = postcard_roundtrip(&ServerMessage::Event(parsed));
        assert!(matches!(
            (wire, &ev),
            (
                ServerMessage::Event(Event::ClipboardSpoolReady {
                    pane: gp,
                    id: gi,
                    bytes: gb,
                    inline: g_in,
                }),
                Event::ClipboardSpoolReady {
                    pane: ep,
                    id: ei,
                    bytes: eb,
                    inline: e_in,
                },
            ) if (gp, gi, gb, g_in.as_ref()) == (*ep, *ei, *eb, e_in.as_ref())
        ));
    }

    // Frozen 2B/2C indices and new 3B trailing enum indices (`codec::encode` has 4-byte len prefix).
    assert_eq!(
        codec::encode(&Request::SubscribeSince {
            pane: 1,
            since_seq: 1
        })
        .unwrap()[4],
        90
    );
    assert_eq!(
        codec::encode(&Request::ClipboardReadChunk {
            pane: 1,
            id: 1,
            offset: 0,
            max_bytes: 0,
        })
        .unwrap()[4],
        91
    );
    assert_eq!(
        codec::encode(&Response::Compressed { data: vec![1] }).unwrap()[4],
        31
    );
    assert_eq!(
        codec::encode(&Response::ClipboardChunk {
            data: vec![1],
            eof: true,
        })
        .unwrap()[4],
        32
    );
    assert_eq!(
        codec::encode(&Event::AttachChunk {
            pane: 1,
            size: PaneSize::default(),
            seq: 0,
            total: 1,
            data: vec![1],
        })
        .unwrap()[4],
        24
    );
    assert_eq!(
        codec::encode(&Event::AttachDelta {
            pane: 1,
            seq: 1,
            data: Vec::new(),
        })
        .unwrap()[4],
        25
    );
    assert_eq!(
        codec::encode(&Event::ClipboardSpoolReady {
            pane: 1,
            id: 0,
            bytes: 3,
            inline: Some("abc".into()),
        })
        .unwrap()[4],
        26
    );
}

#[test]
fn push_rules_and_start_wire_and_json_contract() {
    assert!(CAPABILITIES.contains(&CAP_PUSH_RULES));
    assert!(CAPABILITIES.contains(&CAP_PUSH_START));

    let raw_custom = r#"{"SetPushRules":{"device":"dev-1","rules":{"enabled":true,"permission":true,"needs_input":true,"done":false,"error":true,"push_to_start":true}}}"#;
    let decoded_custom: Request = serde_json::from_str(raw_custom).unwrap();
    match &decoded_custom {
        Request::SetPushRules { device, rules } => {
            assert_eq!(device, "dev-1");
            assert_eq!(
                *rules,
                PushRules {
                    enabled: true,
                    permission: true,
                    needs_input: true,
                    done: false,
                    error: true,
                    push_to_start: true,
                }
            );
        }
        other => panic!("unexpected decoded request: {other:?}"),
    }

    let raw_partial = r#"{"SetPushRules":{"device":"dev-1","rules":{}}}"#;
    let decoded_partial: Request = serde_json::from_str(raw_partial).unwrap();
    match &decoded_partial {
        Request::SetPushRules { device, rules } => {
            assert_eq!(device, "dev-1");
            assert_eq!(*rules, PushRules::default());
        }
        other => panic!("unexpected partial request: {other:?}"),
    }

    // Frozen index 91 remains ClipboardReadChunk; SetPushRules is 92.
    assert_eq!(
        codec::encode(&Request::ClipboardReadChunk {
            pane: 1,
            id: 1,
            offset: 0,
            max_bytes: 0,
        })
        .unwrap()[4],
        91
    );
    assert_eq!(codec::encode(&decoded_custom).unwrap()[4], 92);

    let env = Envelope {
        id: 89,
        request: decoded_custom,
    };
    let round = postcard_roundtrip(&env);
    assert_eq!(round.id, 89);
    match round.request {
        Request::SetPushRules { device, rules } => {
            assert_eq!(device, "dev-1");
            assert!(!rules.done);
            assert!(rules.push_to_start);
        }
        other => panic!("unexpected roundtrip request: {other:?}"),
    }
}

#[test]
fn layout_sync_and_ui_window_wire_and_json_contract() {
    assert_eq!(thurm_proto::CAP_PASSIVE_UI, "passive-ui");
    assert_eq!(thurm_proto::CAP_UI_WINDOW, "ui-window");
    assert_eq!(thurm_proto::CAP_LAYOUT_SYNC, "layout-sync");
    assert!(!thurm_proto::CAPABILITIES.contains(&thurm_proto::CAP_PASSIVE_UI));
    assert!(thurm_proto::CAPABILITIES.contains(&thurm_proto::CAP_UI_WINDOW));
    assert!(thurm_proto::CAPABILITIES.contains(&thurm_proto::CAP_LAYOUT_SYNC));

    let reqs = [
        r#"{"SetUiWindow":{"open":false}}"#,
        r#""GetLayoutVersioned""#,
        r#"{"SetLayoutIfMatch":{"json":"{\"windows\":[]}","expected_rev":3}}"#,
    ];
    for (i, raw) in reqs.iter().enumerate() {
        let req: Request = serde_json::from_str(raw).unwrap();
        let env = Envelope {
            id: 100 + i as u64,
            request: req,
        };
        let back = postcard_roundtrip(&env);
        assert_eq!(back.id, 100 + i as u64);
    }

    let resps = [
        ServerMessage::Response {
            id: 101,
            result: Ok(Response::LayoutVersioned {
                json: Some(r#"{"windows":[]}"#.into()),
                rev: 4,
            }),
        },
        ServerMessage::Response {
            id: 102,
            result: Ok(Response::LayoutUpdate {
                applied: false,
                rev: 4,
                json: Some(r#"{"windows":[]}"#.into()),
            }),
        },
    ];
    for resp in resps {
        let back: ServerMessage = postcard_roundtrip(&resp);
        assert_eq!(
            serde_json::to_string(&back).unwrap(),
            serde_json::to_string(&resp).unwrap()
        );
    }

    // Frozen v18 indices stay intact; SetPushRules is 92, and layout sync variants occupy 93..=95 / 33..=34.
    assert_eq!(
        codec::encode(&Request::ClipboardReadChunk {
            pane: 1,
            id: 1,
            offset: 0,
            max_bytes: 0,
        })
        .unwrap()[4],
        91
    );
    assert_eq!(
        codec::encode(&Request::SetUiWindow { open: true }).unwrap()[4],
        93
    );
    assert_eq!(codec::encode(&Request::GetLayoutVersioned).unwrap()[4], 94);
    assert_eq!(
        codec::encode(&Request::SetLayoutIfMatch {
            json: "{}".into(),
            expected_rev: 1,
        })
        .unwrap()[4],
        95
    );
    assert_eq!(
        codec::encode(&Response::ClipboardChunk {
            data: vec![1],
            eof: true,
        })
        .unwrap()[4],
        32
    );
    assert_eq!(
        codec::encode(&Response::LayoutVersioned { json: None, rev: 0 }).unwrap()[4],
        33
    );
    assert_eq!(
        codec::encode(&Response::LayoutUpdate {
            applied: true,
            rev: 1,
            json: None,
        })
        .unwrap()[4],
        34
    );
}

#[test]
fn mobile_ext_ui_and_forwards_wire_and_capability_contract() {
    assert_eq!(CAP_MOBILE_EXT_UI, "mobile-ext-ui");
    assert_eq!(CAP_MOBILE_EXT_FORWARDS, "mobile-ext-forwards");
    assert_eq!(CAP_REMOTE_EXT_UI, "remote-ext-ui");
    assert!(!CAPABILITIES.contains(&CAP_MOBILE_EXT_UI));
    assert!(!CAPABILITIES.contains(&CAP_MOBILE_EXT_FORWARDS));
    assert!(!CAPABILITIES.contains(&CAP_REMOTE_EXT_UI));

    let toast = ext::UiRequest::Toast {
        id: 1,
        text: "Saved".into(),
        pane: Some(4),
    };
    let toast_v = serde_json::to_value(&toast).unwrap();
    assert_keys(
        &toast_v,
        &["kind", "id", "text", "pane"],
        "UiRequest::Toast",
    );
    assert_eq!(toast_v["kind"], "toast");
    assert_eq!(json_roundtrip(&toast), toast);

    let pick = ext::UiRequest::Pick {
        id: 2,
        pick: ext::Pick {
            title: "Branch".into(),
            placeholder: "Filter...".into(),
            items: vec![ext::PickItem {
                id: serde_json::json!("main"),
                title: "main".into(),
                detail: "default".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
    };
    let pick_v = serde_json::to_value(&pick).unwrap();
    assert_keys(
        &pick_v,
        &["kind", "id", "title", "placeholder", "items"],
        "UiRequest::Pick",
    );
    assert_eq!(pick_v["kind"], "pick");
    assert_eq!(json_roundtrip(&pick), pick);

    let pick_other = ext::UiRequest::Pick {
        id: 20,
        pick: ext::Pick {
            title: "Open".into(),
            placeholder: "Path or URL".into(),
            allow_other: true,
            items: vec![ext::PickItem {
                id: serde_json::json!("open:/a.pdf"),
                title: "a.pdf".into(),
                detail: "10%".into(),
                search_text: "/a.pdf".into(),
            }],
        },
    };
    let pick_other_v = serde_json::to_value(&pick_other).unwrap();
    assert_keys(
        &pick_other_v,
        &["kind", "id", "title", "placeholder", "items", "allow_other"],
        "UiRequest::Pick(allow_other)",
    );
    assert_eq!(json_roundtrip(&pick_other), pick_other);

    let input = ext::UiRequest::Input {
        id: 3,
        input: ext::Input {
            title: "Name".into(),
            placeholder: "Enter name".into(),
            value: "abc".into(),
        },
    };
    let input_v = serde_json::to_value(&input).unwrap();
    assert_keys(
        &input_v,
        &["kind", "id", "title", "placeholder", "value"],
        "UiRequest::Input",
    );
    assert_eq!(input_v["kind"], "input");
    assert_eq!(json_roundtrip(&input), input);

    let confirm = ext::UiRequest::Confirm {
        id: 4,
        confirm: ext::Confirm {
            title: "Deploy?".into(),
            body: "Proceed".into(),
            ok: "Yes".into(),
            cancel: "No".into(),
        },
    };
    let confirm_v = serde_json::to_value(&confirm).unwrap();
    assert_keys(
        &confirm_v,
        &["kind", "id", "title", "body", "ok", "cancel"],
        "UiRequest::Confirm",
    );
    assert_eq!(confirm_v["kind"], "confirm");
    assert_eq!(json_roundtrip(&confirm), confirm);

    let fwd_open = ext::UiRequest::ForwardOpen {
        id: 5,
        open: ext::ForwardOpen {
            host: "devbox".into(),
            port: 5173,
            browse: true,
        },
    };
    let fwd_open_v = serde_json::to_value(&fwd_open).unwrap();
    assert_keys(
        &fwd_open_v,
        &["kind", "id", "host", "port", "browse"],
        "UiRequest::ForwardOpen",
    );
    assert_eq!(fwd_open_v["kind"], "forward_open");
    assert_eq!(json_roundtrip(&fwd_open), fwd_open);

    let fwd_close = ext::UiRequest::ForwardClose { id: 6, forward: 9 };
    let fwd_close_v = serde_json::to_value(&fwd_close).unwrap();
    assert_keys(
        &fwd_close_v,
        &["kind", "id", "forward"],
        "UiRequest::ForwardClose",
    );
    assert_eq!(fwd_close_v["kind"], "forward_close");
    assert_eq!(json_roundtrip(&fwd_close), fwd_close);

    let cancel_notice = Event::Ext {
        name: ext::notice::UI_CANCEL.into(),
        payload: serde_json::json!({ "id": 5 }).to_string(),
    };
    let cancel_back = postcard_roundtrip(&cancel_notice);
    assert!(matches!(
        cancel_back,
        Event::Ext { ref name, ref payload }
            if name == ext::notice::UI_CANCEL
                && serde_json::from_str::<Value>(payload).unwrap()["id"] == 5
    ));

    let reply = ext::Reply {
        id: 2,
        result: serde_json::json!({ "index": 0, "id": "main" }),
        error: None,
    };
    let reply_v = serde_json::to_value(&reply).unwrap();
    assert_keys(&reply_v, &["id", "result", "error"], "ext::Reply");
    assert_eq!(json_roundtrip(&reply), reply);
}

#[test]
fn git_diff_scopes_wire_and_json_contract() {
    assert_eq!(CAP_GIT_DIFF_SCOPES, "git-diff-scopes");
    assert!(CAPABILITIES.contains(&CAP_GIT_DIFF_SCOPES));

    let reqs = [
        r#"{"GitDiffScoped":{"pane":4,"scope":"working"}}"#,
        r#"{"GitDiffScoped":{"pane":4,"scope":"staged"}}"#,
        r#"{"GitDiffScoped":{"pane":4,"scope":"unstaged"}}"#,
        r#"{"GitDiffScoped":{"pane":4,"scope":{"commit":{"rev":null}}}}"#,
        r#"{"GitDiffScoped":{"pane":4,"scope":{"commit":{"rev":"abc1234"}}}}"#,
        r#"{"GitCommits":{"pane":4,"limit":25}}"#,
    ];
    for (i, raw) in reqs.iter().enumerate() {
        let req: Request = serde_json::from_str(raw).unwrap();
        let env = Envelope {
            id: 200 + i as u64,
            request: req,
        };
        let back = postcard_roundtrip(&env);
        assert_eq!(back.id, 200 + i as u64);
        assert_eq!(serde_json::to_string(&back.request).unwrap(), *raw);
    }

    let commits_resp = ServerMessage::Response {
        id: 205,
        result: Ok(Response::GitCommits(vec![GitCommitInfo {
            oid: "0123456789abcdef0123456789abcdef01234567".into(),
            short_oid: "0123456".into(),
            summary: "feat: scope diff".into(),
            author: "Dev".into(),
            timestamp: 1_700_000_000,
        }])),
    };
    let val = serde_json::to_value(&commits_resp).unwrap();
    let arr = val
        .get("Response")
        .and_then(|r| r.get("result"))
        .and_then(|r| r.get("Ok"))
        .and_then(|ok| ok.get("GitCommits"))
        .and_then(Value::as_array)
        .expect("GitCommits array");
    assert_eq!(arr.len(), 1);
    assert_keys(
        &arr[0],
        &["oid", "short_oid", "summary", "author", "timestamp"],
        "GitCommitInfo",
    );
    let back: ServerMessage = postcard_roundtrip(&commits_resp);
    assert_eq!(
        serde_json::to_string(&back).unwrap(),
        serde_json::to_string(&commits_resp).unwrap()
    );

    // Frozen v18 indices stay intact; new variants append at 96..=97 / 35.
    assert_eq!(
        codec::encode(&Request::SetLayoutIfMatch {
            json: "{}".into(),
            expected_rev: 1,
        })
        .unwrap()[4],
        95
    );
    assert_eq!(
        codec::encode(&Request::GitDiffScoped {
            pane: 1,
            scope: GitDiffScope::Staged,
        })
        .unwrap()[4],
        96
    );
    assert_eq!(
        codec::encode(&Request::GitCommits {
            pane: 1,
            limit: None,
        })
        .unwrap()[4],
        97
    );
    assert_eq!(
        codec::encode(&Response::LayoutUpdate {
            applied: true,
            rev: 1,
            json: None,
        })
        .unwrap()[4],
        34
    );
    assert_eq!(
        codec::encode(&Response::GitCommits(Vec::new())).unwrap()[4],
        35
    );
}

#[test]
fn pane_titles_wire_and_json_contract() {
    assert_eq!(CAP_PANE_TITLES, "pane-titles");
    assert!(!CAPABILITIES.contains(&CAP_PANE_TITLES));

    let info = PaneInfo {
        id: 7,
        title: "Fix login bug".into(),
        cwd: Some("/Users/dev/app".into()),
        alive: true,
        agent: Some(AgentState {
            updated_at_ms: Some(1_700_000_000_123),
            status_since_ms: None,
            name: "Claude Code".into(),
            kind: "claude".into(),
            status: AgentStatus::Working,
            session_id: None,
            message: None,
            turn_ms: None,
            turns: 1,
            hooked: true,
            permission: None,
            topic: Some("Fix login bug".into()),
        }),
        ..Default::default()
    };
    let pt = PaneTitles::from_info(info, Some("zsh ~/src/app".into()));

    let ev_val = serde_json::to_value(Event::PaneTitles(pt.clone())).unwrap();
    let ev_inner = assert_variant(&ev_val, "PaneTitles", "Event::PaneTitles");
    assert_keys(
        ev_inner,
        &["info", "updated_at_ms", "shell_title"],
        "PaneTitles",
    );

    let resp_val = serde_json::to_value(Response::PaneTitles(pt.clone())).unwrap();
    let resp_inner = assert_variant(&resp_val, "PaneTitles", "Response::PaneTitles");
    assert_keys(
        resp_inner,
        &["info", "updated_at_ms", "shell_title"],
        "Response::PaneTitles",
    );

    let list_val = serde_json::to_value(Response::PanesWithTitles(vec![pt.clone()])).unwrap();
    let list_arr = assert_variant(&list_val, "PanesWithTitles", "Response::PanesWithTitles")
        .as_array()
        .expect("array");
    assert_eq!(list_arr.len(), 1);
    assert_keys(
        &list_arr[0],
        &["info", "updated_at_ms", "shell_title"],
        "Response::PanesWithTitles[0]",
    );

    let msg = ServerMessage::Event(Event::PaneTitles(pt.clone()));
    let back: ServerMessage = postcard_roundtrip(&msg);
    assert_eq!(
        serde_json::to_string(&back).unwrap(),
        serde_json::to_string(&msg).unwrap()
    );

    // Frozen v18 indices stay intact; new variants append at Response 36..=37 / Event 27.
    assert_eq!(
        codec::encode(&Response::GitCommits(Vec::new())).unwrap()[4],
        35
    );
    assert_eq!(
        codec::encode(&Response::PaneTitles(pt.clone())).unwrap()[4],
        36
    );
    assert_eq!(
        codec::encode(&Response::PanesWithTitles(vec![pt.clone()])).unwrap()[4],
        37
    );
    assert_eq!(
        codec::encode(&Event::ClipboardSpoolReady {
            pane: 1,
            id: 0,
            bytes: 1,
            inline: Some("a".into()),
        })
        .unwrap()[4],
        26
    );
    assert_eq!(
        codec::encode(&Event::PaneTitles(pt)).unwrap()[4],
        27
    );
}

#[test]
fn permission_actions_and_interrupt_wire_and_json_contract() {
    assert_eq!(CAP_PERMISSION_ACTIONS, "permission-actions");
    assert_eq!(CAP_AGENT_INTERRUPT, "agent-interrupt");
    assert!(CAPABILITIES.contains(&CAP_PERMISSION_ACTIONS));
    assert!(CAPABILITIES.contains(&CAP_AGENT_INTERRUPT));

    let reqs = [
        r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":"AllowOnce"}}"#,
        r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":"AllowForSession"}}"#,
        r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":"Deny"}}"#,
        r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":{"DenyWithReason":{"reason":"use ripgrep"}}}}"#,
        r#"{"InterruptAgent":{"pane":7}}"#,
    ];
    for (i, raw) in reqs.iter().enumerate() {
        let req: Request = serde_json::from_str(raw).unwrap();
        let env = Envelope {
            id: 300 + i as u64,
            request: req,
        };
        let back = postcard_roundtrip(&env);
        assert_eq!(back.id, 300 + i as u64);
        assert_eq!(serde_json::to_string(&back.request).unwrap(), *raw);
    }

    // Frozen v18 indices stay intact; new variants append at Request 98..=99.
    assert_eq!(
        codec::encode(&Request::GitCommits {
            pane: 1,
            limit: None,
        })
        .unwrap()[4],
        97
    );
    assert_eq!(
        codec::encode(&Request::AnswerPermissionWith {
            pane: 1,
            prompt: 1,
            action: PermissionAction::AllowForSession,
        })
        .unwrap()[4],
        98
    );
    assert_eq!(
        codec::encode(&Request::InterruptAgent { pane: 1 }).unwrap()[4],
        99
    );
}

#[test]
fn idempotency_and_event_dropped_wire_and_json_contract() {
    use thurm_proto::{CAP_IDEMPOTENCY, CreatePane, TodoListKey};

    assert_eq!(CAP_IDEMPOTENCY, "idempotency");
    assert!(CAPABILITIES.contains(&CAP_IDEMPOTENCY));

    let req = Request::CreatePaneIdempotent {
        pane: CreatePane {
            cwd: Some("/tmp".into()),
            hold: true,
            ..Default::default()
        },
        idempotency_key: Some("ios-req-1".into()),
    };
    let req_val = serde_json::to_value(&req).unwrap();
    let req_inner = assert_variant(&req_val, "CreatePaneIdempotent", "Request::CreatePaneIdempotent");
    assert_keys(req_inner, &["pane", "idempotency_key"], "CreatePaneIdempotent");
    assert_eq!(req_inner["idempotency_key"].as_str(), Some("ios-req-1"));

    let back_req = postcard_roundtrip(&Envelope {
        id: 500,
        request: req.clone(),
    });
    assert_eq!(
        serde_json::to_string(&back_req.request).unwrap(),
        serde_json::to_string(&req).unwrap()
    );

    let ev = Event::EventDropped { count: 42 };
    let ev_val = serde_json::to_value(&ev).unwrap();
    let ev_inner = assert_variant(&ev_val, "EventDropped", "Event::EventDropped");
    assert_keys(ev_inner, &["count"], "EventDropped");
    assert_eq!(ev_inner["count"].as_u64(), Some(42));
    let back_ev = postcard_roundtrip(&ServerMessage::Event(ev));
    assert!(matches!(
        back_ev,
        ServerMessage::Event(Event::EventDropped { count: 42 })
    ));

    // Frozen v18 indices stay intact; new variants append at Request 105 and Event 29.
    assert_eq!(
        codec::encode(&Request::TodoClear {
            list: TodoListKey::Pane(1),
        })
        .unwrap()[4],
        104
    );
    assert_eq!(codec::encode(&req).unwrap()[4], 105);
    assert_eq!(
        codec::encode(&Event::TodoChanged {
            list: TodoListKey::Pane(1),
            state: None,
        })
        .unwrap()[4],
        28
    );
    assert_eq!(
        codec::encode(&Event::EventDropped { count: 1 }).unwrap()[4],
        29
    );
}

#[test]
fn undo_close_wire_and_json_contract() {
    use thurm_proto::{CAP_UNDO_CLOSE, CreatePane, PaneInfo, TodoList, TodoListKey};

    assert_eq!(CAP_UNDO_CLOSE, "undo_close");
    assert!(CAPABILITIES.contains(&CAP_UNDO_CLOSE));

    let req_single = Request::ClosePaneUndoable {
        pane: 7,
        undoable_for_secs: 60,
    };
    let req_single_val = serde_json::to_value(&req_single).unwrap();
    let req_single_inner =
        assert_variant(&req_single_val, "ClosePaneUndoable", "Request::ClosePaneUndoable");
    assert_keys(
        req_single_inner,
        &["pane", "undoable_for_secs"],
        "ClosePaneUndoable",
    );

    let req_group = Request::ClosePanesUndoable {
        panes: vec![7, 8],
        undoable_for_secs: 120,
    };
    let req_group_val = serde_json::to_value(&req_group).unwrap();
    let req_group_inner =
        assert_variant(&req_group_val, "ClosePanesUndoable", "Request::ClosePanesUndoable");
    assert_keys(
        req_group_inner,
        &["panes", "undoable_for_secs"],
        "ClosePanesUndoable",
    );

    let req_undo = Request::UndoClose;
    assert_eq!(serde_json::to_value(&req_undo).unwrap(), serde_json::json!("UndoClose"));

    let resp = Response::UndoRestored {
        panes: vec![PaneInfo {
            id: 7,
            title: "zsh".into(),
            alive: true,
            ..Default::default()
        }],
    };
    let resp_val = serde_json::to_value(&resp).unwrap();
    let resp_inner = assert_variant(&resp_val, "UndoRestored", "Response::UndoRestored");
    assert_keys(resp_inner, &["panes"], "UndoRestored");

    let back_resp = postcard_roundtrip(&ServerMessage::Response {
        id: 1,
        result: Ok(resp.clone()),
    });
    assert_eq!(
        serde_json::to_string(&back_resp).unwrap(),
        serde_json::to_string(&ServerMessage::Response {
            id: 1,
            result: Ok(resp.clone()),
        })
        .unwrap()
    );

    // Frozen v18 indices stay intact; new Request variants append at 106, 107, 108,
    // and Response::TodoMutated (40) -> Response::UndoRestored (41).
    assert_eq!(
        codec::encode(&Request::CreatePaneIdempotent {
            pane: CreatePane::default(),
            idempotency_key: None,
        })
        .unwrap()[4],
        105
    );
    assert_eq!(codec::encode(&req_single).unwrap()[4], 106);
    assert_eq!(codec::encode(&req_group).unwrap()[4], 107);
    assert_eq!(codec::encode(&req_undo).unwrap()[4], 108);
    assert_eq!(
        codec::encode(&Response::TodoMutated {
            list: TodoList {
                list: TodoListKey::Pane(1),
                ..Default::default()
            },
            added_id: None,
        })
        .unwrap()[4],
        40
    );
    assert_eq!(codec::encode(&resp).unwrap()[4], 41);
}

#[test]
fn program_resume_v2_wire_and_json_contract() {
    use thurm_proto::{
        CAP_PROGRAM_RESUME_V2, PaneResumeRecords, PaneResumeRecordsV2, ResumeRecordInfo,
        ResumeRecordInfoV2,
    };

    assert_eq!(CAP_PROGRAM_RESUME_V2, "program-resume-v2");
    assert!(CAPABILITIES.contains(&CAP_PROGRAM_RESUME_V2));

    let v1_rec = ResumeRecordInfo {
        pid: 42,
        process_name: "claude".into(),
        argv: vec!["claude".into(), "--resume".into(), "sess-1".into()],
        cwd: Some("/tmp".into()),
        cwd_from_report: false,
        first_process: false,
        reported_at: 1_700_000_000,
        chosen: true,
        trusted: true,
        rule: Some("claude".into()),
        untrusted_reason: None,
    };
    let v1_resp = Response::ResumeRecords(vec![PaneResumeRecords {
        pane: 1,
        records: vec![v1_rec.clone()],
    }]);
    let v1_json = serde_json::to_value(&v1_resp).unwrap();
    let v1_arr = assert_variant(&v1_json, "ResumeRecords", "Response::ResumeRecords")
        .as_array()
        .unwrap();
    assert_keys(&v1_arr[0], &["pane", "records"], "PaneResumeRecords");
    assert_keys(
        &v1_arr[0]["records"][0],
        &[
            "pid",
            "process_name",
            "argv",
            "cwd",
            "cwd_from_report",
            "first_process",
            "reported_at",
            "chosen",
            "trusted",
            "rule",
            "untrusted_reason",
        ],
        "ResumeRecordInfo",
    );

    let v2_rec = ResumeRecordInfoV2 {
        pid: v1_rec.pid,
        process_name: v1_rec.process_name.clone(),
        argv: v1_rec.argv.clone(),
        cwd: v1_rec.cwd.clone(),
        cwd_from_report: v1_rec.cwd_from_report,
        first_process: v1_rec.first_process,
        reported_at: v1_rec.reported_at,
        chosen: v1_rec.chosen,
        trusted: v1_rec.trusted,
        rule: v1_rec.rule.clone(),
        untrusted_reason: v1_rec.untrusted_reason.clone(),
        detected: true,
        env_keys: vec!["VIRTUAL_ENV".into()],
    };
    let v2_resp = Response::ResumeRecordsV2(vec![PaneResumeRecordsV2 {
        pane: 1,
        records: vec![v2_rec],
    }]);
    let v2_json = serde_json::to_value(&v2_resp).unwrap();
    let v2_arr = assert_variant(&v2_json, "ResumeRecordsV2", "Response::ResumeRecordsV2")
        .as_array()
        .unwrap();
    assert_keys(&v2_arr[0], &["pane", "records"], "PaneResumeRecordsV2");
    assert_keys(
        &v2_arr[0]["records"][0],
        &[
            "pid",
            "process_name",
            "argv",
            "cwd",
            "cwd_from_report",
            "first_process",
            "reported_at",
            "chosen",
            "trusted",
            "rule",
            "untrusted_reason",
            "detected",
            "env_keys",
        ],
        "ResumeRecordInfoV2",
    );

    let req_v2 = Request::ResumeRecordsV2 { pane: Some(1) };
    let back_req = postcard_roundtrip(&Envelope {
        id: 77,
        request: req_v2.clone(),
    });
    assert_eq!(
        serde_json::to_string(&back_req.request).unwrap(),
        serde_json::to_string(&req_v2).unwrap()
    );
    let back_resp = postcard_roundtrip(&ServerMessage::Response {
        id: 77,
        result: Ok(v2_resp.clone()),
    });
    assert_eq!(
        serde_json::to_string(&back_resp).unwrap(),
        serde_json::to_string(&ServerMessage::Response {
            id: 77,
            result: Ok(v2_resp),
        })
        .unwrap()
    );

    // Frozen postcard indices: Request appends after UndoClose (108) -> ResumeRecordsV2 (109),
    // and Response appends after UndoRestored (41) -> ResumeRecordsV2 (42).
    assert_eq!(codec::encode(&Request::UndoClose).unwrap()[4], 108);
    assert_eq!(codec::encode(&req_v2).unwrap()[4], 109);
    assert_eq!(codec::encode(&v1_resp).unwrap()[4], 28);
    assert_eq!(
        codec::encode(&Response::ResumeRecordsV2(Vec::new())).unwrap()[4],
        42
    );
}

#[test]
fn agent_media_v2_wire_contract_and_frozen_indices() {
    assert_eq!(CAP_AGENT_MEDIA, "agent-media");
    assert!(CAPABILITIES.contains(&CAP_AGENT_MEDIA));

    let inline_ref = AgentMediaRef::Inline {
        id: "a".repeat(64),
        mime: "image/png".into(),
        width: Some(100),
        height: Some(200),
        byte_len: 4096,
        alt: Some("shot".into()),
    };
    let path_ref = AgentMediaRef::Path {
        id: "b".repeat(64),
        path: "/repo/assets/diagram.webp".into(),
        cwd: Some("/repo".into()),
        mime: Some("image/webp".into()),
        alt: None,
    };

    let item_v2 = AgentItemV2 {
        seq: 7,
        timestamp_ms: Some(1_700_000_000_000),
        kind: AgentItemKind::User {
            text: "Inspect".into(),
        },
        attachments: vec![inline_ref, path_ref],
    };
    let item_json = serde_json::to_value(&item_v2).unwrap();
    assert_keys(
        &item_json,
        &["seq", "timestamp_ms", "kind", "attachments"],
        "AgentItemV2",
    );

    let snap_v2 = AgentStreamV2Snapshot {
        pane: 5,
        supported: true,
        agent_kind: Some("claude".into()),
        session_id: Some("sess-1".into()),
        items: vec![item_v2.clone()],
        has_more: true,
        total_items: 12,
    };
    let delta_v2 = AgentStreamV2Delta {
        pane: 5,
        supported: true,
        agent_kind: Some("claude".into()),
        session_id: Some("sess-1".into()),
        reset: false,
        items: vec![item_v2],
        has_more: false,
        total_items: 12,
    };
    let chunk = AgentMediaChunk {
        mime: "image/png".into(),
        data: vec![0x89, 0x50, 0x4e, 0x47],
        total_bytes: 4,
        eof: true,
    };

    for (req, expected_idx) in [
        (
            Request::SubscribeAgentV2 {
                pane: 5,
                limit: Some(50),
            },
            110u8,
        ),
        (
            Request::AgentStreamPageV2 {
                pane: 5,
                before_seq: Some(40),
                limit: Some(20),
            },
            111u8,
        ),
        (
            Request::ReadAgentMedia {
                pane: 5,
                id: "a".repeat(64),
                offset: 0,
                max_bytes: 131_072,
            },
            112u8,
        ),
    ] {
        assert_eq!(codec::encode(&req).unwrap()[4], expected_idx);
        let back = postcard_roundtrip(&Envelope { id: 1, request: req.clone() });
        assert_eq!(
            serde_json::to_value(&back.request).unwrap(),
            serde_json::to_value(&req).unwrap()
        );
    }

    for (resp, expected_idx) in [
        (Response::AgentStreamV2(snap_v2), 43u8),
        (Response::AgentMediaChunk(chunk), 44u8),
    ] {
        assert_eq!(codec::encode(&resp).unwrap()[4], expected_idx);
        let back = postcard_roundtrip(&ServerMessage::Response {
            id: 2,
            result: Ok(resp.clone()),
        });
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&ServerMessage::Response {
                id: 2,
                result: Ok(resp),
            })
            .unwrap()
        );
    }

    let ev = ServerMessage::Event(Event::AgentStreamV2(delta_v2));
    let back_ev = postcard_roundtrip(&ev);
    assert_eq!(
        serde_json::to_value(&back_ev).unwrap(),
        serde_json::to_value(&ev).unwrap()
    );
}

#[test]
fn plugin_widget_capabilities_and_ext_wire_contract() {
    use thurm_proto::CAP_WIDGET_ACTIONS;
    use thurm_proto::ext::{
        BadgeInfo, BadgeTarget, BadgeTone, ButtonStyle, ListItem, PanelActionInvoke,
        PanelActionNotice, PanelInfo, ProgressStyle, TextStyle, WidgetClear, WidgetNode,
        WidgetsChangedKind, WidgetsChangedNotice, WidgetsListParams, WidgetsSnapshot, method,
        notice,
    };

    assert_eq!(CAP_WIDGET_ACTIONS, "widget-actions");
    assert!(!CAPABILITIES.contains(&CAP_WIDGET_ACTIONS));

    assert_eq!(method::UI_BADGE_SET, "ui.badge.set");
    assert_eq!(method::UI_BADGE_CLEAR, "ui.badge.clear");
    assert_eq!(method::UI_PANEL_SET, "ui.panel.set");
    assert_eq!(method::UI_PANEL_CLEAR, "ui.panel.clear");
    assert_eq!(method::UI_WIDGETS_LIST, "ui.widgets.list");
    assert_eq!(method::UI_PANEL_ACTION, "ui.panel.action");
    assert_eq!(notice::UI_WIDGETS_CHANGED, "ui.widgets_changed");
    assert_eq!(notice::UI_PANEL_ACTION, "ui.panel.action");

    assert!(!ext::method_blocks(method::UI_BADGE_SET));
    assert!(!ext::method_blocks(method::UI_BADGE_CLEAR));
    assert!(!ext::method_blocks(method::UI_PANEL_SET));
    assert!(!ext::method_blocks(method::UI_PANEL_CLEAR));
    assert!(!ext::method_blocks(method::UI_WIDGETS_LIST));
    assert!(ext::method_blocks(method::UI_PANEL_ACTION));

    let snap = WidgetsSnapshot {
        badges: vec![BadgeInfo {
            plugin: "plugin:demo".into(),
            id: "b1".into(),
            pane: Some(4),
            text: "ok".into(),
            icon: Some("checkmark".into()),
            tone: BadgeTone::Success,
            tooltip: Some("passing".into()),
            target: BadgeTarget::Both,
            order: 1,
            updated_seq: 10,
        }],
        panels: vec![PanelInfo {
            plugin: "plugin:demo".into(),
            id: "p1".into(),
            pane: None,
            title: "Demo".into(),
            icon: None,
            order: 0,
            nodes: vec![
                WidgetNode::Progress {
                    value: 1.0,
                    max: 2.0,
                    label: Some("Step".into()),
                    sublabel: None,
                    style: ProgressStyle::Bar,
                    tone: BadgeTone::Accent,
                },
                WidgetNode::List {
                    title: Some("Items".into()),
                    items: vec![ListItem {
                        id: Some("i1".into()),
                        title: "One".into(),
                        subtitle: None,
                        badge: Some("new".into()),
                        icon: None,
                        tone: BadgeTone::Warning,
                    }],
                    empty_text: None,
                },
                WidgetNode::Text {
                    text: "body".into(),
                    tone: BadgeTone::Neutral,
                    style: TextStyle::Body,
                    multiline: false,
                },
                WidgetNode::Button {
                    id: "btn".into(),
                    label: "Click".into(),
                    icon: None,
                    style: ButtonStyle::Primary,
                    disabled: false,
                    action: Some("demo.go".into()),
                    args: Some(serde_json::json!({"x": 1})),
                },
            ],
            updated_seq: 10,
        }],
        seq: 10,
    };
    let snap_val = serde_json::to_value(&snap).unwrap();
    assert_keys(&snap_val, &["badges", "panels", "seq"], "WidgetsSnapshot");
    assert_eq!(json_roundtrip(&snap), snap);

    let invoke = PanelActionInvoke {
        plugin: "plugin:demo".into(),
        panel_id: "p1".into(),
        button_id: "btn".into(),
        pane: Some(4),
    };
    let invoke_val = serde_json::to_value(&invoke).unwrap();
    assert_keys(
        &invoke_val,
        &["plugin", "panel_id", "button_id", "pane"],
        "PanelActionInvoke",
    );
    assert_eq!(json_roundtrip(&invoke), invoke);

    let changed = WidgetsChangedNotice {
        kind: WidgetsChangedKind::All,
        seq: 11,
        pane: Some(4),
        plugin: Some("plugin:demo".into()),
    };
    assert_eq!(json_roundtrip(&changed), changed);

    let action_notice = PanelActionNotice {
        plugin: "plugin:demo".into(),
        panel_id: "p1".into(),
        button_id: "btn".into(),
        pane: None,
        source: "thurm-web".into(),
    };
    assert_eq!(json_roundtrip(&action_notice), action_notice);

    let clear = WidgetClear {
        id: None,
        pane: Some(4),
        all: true,
    };
    assert_eq!(json_roundtrip(&clear), clear);

    let list_params = WidgetsListParams { pane: Some(4) };
    assert_eq!(json_roundtrip(&list_params), list_params);
}

#[test]
fn tailnet_discovery_and_host_book_wire_contracts_and_p256_canonical_vectors() {
    use base64::Engine;
    use p256::ecdsa::signature::{Signer, Verifier};
    use p256::ecdsa::{Signature, SigningKey, VerifyingKey};

    assert_eq!(PROTOCOL_VERSION, 18);
    assert_eq!(MIN_COMPATIBLE_PROTOCOL, 18);
    assert!(CAPABILITIES.contains(&CAP_TAILNET_DISCOVER));
    assert!(CAPABILITIES.contains(&CAP_HOST_BOOK_SYNC));

    // Principal postcard wire compatibility (must keep existing layout; is_owner stays off-wire).
    let principal = Principal {
        kind: PrincipalKind::Tailscale,
        display: "alice@example.ts.net".into(),
        uid: None,
        via: Some("node".into()),
        ..Default::default()
    };
    let whoami = Response::Whoami(principal.clone());
    let whoami_back = postcard_roundtrip(&whoami);
    assert_eq!(
        serde_json::to_value(&whoami_back).unwrap(),
        serde_json::to_value(&whoami).unwrap()
    );

    // Ingress preamble owner propagation (true, false, omitted -> fail-closed false).
    let read_preamble = |json: &str| {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(json.len() as u32).to_le_bytes());
        buf.extend_from_slice(json.as_bytes());
        let mut cur = std::io::Cursor::new(buf);
        tailnet::read_ingress_with_owner(&mut cur).unwrap()
    };
    let (p_true, owner_true) =
        read_preamble(r#"{"kind":"tailscale","display":"me","via":"node","is_owner":true}"#);
    assert_eq!(p_true.kind, PrincipalKind::Tailscale);
    assert!(owner_true);
    let (_, owner_false) =
        read_preamble(r#"{"kind":"tailscale","display":"peer","via":"node","is_owner":false}"#);
    assert!(!owner_false);
    let (_, owner_omitted) =
        read_preamble(r#"{"kind":"tailscale","display":"legacy","via":"node"}"#);
    assert!(!owner_omitted);

    // P-256 canonical signing & verification cross-repo contract (raw 64B (r||s) + 65B 0x04||x||y SEC1).
    let mut seed = [0u8; 32];
    seed[31] = 11;
    let signing = SigningKey::from_slice(&seed).unwrap();
    let sec1 = signing.verifying_key().to_sec1_point(false);
    assert_eq!(sec1.as_bytes().len(), 65);
    assert_eq!(sec1.as_bytes()[0], 0x04);
    let pubkey_b64 = base64::engine::general_purpose::STANDARD.encode(sec1.as_bytes());

    let record = SyncedHostRecord {
        id: "rec-1".into(),
        name: "prod".into(),
        ssh_host: Some("prod.example.ts.net".into()),
        ssh_port: Some(2222),
        ssh_user: Some("deploy".into()),
        ssh_target: Some("deploy@prod.example.ts.net".into()),
        ssh_socket: None,
        ssh_host_keys: vec!["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockKey".into()],
        tailnet_url: Some("wss://prod.example.ts.net/v1/connect".into()),
        plain_urls: vec!["ws://100.64.0.10:7297/v1/connect".into()],
        daemon_id: Some("daemon-abc".into()),
        icon: Some("server".into()),
        forward_links: true,
        enabled: true,
        rev: 3,
        updated_at_ms: 1_700_000_000_000,
        writer_id: "local".into(),
        deleted: false,
    };

    let mut book = SignedHostBook {
        book_id: "book-1".into(),
        revision: 3,
        updated_at_ms: 1_700_000_000_000,
        signing_pubkey: pubkey_b64.clone(),
        signature: String::new(),
        records: vec![record.clone()],
    };
    let book_canonical = canonical_host_book_bytes(&book).unwrap();
    assert!(book_canonical.starts_with(b"thurm-host-book-v1\n"));
    let book_sig: Signature = signing.sign(&book_canonical);
    assert_eq!(book_sig.to_bytes().len(), 64);
    book.signature = base64::engine::general_purpose::STANDARD.encode(book_sig.to_bytes());
    let decoded_vk = VerifyingKey::from_sec1_bytes(
        &base64::engine::general_purpose::STANDARD
            .decode(&book.signing_pubkey)
            .unwrap(),
    )
    .unwrap();
    let decoded_sig = Signature::from_slice(
        &base64::engine::general_purpose::STANDARD
            .decode(&book.signature)
            .unwrap(),
    )
    .unwrap();
    decoded_vk.verify(&book_canonical, &decoded_sig).unwrap();

    let mut patch = HostBookPatch {
        book_id: "book-1".into(),
        writer_pubkey: pubkey_b64.clone(),
        base_revision: 3,
        records: vec![record],
        signature: String::new(),
    };
    let patch_canonical = canonical_host_book_patch_bytes(&patch).unwrap();
    assert!(patch_canonical.starts_with(b"thurm-host-book-write-v1\n"));
    let patch_sig: Signature = signing.sign(&patch_canonical);
    patch.signature = base64::engine::general_purpose::STANDARD.encode(patch_sig.to_bytes());

    let writer = TrustedWriter {
        label: "iPhone 16".into(),
        pubkey: pubkey_b64,
        added_at_ms: 1_700_000_000_000,
    };
    let discovered = vec![DiscoveredPeer {
        name: "prod".into(),
        dns_name: "prod.example.ts.net".into(),
        addrs: vec!["100.64.0.10".into()],
        online: true,
        status: PeerProbeStatus::Ready,
        url: Some("wss://prod.example.ts.net/v1/connect".into()),
        via: Some("node".into()),
        protocol: Some(18),
        build: Some("0.2.0".into()),
        daemon_id: Some("daemon-abc".into()),
        already_saved: true,
        detail: None,
    }];

    for (req, expected_idx) in [
        (
            Request::TailnetDiscover(TailnetDiscoverOptions {
                include_non_thurm: false,
                include_offline: false,
                include_plain: false,
                timeout_ms: Some(2500),
            }),
            116u8,
        ),
        (Request::HostBookGet, 117u8),
        (Request::HostBookSyncPush(patch), 118u8),
        (Request::HostBookTrustWriter { writer }, 119u8),
        (
            Request::HostBookUntrustWriter {
                pubkey: "BAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==".into(),
            },
            120u8,
        ),
        (Request::HostBookListWriters, 121u8),
    ] {
        assert_eq!(codec::encode(&req).unwrap()[4], expected_idx);
        let back = postcard_roundtrip(&Envelope { id: 9, request: req.clone() });
        assert_eq!(
            serde_json::to_value(&back.request).unwrap(),
            serde_json::to_value(&req).unwrap()
        );
    }

    for (resp, expected_idx) in [
        (Response::TailnetDiscovered(discovered), 47u8),
        (Response::HostBook(book.clone()), 48u8),
        (
            Response::HostBookWriters(vec![HostBookWriterInfo {
                name: "iPhone 16".into(),
                pubkey: "Btest==".into(),
                added_at_ms: 4242,
            }]),
            49u8,
        ),
    ] {
        assert_eq!(codec::encode(&resp).unwrap()[4], expected_idx);
        let back = postcard_roundtrip(&ServerMessage::Response {
            id: 9,
            result: Ok(resp.clone()),
        });
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&ServerMessage::Response {
                id: 9,
                result: Ok(resp),
            })
            .unwrap()
        );
    }

    let ev = ServerMessage::Event(Event::HostBookUpdated(book));
    let back_ev = postcard_roundtrip(&ev);
    assert_eq!(
        serde_json::to_value(&back_ev).unwrap(),
        serde_json::to_value(&ev).unwrap()
    );
}

#[test]
fn replay_export_wire_and_capability_contract() {
    use thurm_proto::{CAP_REPLAY, ReplayCast};

    assert_eq!(CAP_REPLAY, "replay");
    assert!(CAPABILITIES.contains(&CAP_REPLAY));

    let raw_req = r#"{"ExportReplay":{"pane":42}}"#;
    let req: Request = serde_json::from_str(raw_req).unwrap();
    assert!(matches!(req, Request::ExportReplay { pane: 42 }));
    let back_req = postcard_roundtrip(&Envelope {
        id: 700,
        request: req.clone(),
    });
    assert_eq!(back_req.id, 700);
    assert_eq!(serde_json::to_string(&back_req.request).unwrap(), raw_req);

    let cast = ReplayCast {
        pane: 42,
        cast: "{\"version\":2,\"width\":80,\"height\":24,\"timestamp\":1700000000,\"env\":{\"TERM\":\"xterm-256color\"}}\n[0.1,\"o\",\"hello\\r\\n\"]\n".into(),
        truncated: true,
    };
    let resp = Response::ReplayCast(cast.clone());
    let resp_json = serde_json::to_value(&resp).unwrap();
    let inner = assert_variant(&resp_json, "ReplayCast", "Response::ReplayCast");
    assert_keys(inner, &["pane", "cast", "truncated"], "ReplayCast");
    assert_eq!(inner["pane"].as_u64(), Some(42));
    assert_eq!(inner["truncated"].as_bool(), Some(true));

    let msg = ServerMessage::Response {
        id: 700,
        result: Ok(resp.clone()),
    };
    let back_msg = postcard_roundtrip(&msg);
    assert_eq!(
        serde_json::to_string(&back_msg).unwrap(),
        serde_json::to_string(&msg).unwrap()
    );

    // Frozen postcard indices: Request appends after HostBookListWriters (121) -> NvimOpen (124) -> ExportReplay (125),
    // and Response appends after HostBookWriters (49) -> ReplayCast (50).
    assert_eq!(codec::encode(&Request::HostBookListWriters).unwrap()[4], 121);
    assert_eq!(
        codec::encode(&Request::NvimOpen {
            pane: 1,
            path: "a".into(),
            line: None,
            dir: thurm_proto::SplitDir::Right,
            cwd: None,
        })
        .unwrap()[4],
        124
    );
    assert_eq!(codec::encode(&req).unwrap()[4], 125);
    assert_eq!(
        codec::encode(&Response::HostBookWriters(Vec::new())).unwrap()[4],
        49
    );
    assert_eq!(codec::encode(&resp).unwrap()[4], 50);
}

#[test]
fn share_presence_and_ingress_preamble_wire_contracts_and_frozen_indices() {
    assert_eq!(PROTOCOL_VERSION, 18);
    assert_eq!(MIN_COMPATIBLE_PROTOCOL, 18);
    assert_eq!(CAP_SHARE, "share");
    assert_eq!(CAP_PRESENCE, "presence");
    assert!(CAPABILITIES.contains(&CAP_SHARE));
    assert!(CAPABILITIES.contains(&CAP_PRESENCE));

    assert_eq!(MIN_SHARE_TTL_SECS, 10);
    assert_eq!(DEFAULT_SHARE_TTL_SECS, 1800);
    assert_eq!(MAX_SHARE_TTL_SECS, 86_400);
    assert_eq!(MAX_ACTIVE_SHARES, 64);
    assert_eq!(MAX_PEERS_PER_SHARE, 16);
    assert_eq!(MAX_PRESENCE_PER_PANE, 32);
    assert_eq!(MAX_SHARE_LABEL_BYTES, 128);
    assert_eq!(MAX_CONTROL_REASON_BYTES, 160);
    assert_eq!(SHARE_ID_LEN, 22);
    assert_eq!(SHARE_SECRET_LEN, 43);

    let share_id = "AbCdEf0123456789_-abcd".to_owned();
    let secret = "0123456789abcdefghijklmnopqrstuvwxyz_-ABCDE".to_owned();
    assert!(validate_share_id(&share_id).is_ok());
    assert!(validate_share_secret(&secret).is_ok());
    assert_eq!(validate_share_ttl(1800).unwrap(), 1800);
    assert_eq!(validate_share_label("  Pair  ").unwrap(), "Pair");
    assert_eq!(
        validate_control_reason("  let me\nrun tests ").unwrap(),
        "let me run tests"
    );
    assert!(ct_eq_32(&[7u8; 32], &[7u8; 32]));
    assert!(!ct_eq_32(&[7u8; 32], &[8u8; 32]));

    // Principal postcard stability + IngressPreamble share_id / is_owner fail-closed semantics.
    let principal = Principal {
        kind: PrincipalKind::Tailscale,
        display: "guest@example.ts.net".into(),
        uid: None,
        user_id: Some(77),
        login_name: Some("guest@example.ts.net".into()),
        node: Some("guestbook".into()),
        tags: vec![],
        remote_addr: Some("100.64.0.99:4321".into()),
        via: Some("node".into()),
    };
    let whoami = Response::Whoami(principal.clone());
    let whoami_back = postcard_roundtrip(&whoami);
    assert_eq!(
        serde_json::to_value(&whoami_back).unwrap(),
        serde_json::to_value(&whoami).unwrap()
    );

    let preamble = IngressPreamble {
        principal: principal.clone(),
        share_id: Some(share_id.clone()),
    };
    let mut wire = Vec::new();
    tailnet::write_ingress_with_share(&mut wire, &preamble).unwrap();
    let magic = u32::from_le_bytes(wire[..4].try_into().unwrap());
    assert_eq!(magic, tailnet::INGRESS_MAGIC);
    let (decoded_preamble, decoded_owner) =
        tailnet::read_ingress_with_share(&mut &wire[4..]).unwrap();
    assert_eq!(decoded_preamble, preamble);
    assert!(!decoded_owner);
    assert_eq!(
        tailnet::read_ingress(&mut &wire[4..]).unwrap(),
        principal
    );

    // Even when a gateway JSON preamble carries is_owner: true alongside share_id, is_owner fails closed.
    let owner_plus_share = format!(
        r#"{{"kind":"peer","uid":0,"display":"owner","is_owner":true,"share_id":"{share_id}","via":"node"}}"#
    );
    let mut frame = (owner_plus_share.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(owner_plus_share.as_bytes());
    let (spoof_preamble, spoof_owner) =
        tailnet::read_ingress_with_share(&mut &frame[..]).unwrap();
    assert!(!spoof_owner);
    assert_eq!(spoof_preamble.principal.kind, PrincipalKind::Tailscale);
    assert_eq!(spoof_preamble.principal.uid, None);
    assert_eq!(spoof_preamble.share_id.as_deref(), Some(share_id.as_str()));

    // Frozen boundary indices before Share / Presence variants.
    assert_eq!(codec::encode(&Request::ExportReplay { pane: 1 }).unwrap()[4], 125);
    assert_eq!(
        codec::encode(&Response::ReplayCast(thurm_proto::ReplayCast {
            pane: 1,
            cast: String::new(),
            truncated: false,
        }))
        .unwrap()[4],
        50
    );
    assert_eq!(
        codec::encode(&Event::NvimOpen {
            pane: 1,
            path: "a".into(),
            line: None,
            dir: thurm_proto::SplitDir::Right,
            cwd: None,
        })
        .unwrap()[4],
        35
    );

    // ShareScope / ShareMode JSON shapes.
    assert_eq!(
        serde_json::to_value(ShareScope::Pane(7)).unwrap(),
        serde_json::json!({ "pane": 7 })
    );
    assert_eq!(
        serde_json::to_value(ShareScope::Workspace(3)).unwrap(),
        serde_json::json!({ "workspace": 3 })
    );
    assert_eq!(
        serde_json::to_value(ShareMode::ReadOnly).unwrap(),
        serde_json::json!("read_only")
    );
    assert_eq!(
        serde_json::to_value(ShareMode::Interactive).unwrap(),
        serde_json::json!("interactive")
    );

    let ctrl_req = ShareControlRequest {
        request_id: 42,
        share_id: share_id.clone(),
        peer_id: 9,
        peer_display: "guest@example.ts.net".into(),
        peer_node: Some("guestbook".into()),
        reason: Some("run cargo test".into()),
        scope: ShareScope::Workspace(3),
        requested_at_ms: 1_700_000_000_000,
    };
    assert_keys(
        &serde_json::to_value(&ctrl_req).unwrap(),
        &[
            "request_id",
            "share_id",
            "peer_id",
            "peer_display",
            "peer_node",
            "reason",
            "scope",
            "requested_at_ms",
        ],
        "ShareControlRequest",
    );

    let share_info = ShareInfo {
        id: share_id.clone(),
        scope: ShareScope::Pane(7),
        mode: ShareMode::ReadOnly,
        label: Some("pair".into()),
        created_at_ms: 1_700_000_000_000,
        expires_at_ms: 1_700_001_800_000,
        peer_count: 1,
        pending_control_requests: vec![ctrl_req.clone()],
    };
    assert_keys(
        &serde_json::to_value(&share_info).unwrap(),
        &[
            "id",
            "scope",
            "mode",
            "label",
            "created_at_ms",
            "expires_at_ms",
            "peer_count",
            "pending_control_requests",
        ],
        "ShareInfo",
    );

    let session_state = ShareSessionState {
        is_share: true,
        share_id: Some(share_id.clone()),
        peer_id: 9,
        scope: Some(ShareScope::Pane(7)),
        interactive: false,
        can_edit_layout: false,
        expires_at_ms: Some(1_700_001_800_000),
        control_requested: true,
    };
    assert_keys(
        &serde_json::to_value(&session_state).unwrap(),
        &[
            "is_share",
            "share_id",
            "peer_id",
            "scope",
            "interactive",
            "can_edit_layout",
            "expires_at_ms",
            "control_requested",
        ],
        "ShareSessionState",
    );

    let peer_presence = PeerPresence {
        peer_id: 9,
        label: "guest@example.ts.net".into(),
        color_index: 2,
        interactive: false,
        is_share: true,
        col: Some(12),
        row: Some(4),
    };
    assert_keys(
        &serde_json::to_value(&peer_presence).unwrap(),
        &[
            "peer_id",
            "label",
            "color_index",
            "interactive",
            "is_share",
            "col",
            "row",
        ],
        "PeerPresence",
    );

    // Request indices 126..=133.
    for (req, expected_idx) in [
        (
            Request::CreateShare {
                scope: ShareScope::Pane(7),
                mode: ShareMode::ReadOnly,
                ttl_secs: DEFAULT_SHARE_TTL_SECS,
                label: Some("pair".into()),
            },
            126u8,
        ),
        (Request::ListShares, 127u8),
        (
            Request::RevokeShare {
                share_id: Some(share_id.clone()),
            },
            128u8,
        ),
        (
            Request::AuthenticateShare {
                share_id: share_id.clone(),
                secret: secret.clone(),
            },
            129u8,
        ),
        (
            Request::RequestShareControl {
                reason: Some("run tests".into()),
            },
            130u8,
        ),
        (
            Request::AnswerShareControl {
                request_id: 42,
                allow: true,
            },
            131u8,
        ),
        (Request::ShareStatus, 132u8),
        (
            Request::UpdatePresence {
                pane: 7,
                col: Some(12),
                row: Some(4),
            },
            133u8,
        ),
    ] {
        assert_eq!(codec::encode(&req).unwrap()[4], expected_idx);
        let back = postcard_roundtrip(&Envelope {
            id: 55,
            request: req.clone(),
        });
        assert_eq!(
            serde_json::to_value(&back.request).unwrap(),
            serde_json::to_value(&req).unwrap()
        );
    }

    // Response indices 51..=53.
    for (resp, expected_idx) in [
        (
            Response::ShareCreated {
                share: share_info.clone(),
                secret,
            },
            51u8,
        ),
        (Response::Shares(vec![share_info]), 52u8),
        (Response::ShareSession(session_state), 53u8),
    ] {
        assert_eq!(codec::encode(&resp).unwrap()[4], expected_idx);
        let back = postcard_roundtrip(&ServerMessage::Response {
            id: 55,
            result: Ok(resp.clone()),
        });
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&ServerMessage::Response {
                id: 55,
                result: Ok(resp),
            })
            .unwrap()
        );
    }

    // Event indices 36..=39.
    for (ev, expected_idx) in [
        (Event::ShareControlRequested(ctrl_req), 36u8),
        (
            Event::ShareControlUpdated {
                share_id: share_id.clone(),
                peer_id: 9,
                interactive: true,
                approved_by_host: true,
            },
            37u8,
        ),
        (
            Event::ShareRevoked {
                share_id,
                reason: "revoked by host".into(),
            },
            38u8,
        ),
        (
            Event::PanePresence {
                pane: 7,
                peers: vec![peer_presence],
            },
            39u8,
        ),
    ] {
        assert_eq!(codec::encode(&ev).unwrap()[4], expected_idx);
        let msg = ServerMessage::Event(ev);
        let back = postcard_roundtrip(&msg);
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&msg).unwrap()
        );
    }
}
