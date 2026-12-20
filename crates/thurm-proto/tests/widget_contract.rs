//! Cross-repo wire JSON & bounds contract for declarative plugin badges, inspector panels,
//! and action invocations (`widget_contract.json`). macOS, iOS, and Web tests read the same file.

use serde_json::Value;
use thurm_proto::ext::{
    validate_badge_spec, validate_block_event_params, validate_block_key_params,
    validate_block_open_params, validate_block_render_params, validate_block_state_save_params,
    validate_block_type_def, validate_panel_action_invoke, validate_panel_spec, BadgeSpec,
    BadgeTarget, BadgeTone, BlockEventKind, BlockEventParams, BlockInfo, BlockKeyParams,
    BlockOpenParams, BlockRenderParams, BlockStateSaveParams, BlockTypeDef, ButtonStyle,
    PanelActionInvoke, PanelActionNotice, PanelSpec, ProgressStyle, StatItem, TabItem,
    TableAlign, TableColumn, TableRow, TextStyle,
    WidgetNode, WidgetsChangedKind, WidgetsChangedNotice, WidgetsSnapshot, BLOCK_MAX_ARGS_BYTES,
    BLOCK_MAX_DOCK_NODES, BLOCK_MAX_FILE_BYTES, BLOCK_MAX_NODES, BLOCK_MAX_OPEN_PER_PLUGIN,
    BLOCK_MAX_OPEN_TOTAL, BLOCK_MAX_RENDER_JSON_BYTES, BLOCK_MAX_SAVED_STATE_BYTES,
    BLOCK_MAX_TYPES_PER_PLUGIN,
    WIDGET_MAX_ACTION_ARGS_BYTES, WIDGET_MAX_BADGES_PER_PANE, WIDGET_MAX_BADGES_PER_PLUGIN,
    WIDGET_MAX_BADGES_TOTAL, WIDGET_MAX_CODE_BYTES, WIDGET_MAX_DEPTH, WIDGET_MAX_DIFF_BYTES,
    WIDGET_MAX_GLOBAL_BADGES, WIDGET_MAX_GLOBAL_PANELS, WIDGET_MAX_ICON_BYTES, WIDGET_MAX_ID_BYTES,
    WIDGET_MAX_INPUT_BYTES, WIDGET_MAX_LANG_BYTES, WIDGET_MAX_LIST_ITEMS, WIDGET_MAX_MARKDOWN_BYTES,
    WIDGET_MAX_NODES_PER_PANEL, WIDGET_MAX_PANELS_PER_PANE, WIDGET_MAX_PANELS_PER_PLUGIN,
    WIDGET_MAX_PANELS_TOTAL, WIDGET_MAX_PANEL_JSON_BYTES, WIDGET_MAX_SHORT_TEXT_BYTES,
    WIDGET_MAX_STATS, WIDGET_MAX_TABLE_COLUMNS, WIDGET_MAX_TABLE_ROWS, WIDGET_MAX_TABS,
    WIDGET_MAX_TITLE_BYTES, WIDGET_RATE_BURST, WIDGET_RATE_PER_SEC,
};

fn contract() -> Value {
    serde_json::from_str(include_str!("widget_contract.json")).unwrap()
}

#[test]
fn snapshot_and_all_widget_nodes_decode_and_roundtrip() {
    let fixture = contract();
    let snap: WidgetsSnapshot = serde_json::from_value(fixture["snapshot"].clone()).unwrap();
    assert_eq!(snap.seq, 42);
    assert_eq!(snap.badges.len(), 3);
    assert_eq!(snap.panels.len(), 2);

    // Check defaulted optional fields on second badge and second panel.
    assert_eq!(snap.badges[0].tone, BadgeTone::Accent);
    assert_eq!(snap.badges[0].target, BadgeTarget::Both);
    assert_eq!(snap.badges[1].pane, None);
    assert_eq!(snap.badges[1].icon, None);
    assert_eq!(snap.badges[1].tooltip, None);
    assert_eq!(snap.badges[1].tone, BadgeTone::Warning);
    assert_eq!(snap.badges[1].target, BadgeTarget::Header);
    assert_eq!(snap.badges[2].target, BadgeTarget::Sidebar);

    let full_panel = &snap.panels[0];
    assert_eq!(full_panel.pane, Some(4));
    assert_eq!(full_panel.nodes.len(), 7);

    // Progress without explicit `max` defaults to 1.0, Text without `multiline` defaults to false.
    match &full_panel.nodes[0] {
        WidgetNode::Section { title, children } => {
            assert_eq!(title.as_deref(), Some("Overview"));
            match &children[0] {
                WidgetNode::Row { children } => {
                    assert_eq!(
                        children[0],
                        WidgetNode::Progress {
                            value: 0.75,
                            max: 1.0,
                            label: Some("Todos".into()),
                            sublabel: Some("3/4 done".into()),
                            style: ProgressStyle::Ring,
                            tone: BadgeTone::Success,
                        }
                    );
                    assert_eq!(
                        children[1],
                        WidgetNode::Text {
                            text: "Active branch healthy".into(),
                            tone: BadgeTone::Neutral,
                            style: TextStyle::Caption,
                            multiline: false,
                        }
                    );
                }
                other => panic!("expected Row, got {other:?}"),
            }
        }
        other => panic!("expected Section, got {other:?}"),
    }

    // List item optional fields default cleanly.
    match &full_panel.nodes[5] {
        WidgetNode::List {
            title,
            items,
            empty_text,
        } => {
            assert_eq!(title.as_deref(), Some("Recent Items"));
            assert_eq!(empty_text.as_deref(), Some("No items"));
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].id.as_deref(), Some("item-1"));
            assert_eq!(items[1].id, None);
            assert_eq!(items[1].subtitle, None);
            assert_eq!(items[1].badge, None);
            assert_eq!(items[1].icon, None);
            assert_eq!(items[1].tone, BadgeTone::Neutral);
        }
        other => panic!("expected List, got {other:?}"),
    }

    // Buttons roundtrip styles, actions, args, and disabled flag.
    match &full_panel.nodes[6] {
        WidgetNode::Row { children } => {
            assert_eq!(children.len(), 3);
            assert!(matches!(
                &children[0],
                WidgetNode::Button {
                    id,
                    style: ButtonStyle::Primary,
                    disabled: false,
                    action: Some(act),
                    args: Some(_),
                    ..
                } if id == "add-todo" && act == "todo.add"
            ));
            assert!(matches!(
                &children[1],
                WidgetNode::Button {
                    id,
                    style: ButtonStyle::Secondary,
                    disabled: false,
                    action: None,
                    args: None,
                    ..
                } if id == "refresh"
            ));
            assert!(matches!(
                &children[2],
                WidgetNode::Button {
                    id,
                    style: ButtonStyle::Destructive,
                    disabled: true,
                    ..
                } if id == "reset"
            ));
        }
        other => panic!("expected Row of buttons, got {other:?}"),
    }

    let min_panel = &snap.panels[1];
    assert_eq!(min_panel.pane, None);
    assert_eq!(min_panel.icon, None);
    assert_eq!(min_panel.order, 0);
    assert_eq!(min_panel.updated_seq, 0);
    assert!(min_panel.nodes.is_empty());

    // All snapshot badges and panels validate cleanly as Specs.
    for b in &snap.badges {
        let spec = BadgeSpec {
            id: b.id.clone(),
            pane: b.pane,
            text: b.text.clone(),
            icon: b.icon.clone(),
            tone: b.tone,
            tooltip: b.tooltip.clone(),
            target: b.target,
            order: b.order,
        };
        validate_badge_spec(&spec).unwrap();
    }
    for p in &snap.panels {
        let spec = PanelSpec {
            id: p.id.clone(),
            pane: p.pane,
            title: p.title.clone(),
            icon: p.icon.clone(),
            order: p.order,
            nodes: p.nodes.clone(),
        };
        validate_panel_spec(&spec).unwrap();
    }

    // JSON roundtrip preserves exact value equality.
    let reencoded = serde_json::to_value(&snap).unwrap();
    let redecoded: WidgetsSnapshot = serde_json::from_value(reencoded).unwrap();
    assert_eq!(redecoded, snap);
}

#[test]
fn forward_compat_unknown_nodes_and_fields_decode_without_error() {
    let fixture = contract();
    let snap: WidgetsSnapshot = serde_json::from_value(fixture["forward_compat"].clone()).unwrap();
    assert_eq!(snap.seq, 99);
    assert_eq!(snap.badges.len(), 1);
    assert_eq!(snap.badges[0].tone, BadgeTone::Neutral);
    assert_eq!(snap.badges[0].target, BadgeTarget::Both);
    assert_eq!(snap.panels.len(), 1);
    assert_eq!(snap.panels[0].nodes.len(), 2);
    assert_eq!(snap.panels[0].nodes[0], WidgetNode::Unknown);
    assert_eq!(
        snap.panels[0].nodes[1],
        WidgetNode::Text {
            text: "known sibling".into(),
            tone: BadgeTone::Neutral,
            style: TextStyle::Body,
            multiline: false,
        }
    );
}

#[test]
fn action_and_notice_contracts_decode() {
    let fixture = contract();

    let invoke: PanelActionInvoke =
        serde_json::from_value(fixture["action_invoke"].clone()).unwrap();
    validate_panel_action_invoke(&invoke).unwrap();
    assert_eq!(invoke.plugin, "plugin:workspace-pulse");
    assert_eq!(invoke.panel_id, "pulse");
    assert_eq!(invoke.button_id, "add-todo");
    assert_eq!(invoke.pane, Some(4));

    let changed: WidgetsChangedNotice =
        serde_json::from_value(fixture["notice_widgets_changed"].clone()).unwrap();
    assert_eq!(changed.kind, WidgetsChangedKind::All);
    assert_eq!(changed.seq, 42);
    assert_eq!(changed.pane, Some(4));
    assert_eq!(changed.plugin.as_deref(), Some("plugin:workspace-pulse"));

    let action_notice: PanelActionNotice =
        serde_json::from_value(fixture["notice_panel_action"].clone()).unwrap();
    assert_eq!(action_notice.plugin, "plugin:workspace-pulse");
    assert_eq!(action_notice.panel_id, "pulse");
    assert_eq!(action_notice.button_id, "refresh");
    assert_eq!(action_notice.pane, Some(4));
    assert_eq!(action_notice.source, "Thurm.app");
}

#[test]
fn bounds_and_invalid_specs_match_rust_constants_and_validators() {
    let fixture = contract();
    let b = &fixture["bounds"];
    assert_eq!(b["max_id_bytes"].as_u64(), Some(WIDGET_MAX_ID_BYTES as u64));
    assert_eq!(
        b["max_title_bytes"].as_u64(),
        Some(WIDGET_MAX_TITLE_BYTES as u64)
    );
    assert_eq!(
        b["max_short_text_bytes"].as_u64(),
        Some(WIDGET_MAX_SHORT_TEXT_BYTES as u64)
    );
    assert_eq!(
        b["max_markdown_bytes"].as_u64(),
        Some(WIDGET_MAX_MARKDOWN_BYTES as u64)
    );
    assert_eq!(
        b["max_icon_bytes"].as_u64(),
        Some(WIDGET_MAX_ICON_BYTES as u64)
    );
    assert_eq!(
        b["max_panel_json_bytes"].as_u64(),
        Some(WIDGET_MAX_PANEL_JSON_BYTES as u64)
    );
    assert_eq!(
        b["max_action_args_bytes"].as_u64(),
        Some(WIDGET_MAX_ACTION_ARGS_BYTES as u64)
    );
    assert_eq!(
        b["max_badges_per_plugin"].as_u64(),
        Some(WIDGET_MAX_BADGES_PER_PLUGIN as u64)
    );
    assert_eq!(
        b["max_badges_per_pane"].as_u64(),
        Some(WIDGET_MAX_BADGES_PER_PANE as u64)
    );
    assert_eq!(
        b["max_global_badges"].as_u64(),
        Some(WIDGET_MAX_GLOBAL_BADGES as u64)
    );
    assert_eq!(
        b["max_badges_total"].as_u64(),
        Some(WIDGET_MAX_BADGES_TOTAL as u64)
    );
    assert_eq!(
        b["max_panels_per_plugin"].as_u64(),
        Some(WIDGET_MAX_PANELS_PER_PLUGIN as u64)
    );
    assert_eq!(
        b["max_panels_per_pane"].as_u64(),
        Some(WIDGET_MAX_PANELS_PER_PANE as u64)
    );
    assert_eq!(
        b["max_global_panels"].as_u64(),
        Some(WIDGET_MAX_GLOBAL_PANELS as u64)
    );
    assert_eq!(
        b["max_panels_total"].as_u64(),
        Some(WIDGET_MAX_PANELS_TOTAL as u64)
    );
    assert_eq!(
        b["max_nodes_per_panel"].as_u64(),
        Some(WIDGET_MAX_NODES_PER_PANEL as u64)
    );
    assert_eq!(b["max_depth"].as_u64(), Some(WIDGET_MAX_DEPTH as u64));
    assert_eq!(
        b["max_list_items"].as_u64(),
        Some(WIDGET_MAX_LIST_ITEMS as u64)
    );
    assert_eq!(b["rate_burst"].as_u64(), Some(WIDGET_RATE_BURST as u64));
    assert_eq!(b["rate_per_sec"].as_u64(), Some(WIDGET_RATE_PER_SEC as u64));

    for entry in fixture["invalid_badges"].as_array().unwrap() {
        let case = entry["case"].as_str().unwrap();
        let spec: BadgeSpec = serde_json::from_value(entry["spec"].clone()).unwrap();
        assert!(
            validate_badge_spec(&spec).is_err(),
            "invalid_badges case {case} should fail validation"
        );
    }

    for entry in fixture["invalid_panels"].as_array().unwrap() {
        let case = entry["case"].as_str().unwrap();
        let spec: PanelSpec = serde_json::from_value(entry["spec"].clone()).unwrap();
        assert!(
            validate_panel_spec(&spec).is_err(),
            "invalid_panels case {case} should fail validation"
        );
    }
}

#[test]
fn extended_nodes_and_blocks_match_contract() {
    let fixture = contract();
    let eb = &fixture["extended_bounds"];
    assert_eq!(eb["max_table_columns"].as_u64(), Some(WIDGET_MAX_TABLE_COLUMNS as u64));
    assert_eq!(eb["max_table_rows"].as_u64(), Some(WIDGET_MAX_TABLE_ROWS as u64));
    assert_eq!(eb["max_code_bytes"].as_u64(), Some(WIDGET_MAX_CODE_BYTES as u64));
    assert_eq!(eb["max_diff_bytes"].as_u64(), Some(WIDGET_MAX_DIFF_BYTES as u64));
    assert_eq!(eb["max_tabs"].as_u64(), Some(WIDGET_MAX_TABS as u64));
    assert_eq!(eb["max_stats"].as_u64(), Some(WIDGET_MAX_STATS as u64));
    assert_eq!(eb["max_input_bytes"].as_u64(), Some(WIDGET_MAX_INPUT_BYTES as u64));
    assert_eq!(eb["max_lang_bytes"].as_u64(), Some(WIDGET_MAX_LANG_BYTES as u64));
    assert_eq!(
        eb["block_max_types_per_plugin"].as_u64(),
        Some(BLOCK_MAX_TYPES_PER_PLUGIN as u64)
    );
    assert_eq!(
        eb["block_max_open_per_plugin"].as_u64(),
        Some(BLOCK_MAX_OPEN_PER_PLUGIN as u64)
    );
    assert_eq!(
        eb["block_max_open_total"].as_u64(),
        Some(BLOCK_MAX_OPEN_TOTAL as u64)
    );
    assert_eq!(
        eb["block_max_render_json_bytes"].as_u64(),
        Some(BLOCK_MAX_RENDER_JSON_BYTES as u64)
    );
    assert_eq!(
        eb["block_max_saved_state_bytes"].as_u64(),
        Some(BLOCK_MAX_SAVED_STATE_BYTES as u64)
    );
    assert_eq!(
        eb["block_max_args_bytes"].as_u64(),
        Some(BLOCK_MAX_ARGS_BYTES as u64)
    );
    assert_eq!(eb["block_max_nodes"].as_u64(), Some(BLOCK_MAX_NODES as u64));
    assert_eq!(
        eb["block_max_dock_nodes"].as_u64(),
        Some(BLOCK_MAX_DOCK_NODES as u64)
    );

    let nodes: Vec<WidgetNode> =
        serde_json::from_value(fixture["extended_nodes"].clone()).unwrap();
    assert_eq!(nodes.len(), 7);
    assert!(matches!(
        &nodes[0],
        WidgetNode::Tabs { id, tabs, active }
            if id == "view-tabs"
                && active.as_deref() == Some("overview")
                && tabs.len() == 2
                && tabs[0].icon.as_deref() == Some("waveform.path.ecg")
                && tabs[1].badge.as_deref() == Some("3")
    ));
    assert!(matches!(
        &nodes[1],
        WidgetNode::Stats { items }
            if items.len() == 2
                && items[0].delta.as_deref() == Some("+1")
                && items[0].tone == BadgeTone::Accent
                && items[0].icon.as_deref() == Some("git-pull-request")
                && items[1].tone == BadgeTone::Success
    ));
    assert!(matches!(
        &nodes[2],
        WidgetNode::Badge { text, tone: BadgeTone::Success, icon }
            if text == "CI green" && icon.as_deref() == Some("checkmark.circle")
    ));
    assert!(matches!(
        &nodes[3],
        WidgetNode::Input { id, value, placeholder, submit_label }
            if id == "filter-input"
                && value == "status:open"
                && placeholder.as_deref() == Some("Filter issues...")
                && submit_label.as_deref() == Some("Apply")
    ));
    assert!(matches!(
        &nodes[4],
        WidgetNode::Table {
            id,
            columns,
            rows,
            empty_text,
            selectable: true,
            selected_row,
        } if id.as_deref() == Some("items-table")
            && empty_text.as_deref() == Some("No rows")
            && selected_row.as_deref() == Some("row-1")
            && columns.len() == 3
            && columns[0].width_weight == Some(2.0)
            && columns[1].align == TableAlign::Center
            && columns[2].align == TableAlign::Right
            && rows.len() == 2
            && rows[0].id.as_deref() == Some("row-1")
            && rows[0].cells == vec!["api", "healthy", "12"]
            && rows[0].tone == BadgeTone::Success
            && rows[1].id.as_deref() == Some("row-2")
            && rows[1].cells == vec!["worker", "degraded", "3"]
            && rows[1].tone == BadgeTone::Warning
    ));
    assert!(matches!(
        &nodes[5],
        WidgetNode::Code { lang, start_line: Some(10), text }
            if lang.as_deref() == Some("rust") && text.contains("println!")
    ));
    assert!(matches!(
        &nodes[6],
        WidgetNode::Diff { path, text }
            if path.as_deref() == Some("src/main.rs") && text.contains("@@ -1,2 +1,2 @@")
    ));
    let round_tripped: Vec<WidgetNode> =
        serde_json::from_value(serde_json::to_value(&nodes).unwrap()).unwrap();
    assert_eq!(round_tripped, nodes);

    // Full-pane blocks accept all extended controls; inspector panels reject interactive controls
    // that have no event route (tabs, input, selectable table).
    validate_block_render_params(&BlockRenderParams {
        id: "ext".into(),
        nodes: nodes.clone(),
        ..Default::default()
    })
    .unwrap();
    let spec = PanelSpec {
        id: "ext".into(),
        title: "Extended".into(),
        nodes: nodes.clone(),
        ..Default::default()
    };
    assert!(validate_panel_spec(&spec).is_err());

    // Snapshot file bound must cover all open blocks at max saved state + args + metadata.
    let min_file_bytes = (BLOCK_MAX_OPEN_TOTAL as u64)
        * ((BLOCK_MAX_SAVED_STATE_BYTES + BLOCK_MAX_ARGS_BYTES + 1024) as u64);
    assert!(BLOCK_MAX_FILE_BYTES >= min_file_bytes);

    // BlockStateSaveParams requires an explicit `state` field (null is valid).
    assert!(serde_json::from_str::<BlockStateSaveParams>(r#"{"id":"blk-1"}"#).is_err());
    let null_state: BlockStateSaveParams =
        serde_json::from_str(r#"{"id":"blk-1","state":null}"#).unwrap();
    assert_eq!(null_state.state, Value::Null);

    let block: BlockInfo = serde_json::from_value(fixture["block_sample"].clone()).unwrap();
    assert_eq!(block.id, "blk-1");
    assert_eq!(block.plugin, "plugin:dashboard");
    assert_eq!(block.dock.len(), 1);
    validate_block_render_params(&BlockRenderParams {
        id: block.id.clone(),
        title: Some(block.title.clone()),
        icon: block.icon.clone(),
        nodes: block.nodes.clone(),
        dock: block.dock.clone(),
    })
    .unwrap();

    validate_block_type_def(&BlockTypeDef {
        id: "overview".into(),
        title: "Overview".into(),
        icon: Some("chart.bar".into()),
        description: Some("Dashboard block".into()),
        defer_input: false,
    })
    .unwrap();
    validate_block_open_params(&BlockOpenParams {
        kind: "overview".into(),
        split: Some("right".into()),
        ..Default::default()
    })
    .unwrap();
    validate_block_event_params(&BlockEventParams {
        id: "blk-1".into(),
        kind: BlockEventKind::Tab,
        control_id: Some("view-tabs".into()),
        tab_id: Some("diff".into()),
        ..Default::default()
    })
    .unwrap();
    validate_block_key_params(&BlockKeyParams {
        id: "blk-1".into(),
        key: "Enter".into(),
        modifiers: vec!["shift".into()],
    })
    .unwrap();
    validate_block_state_save_params(&BlockStateSaveParams {
        id: "blk-1".into(),
        state: serde_json::json!({"tab": "diff"}),
    })
    .unwrap();
}

#[test]
fn extended_nodes_and_block_validation_rejects_invalid_cases() {
    // 1. Table: empty columns, duplicate row id, cell overflow, bad width_weight, weight sum overflow.
    let bad_table_empty_cols = PanelSpec {
        id: "t1".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Table {
            id: None,
            columns: vec![],
            rows: vec![],
            empty_text: None,
            selectable: false,
            selected_row: None,
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_table_empty_cols).is_err());

    // Non-selectable table without id is allowed in inspector panels.
    let ok_panel_table = PanelSpec {
        id: "t-ok".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Table {
            id: None,
            columns: vec![TableColumn {
                id: "c1".into(),
                label: "Name".into(),
                align: TableAlign::Left,
                width_weight: Some(1.0),
            }],
            rows: vec![TableRow {
                id: Some("r1".into()),
                cells: vec!["a".into()],
                tone: BadgeTone::Neutral,
            }],
            empty_text: None,
            selectable: false,
            selected_row: None,
        }],
        ..Default::default()
    };
    validate_panel_spec(&ok_panel_table).unwrap();

    // Selectable table without id is rejected in blocks, and selectable tables are rejected in panels.
    let bad_selectable_no_id = BlockRenderParams {
        id: "blk-1".into(),
        nodes: vec![WidgetNode::Table {
            id: None,
            columns: vec![TableColumn {
                id: "c1".into(),
                label: "Name".into(),
                align: TableAlign::Left,
                width_weight: None,
            }],
            rows: vec![],
            empty_text: None,
            selectable: true,
            selected_row: None,
        }],
        ..Default::default()
    };
    assert!(validate_block_render_params(&bad_selectable_no_id).is_err());

    let bad_panel_selectable = PanelSpec {
        id: "t-sel".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Table {
            id: Some("tbl".into()),
            columns: vec![TableColumn {
                id: "c1".into(),
                label: "Name".into(),
                align: TableAlign::Left,
                width_weight: None,
            }],
            rows: vec![],
            empty_text: None,
            selectable: true,
            selected_row: None,
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_panel_selectable).is_err());

    let bad_table_dup_row = BlockRenderParams {
        id: "t2".into(),
        nodes: vec![WidgetNode::Table {
            id: Some("tbl-dup-row".into()),
            columns: vec![TableColumn {
                id: "c1".into(),
                label: "Name".into(),
                align: TableAlign::Left,
                width_weight: Some(1.0),
            }],
            rows: vec![
                TableRow { id: Some("r1".into()), cells: vec!["a".into()], tone: BadgeTone::Neutral },
                TableRow { id: Some("r1".into()), cells: vec!["b".into()], tone: BadgeTone::Neutral },
            ],
            empty_text: None,
            selectable: true,
            selected_row: None,
        }],
        ..Default::default()
    };
    assert!(validate_block_render_params(&bad_table_dup_row).is_err());

    let bad_table_cell_overflow = PanelSpec {
        id: "t-cells".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Table {
            id: None,
            columns: vec![TableColumn {
                id: "c1".into(),
                label: "Name".into(),
                align: TableAlign::Left,
                width_weight: Some(1.0),
            }],
            rows: vec![TableRow {
                id: Some("r1".into()),
                cells: vec!["a".into(), "extra".into()],
                tone: BadgeTone::Neutral,
            }],
            empty_text: None,
            selectable: false,
            selected_row: None,
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_table_cell_overflow).is_err());

    let bad_table_weight = PanelSpec {
        id: "t3".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Table {
            id: None,
            columns: vec![TableColumn {
                id: "c1".into(),
                label: "Name".into(),
                align: TableAlign::Left,
                width_weight: Some(0.0),
            }],
            rows: vec![],
            empty_text: None,
            selectable: false,
            selected_row: None,
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_table_weight).is_err());

    let bad_table_weight_sum = PanelSpec {
        id: "t-overflow".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Table {
            id: None,
            columns: vec![
                TableColumn {
                    id: "c1".into(),
                    label: "A".into(),
                    align: TableAlign::Left,
                    width_weight: Some(f64::MAX),
                },
                TableColumn {
                    id: "c2".into(),
                    label: "B".into(),
                    align: TableAlign::Left,
                    width_weight: Some(f64::MAX),
                },
            ],
            rows: vec![],
            empty_text: None,
            selectable: false,
            selected_row: None,
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_table_weight_sum).is_err());

    // 2. Tabs: rejected in panels; empty items and duplicate tab id rejected in blocks.
    let bad_tabs_panel = PanelSpec {
        id: "tabs-panel".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Tabs {
            id: "tb".into(),
            tabs: vec![TabItem { id: "a".into(), label: "A".into(), icon: None, badge: None }],
            active: None,
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_tabs_panel).is_err());

    let bad_tabs_empty = BlockRenderParams {
        id: "tabs1".into(),
        nodes: vec![WidgetNode::Tabs { id: "tb".into(), tabs: vec![], active: None }],
        ..Default::default()
    };
    assert!(validate_block_render_params(&bad_tabs_empty).is_err());

    let bad_tabs_dup = BlockRenderParams {
        id: "tabs2".into(),
        nodes: vec![WidgetNode::Tabs {
            id: "tb".into(),
            tabs: vec![
                TabItem { id: "a".into(), label: "A".into(), icon: None, badge: None },
                TabItem { id: "a".into(), label: "A2".into(), icon: None, badge: None },
            ],
            active: None,
        }],
        ..Default::default()
    };
    assert!(validate_block_render_params(&bad_tabs_dup).is_err());

    // 3. Code: invalid lang (spaces / injection) and oversized text.
    let bad_code_lang = PanelSpec {
        id: "c1".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Code {
            text: "x".into(),
            lang: Some("rust evil".into()),
            start_line: None,
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_code_lang).is_err());

    let bad_code_size = PanelSpec {
        id: "c2".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Code {
            text: "x".repeat(WIDGET_MAX_CODE_BYTES + 1),
            lang: None,
            start_line: None,
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_code_size).is_err());

    // 4. Diff: oversized text.
    let bad_diff_size = PanelSpec {
        id: "d1".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Diff {
            text: "x".repeat(WIDGET_MAX_DIFF_BYTES + 1),
            path: None,
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_diff_size).is_err());

    // 5. Stats: exceeds max count.
    let bad_stats = PanelSpec {
        id: "s1".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Stats {
            items: (0..=WIDGET_MAX_STATS)
                .map(|i| StatItem {
                    label: format!("L{i}"),
                    value: "1".into(),
                    delta: None,
                    tone: BadgeTone::Neutral,
                    icon: None,
                })
                .collect(),
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_stats).is_err());

    // 6. Badge: invalid icon.
    let bad_badge = PanelSpec {
        id: "b1".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Badge {
            text: "ok".into(),
            tone: BadgeTone::Success,
            icon: Some("bad icon!".into()),
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_badge).is_err());

    // 7. Input: rejected in panels; oversized value rejected in blocks.
    let bad_input_panel = PanelSpec {
        id: "i-panel".into(),
        title: "T".into(),
        nodes: vec![WidgetNode::Input {
            id: "inp".into(),
            value: "ok".into(),
            placeholder: None,
            submit_label: None,
        }],
        ..Default::default()
    };
    assert!(validate_panel_spec(&bad_input_panel).is_err());

    let bad_input = BlockRenderParams {
        id: "i1".into(),
        nodes: vec![WidgetNode::Input {
            id: "inp".into(),
            value: "x".repeat(WIDGET_MAX_INPUT_BYTES + 1),
            placeholder: None,
            submit_label: None,
        }],
        ..Default::default()
    };
    assert!(validate_block_render_params(&bad_input).is_err());

    // 8. Duplicate control IDs across nodes + dock must be rejected.
    let dup_btn = BlockRenderParams {
        id: "blk-1".into(),
        nodes: vec![WidgetNode::Button {
            id: "shared".into(),
            label: "Body".into(),
            icon: None,
            style: ButtonStyle::Secondary,
            disabled: false,
            action: None,
            args: None,
        }],
        dock: vec![WidgetNode::Button {
            id: "shared".into(),
            label: "Dock".into(),
            icon: None,
            style: ButtonStyle::Primary,
            disabled: false,
            action: None,
            args: None,
        }],
        ..Default::default()
    };
    assert!(validate_block_render_params(&dup_btn).is_err());

    let dup_input = BlockRenderParams {
        id: "blk-1".into(),
        nodes: vec![WidgetNode::Input {
            id: "q".into(),
            value: "".into(),
            placeholder: None,
            submit_label: None,
        }],
        dock: vec![WidgetNode::Input {
            id: "q".into(),
            value: "".into(),
            placeholder: None,
            submit_label: None,
        }],
        ..Default::default()
    };
    assert!(validate_block_render_params(&dup_input).is_err());

    let dup_tabs = BlockRenderParams {
        id: "blk-1".into(),
        nodes: vec![WidgetNode::Tabs {
            id: "t".into(),
            tabs: vec![TabItem { id: "a".into(), label: "A".into(), icon: None, badge: None }],
            active: None,
        }],
        dock: vec![WidgetNode::Tabs {
            id: "t".into(),
            tabs: vec![TabItem { id: "b".into(), label: "B".into(), icon: None, badge: None }],
            active: None,
        }],
        ..Default::default()
    };
    assert!(validate_block_render_params(&dup_tabs).is_err());

    let dup_table = BlockRenderParams {
        id: "blk-1".into(),
        nodes: vec![WidgetNode::Table {
            id: Some("tbl".into()),
            columns: vec![TableColumn {
                id: "c1".into(),
                label: "A".into(),
                align: TableAlign::Left,
                width_weight: None,
            }],
            rows: vec![],
            empty_text: None,
            selectable: true,
            selected_row: None,
        }],
        dock: vec![WidgetNode::Table {
            id: Some("tbl".into()),
            columns: vec![TableColumn {
                id: "c1".into(),
                label: "B".into(),
                align: TableAlign::Left,
                width_weight: None,
            }],
            rows: vec![],
            empty_text: None,
            selectable: true,
            selected_row: None,
        }],
        ..Default::default()
    };
    assert!(validate_block_render_params(&dup_table).is_err());
}
