//! `thurm emit` — fire-and-forget in-band rich flow output (`ESC _ thurm;flow;<json> ESC \`).
//!
//! Writes validated APC flow cards directly to stdout when attached to a TTY (works locally and
//! over SSH without talking to the daemon socket), or falls back to clean plain text when stdout
//! is redirected, `--plain` is passed, or `THURM_PLAIN=1` is set.

use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;

use clap::{Args, Subcommand, ValueEnum};
use thurm_proto::ext::{
    FLOW_APC_VERSION, FLOW_MAX_APC_BYTES, FlowCardSpec, TableAlign, TableColumn, TableRow,
    WIDGET_MAX_CODE_BYTES, WIDGET_MAX_DIFF_BYTES, WIDGET_MAX_LANG_BYTES,
    WIDGET_MAX_MARKDOWN_BYTES, WIDGET_MAX_SHORT_TEXT_BYTES, WIDGET_MAX_TABLE_COLUMNS,
    WIDGET_MAX_TABLE_ROWS, WIDGET_MAX_TITLE_BYTES, WidgetNode, parse_and_validate_flow_card,
    sanitize_widget_string, validate_flow_card_spec,
};
use thurm_term::encode_flow_apc_frame;

const MAX_STDIN_BYTES: usize = FLOW_MAX_APC_BYTES;

#[derive(Args)]
pub struct EmitArgs {
    /// Optional ASCII card identifier (`[a-zA-Z0-9._-]`).
    #[arg(long, global = true)]
    pub id: Option<String>,
    /// Optional card title.
    #[arg(long, global = true)]
    pub title: Option<String>,
    /// Optional SF Symbol / icon identifier (`[a-zA-Z0-9._-]`).
    #[arg(long, global = true)]
    pub icon: Option<String>,
    /// Raw JSON card object (`{"v":1,"nodes":[...]}`) or JSON array of `WidgetNode`s.
    /// Pass `-` to read bounded JSON from stdin.
    #[arg(long, value_name = "JSON|-")]
    pub json: Option<String>,
    /// Force plain-text fallback output instead of APC escape sequences.
    #[arg(long, global = true)]
    pub plain: bool,
    /// Force APC escape output even when stdout is not a TTY (ignored if `--plain` or `THURM_PLAIN=1`).
    #[arg(long, global = true, hide = true)]
    pub apc: bool,
    #[command(subcommand)]
    pub sub: Option<EmitSub>,
}

#[derive(Subcommand)]
pub enum EmitSub {
    /// Emit a structured table card from flags or stdin (TSV/CSV/JSON array).
    Table {
        /// Comma-separated column headers (e.g. "Name,Status,Latency").
        #[arg(long, value_name = "COL1,COL2,...")]
        headers: Option<String>,
        /// Comma-separated row cells (repeatable).
        #[arg(long = "row", value_name = "A,B,...")]
        rows: Vec<String>,
        /// Input format when reading table data from stdin.
        #[arg(long, value_enum, default_value_t = TableFormat::Auto)]
        format: TableFormat,
    },
    /// Emit a rich card from Markdown, code, unified diff, and/or key-value pairs.
    Card {
        /// Markdown text (or `-` to read from stdin).
        #[arg(long, value_name = "TEXT|-")]
        markdown: Option<String>,
        /// Code snippet (or `-` to read from stdin).
        #[arg(long, value_name = "CODE|-")]
        code: Option<String>,
        /// Language hint for `--code` (e.g. `rust`, `swift`, `json`).
        #[arg(long, value_name = "LANG")]
        lang: Option<String>,
        /// Unified diff text (or `-` to read from stdin).
        #[arg(long, value_name = "DIFF|-")]
        diff: Option<String>,
        /// Diff file path label.
        #[arg(long, value_name = "PATH")]
        path: Option<String>,
        /// Key-value pair formatted as `key=value` (repeatable).
        #[arg(long = "kv", value_name = "KEY=VAL")]
        kvs: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum TableFormat {
    Auto,
    Tsv,
    Csv,
    Json,
}

fn should_emit_plain(
    plain_flag: bool,
    apc_flag: bool,
    is_tty: bool,
    plain_env: Option<&str>,
) -> bool {
    let env_plain = plain_env
        .is_some_and(|v| matches!(v, "1" | "true" | "TRUE" | "yes" | "YES"));
    plain_flag || env_plain || (!is_tty && !apc_flag)
}

pub fn run(args: EmitArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let spec = build_spec(&args, &mut io::stdin().lock())?;
    let is_tty = io::stdout().is_terminal();
    let plain_env = std::env::var("THURM_PLAIN").ok();
    let use_plain = should_emit_plain(args.plain, args.apc, is_tty, plain_env.as_deref());

    let mut out = io::stdout().lock();
    emit_spec(&spec, use_plain, &mut out)?;
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

fn read_bounded_stdin(stdin: &mut impl Read, max_bytes: usize) -> Result<String, String> {
    let mut buf = Vec::with_capacity(max_bytes.min(4096));
    let mut limited = stdin.take(max_bytes as u64 + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read stdin: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("stdin exceeds maximum of {max_bytes} bytes"));
    }
    String::from_utf8(buf).map_err(|_| "stdin is not valid UTF-8".to_owned())
}

fn resolve_text_arg(
    raw: &str,
    stdin: &mut impl Read,
    max_bytes: usize,
) -> Result<String, String> {
    if raw == "-" {
        read_bounded_stdin(stdin, max_bytes)
    } else {
        Ok(raw.to_owned())
    }
}

fn build_spec(args: &EmitArgs, stdin: &mut impl Read) -> Result<FlowCardSpec, String> {
    let clean_title = args
        .title
        .as_deref()
        .map(|t| sanitize_widget_string(t, WIDGET_MAX_TITLE_BYTES, false))
        .filter(|t| !t.is_empty());

    let spec = match &args.sub {
        Some(EmitSub::Table {
            headers,
            rows,
            format,
        }) => build_table_spec(
            args.id.clone(),
            clean_title,
            args.icon.clone(),
            headers.as_deref(),
            rows,
            *format,
            stdin,
        )?,
        Some(EmitSub::Card {
            markdown,
            code,
            lang,
            diff,
            path,
            kvs,
        }) => {
            let mut nodes = Vec::new();
            let mut stdin_used = false;
            let mut read_arg = |raw: &str, max_bytes: usize| -> Result<String, String> {
                if raw == "-" {
                    if stdin_used {
                        return Err("stdin (`-`) can only be referenced once per command".into());
                    }
                    stdin_used = true;
                }
                resolve_text_arg(raw, stdin, max_bytes)
            };

            for kv in kvs {
                let (k, v) = kv
                    .split_once('=')
                    .ok_or_else(|| format!("invalid --kv {kv:?}: expected KEY=VAL"))?;
                nodes.push(WidgetNode::KeyValue {
                    key: sanitize_widget_string(k.trim(), WIDGET_MAX_TITLE_BYTES, false),
                    value: sanitize_widget_string(v.trim(), WIDGET_MAX_SHORT_TEXT_BYTES, false),
                    tone: Default::default(),
                    monospace: false,
                });
            }
            if let Some(md) = markdown {
                let raw = read_arg(md, WIDGET_MAX_MARKDOWN_BYTES)?;
                nodes.push(WidgetNode::Markdown {
                    text: sanitize_widget_string(&raw, WIDGET_MAX_MARKDOWN_BYTES, true),
                });
            }
            if let Some(c) = code {
                let raw = read_arg(c, WIDGET_MAX_CODE_BYTES)?;
                let clean_lang = lang
                    .as_deref()
                    .map(|l| sanitize_widget_string(l.trim(), WIDGET_MAX_LANG_BYTES, false))
                    .filter(|l| !l.is_empty());
                nodes.push(WidgetNode::Code {
                    text: sanitize_widget_string(&raw, WIDGET_MAX_CODE_BYTES, true),
                    lang: clean_lang,
                    start_line: None,
                });
            }
            if let Some(d) = diff {
                let raw = read_arg(d, WIDGET_MAX_DIFF_BYTES)?;
                let clean_path = path
                    .as_deref()
                    .map(|p| sanitize_widget_string(p, WIDGET_MAX_SHORT_TEXT_BYTES, false))
                    .filter(|p| !p.is_empty());
                nodes.push(WidgetNode::Diff {
                    text: sanitize_widget_string(&raw, WIDGET_MAX_DIFF_BYTES, true),
                    path: clean_path,
                });
            }
            FlowCardSpec {
                v: FLOW_APC_VERSION,
                id: args.id.clone(),
                title: clean_title,
                icon: args.icon.clone(),
                nodes,
            }
        }
        None => {
            let raw_json = match args.json.as_deref() {
                Some(j) => resolve_text_arg(j, stdin, MAX_STDIN_BYTES)?,
                None => return Err("provide --json <JSON|-> or a subcommand (`table`, `card`)".into()),
            };
            parse_nodes_or_card_json(&raw_json, args.id.clone(), clean_title, args.icon.clone())?
        }
    };

    validate_flow_card_spec(&spec)?;
    Ok(spec)
}

fn parse_nodes_or_card_json(
    raw: &str,
    id: Option<String>,
    title: Option<String>,
    icon: Option<String>,
) -> Result<FlowCardSpec, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("JSON payload is empty".into());
    }
    if trimmed.starts_with('[') {
        let nodes: Vec<WidgetNode> =
            serde_json::from_str(trimmed).map_err(|e| format!("invalid nodes JSON: {e}"))?;
        Ok(FlowCardSpec {
            v: FLOW_APC_VERSION,
            id,
            title,
            icon,
            nodes,
        })
    } else {
        let mut spec: FlowCardSpec =
            serde_json::from_str(trimmed).map_err(|e| format!("invalid card JSON: {e}"))?;
        if spec.v == 0 {
            spec.v = FLOW_APC_VERSION;
        }
        if id.is_some() {
            spec.id = id;
        }
        if title.is_some() {
            spec.title = title;
        }
        if icon.is_some() {
            spec.icon = icon;
        }
        Ok(spec)
    }
}

fn parse_csv_line(line: &str) -> Result<Vec<String>, String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else {
            match c {
                '"' if cur.is_empty() => in_quotes = true,
                ',' => {
                    fields.push(std::mem::take(&mut cur));
                }
                _ => cur.push(c),
            }
        }
    }
    if in_quotes {
        return Err("unclosed quote in CSV input".into());
    }
    fields.push(cur);
    Ok(fields)
}

fn build_table_spec(
    id: Option<String>,
    title: Option<String>,
    icon: Option<String>,
    headers: Option<&str>,
    rows: &[String],
    format: TableFormat,
    stdin: &mut impl Read,
) -> Result<FlowCardSpec, String> {
    let (header_cells, row_cells): (Vec<String>, Vec<Vec<String>>) =
        if headers.is_some() || !rows.is_empty() {
            let hdr = headers
                .map(parse_csv_line)
                .transpose()?
                .unwrap_or_default();
            let parsed_rows: Vec<Vec<String>> = rows
                .iter()
                .map(|r| parse_csv_line(r))
                .collect::<Result<_, _>>()?;
            let final_hdr = if hdr.is_empty() {
                let width = parsed_rows.iter().map(Vec::len).max().unwrap_or(0);
                (1..=width).map(|i| format!("Col {i}")).collect()
            } else {
                hdr
            };
            (final_hdr, parsed_rows)
        } else {
            let raw = read_bounded_stdin(stdin, MAX_STDIN_BYTES)?;
            parse_table_from_text(&raw, format)?
        };

    if header_cells.is_empty() || header_cells.len() > WIDGET_MAX_TABLE_COLUMNS {
        return Err(format!(
            "table must have 1..={WIDGET_MAX_TABLE_COLUMNS} columns"
        ));
    }
    if row_cells.len() > WIDGET_MAX_TABLE_ROWS {
        return Err(format!("table exceeds maximum of {WIDGET_MAX_TABLE_ROWS} rows"));
    }

    let columns: Vec<TableColumn> = header_cells
        .iter()
        .enumerate()
        .map(|(idx, h)| TableColumn {
            id: format!("c{idx}"),
            label: sanitize_widget_string(h.trim(), WIDGET_MAX_TITLE_BYTES, false),
            align: TableAlign::Left,
            width_weight: None,
        })
        .collect();

    let table_rows: Vec<TableRow> = row_cells
        .into_iter()
        .map(|cells| TableRow {
            id: None,
            cells: cells
                .into_iter()
                .take(columns.len())
                .map(|c| sanitize_widget_string(c.trim(), WIDGET_MAX_SHORT_TEXT_BYTES, false))
                .collect(),
            tone: Default::default(),
        })
        .collect();

    Ok(FlowCardSpec {
        v: FLOW_APC_VERSION,
        id,
        title,
        icon,
        nodes: vec![WidgetNode::Table {
            id: None,
            columns,
            rows: table_rows,
            empty_text: None,
            selectable: false,
            selected_row: None,
        }],
    })
}

fn parse_table_from_text(
    raw: &str,
    format: TableFormat,
) -> Result<(Vec<String>, Vec<Vec<String>>), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("table input is empty".into());
    }
    let effective = match format {
        TableFormat::Auto => {
            if trimmed.starts_with('[') {
                TableFormat::Json
            } else if trimmed.lines().next().is_some_and(|l| l.contains('\t')) {
                TableFormat::Tsv
            } else {
                TableFormat::Csv
            }
        }
        other => other,
    };

    match effective {
        TableFormat::Json => {
            let arr: Vec<serde_json::Value> = serde_json::from_str(trimmed)
                .map_err(|e| format!("invalid JSON table array: {e}"))?;
            let Some(first) = arr.first() else {
                return Err("JSON table array is empty".into());
            };
            if let Some(obj) = first.as_object() {
                let headers: Vec<String> = obj.keys().cloned().collect();
                let mut rows = Vec::with_capacity(arr.len());
                for item in &arr {
                    let obj = item
                        .as_object()
                        .ok_or("JSON table array elements must all be objects")?;
                    rows.push(
                        headers
                            .iter()
                            .map(|k| json_cell_string(obj.get(k)))
                            .collect(),
                    );
                }
                Ok((headers, rows))
            } else if let Some(first_row) = first.as_array() {
                let headers: Vec<String> =
                    first_row.iter().map(|v| json_cell_string(Some(v))).collect();
                let mut rows = Vec::with_capacity(arr.len().saturating_sub(1));
                for item in &arr[1..] {
                    let r = item
                        .as_array()
                        .ok_or("JSON table array elements must all be arrays")?;
                    rows.push(r.iter().map(|v| json_cell_string(Some(v))).collect());
                }
                Ok((headers, rows))
            } else {
                Err("JSON table array must contain objects or arrays".into())
            }
        }
        TableFormat::Tsv => {
            let mut lines = trimmed.lines().filter(|l| !l.is_empty());
            let hdr: Vec<String> = lines
                .next()
                .ok_or("TSV table input is empty")?
                .split('\t')
                .map(str::to_owned)
                .collect();
            let rows = lines
                .map(|l| l.split('\t').map(str::to_owned).collect())
                .collect();
            Ok((hdr, rows))
        }
        TableFormat::Csv | TableFormat::Auto => {
            let mut lines = trimmed.lines().filter(|l| !l.is_empty());
            let hdr = parse_csv_line(lines.next().ok_or("CSV table input is empty")?)?;
            let rows = lines.map(parse_csv_line).collect::<Result<_, _>>()?;
            Ok((hdr, rows))
        }
    }
}

fn json_cell_string(val: Option<&serde_json::Value>) -> String {
    match val {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn emit_spec(spec: &FlowCardSpec, plain: bool, out: &mut impl Write) -> Result<(), String> {
    let raw = serde_json::to_vec(spec).map_err(|e| format!("failed to serialize card: {e}"))?;
    let (validated, _nodes_json, canonical) = parse_and_validate_flow_card(&raw)?;
    if plain {
        let text = render_plain_card(&validated);
        out.write_all(text.as_bytes())
            .map_err(|e| format!("failed to write plain output: {e}"))?;
    } else {
        let frame = encode_flow_apc_frame(&canonical);
        out.write_all(&frame)
            .map_err(|e| format!("failed to write APC frame: {e}"))?;
    }
    Ok(())
}

pub fn render_plain_card(spec: &FlowCardSpec) -> String {
    let mut out = String::new();
    if let Some(ref title) = spec.title {
        out.push_str(title);
        out.push('\n');
        for _ in 0..title.chars().count().min(60) {
            out.push('─');
        }
        out.push('\n');
    }
    for node in &spec.nodes {
        render_plain_node(node, 0, &mut out);
    }
    out
}

fn render_plain_node(node: &WidgetNode, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    match node {
        WidgetNode::Section { title, children } => {
            if let Some(t) = title {
                out.push_str(&format!("{pad}{t}\n"));
            }
            for child in children {
                render_plain_node(child, indent + 1, out);
            }
        }
        WidgetNode::Row { children } => {
            for child in children {
                render_plain_node(child, indent, out);
            }
        }
        WidgetNode::Text { text, .. } => {
            out.push_str(&format!("{pad}{text}\n"));
        }
        WidgetNode::Markdown { text } => {
            for line in text.lines() {
                out.push_str(&format!("{pad}{line}\n"));
            }
        }
        WidgetNode::KeyValue { key, value, .. } => {
            out.push_str(&format!("{pad}{key}: {value}\n"));
        }
        WidgetNode::Progress {
            value,
            max,
            label,
            sublabel,
            ..
        } => {
            let pct = ((*value / *max).clamp(0.0, 1.0) * 100.0).round() as u32;
            let name = label.as_deref().unwrap_or("Progress");
            if let Some(sub) = sublabel {
                out.push_str(&format!("{pad}{name}: {pct}% ({sub})\n"));
            } else {
                out.push_str(&format!("{pad}{name}: {pct}%\n"));
            }
        }
        WidgetNode::List {
            title,
            items,
            empty_text,
        } => {
            if let Some(t) = title {
                out.push_str(&format!("{pad}{t}\n"));
            }
            if items.is_empty() {
                if let Some(empty) = empty_text {
                    out.push_str(&format!("{pad}  {empty}\n"));
                }
            } else {
                for item in items {
                    let badge = item
                        .badge
                        .as_deref()
                        .map(|b| format!(" [{b}]"))
                        .unwrap_or_default();
                    out.push_str(&format!("{pad}  - {}{badge}\n", item.title));
                    if let Some(ref sub) = item.subtitle {
                        out.push_str(&format!("{pad}    {sub}\n"));
                    }
                }
            }
        }
        WidgetNode::Table {
            columns,
            rows,
            empty_text,
            ..
        } => {
            let mut widths: Vec<usize> = columns.iter().map(|c| c.label.chars().count()).collect();
            for row in rows {
                for (i, cell) in row.cells.iter().enumerate() {
                    if let Some(w) = widths.get_mut(i) {
                        *w = (*w).max(cell.chars().count());
                    }
                }
            }
            out.push_str(&pad);
            for (i, col) in columns.iter().enumerate() {
                if i > 0 {
                    out.push_str("  ");
                }
                out.push_str(&format!("{:<width$}", col.label, width = widths[i]));
            }
            out.push('\n');
            if rows.is_empty() {
                if let Some(empty) = empty_text {
                    out.push_str(&format!("{pad}{empty}\n"));
                }
            } else {
                for row in rows {
                    out.push_str(&pad);
                    for (i, width) in widths.iter().enumerate().take(columns.len()) {
                        if i > 0 {
                            out.push_str("  ");
                        }
                        let cell = row.cells.get(i).map(String::as_str).unwrap_or("");
                        out.push_str(&format!("{cell:<width$}", width = *width));
                    }
                    out.push('\n');
                }
            }
        }
        WidgetNode::Code { text, lang, .. } => {
            let fence = lang.as_deref().unwrap_or("");
            out.push_str(&format!("{pad}```{fence}\n"));
            for line in text.lines() {
                out.push_str(&format!("{pad}{line}\n"));
            }
            out.push_str(&format!("{pad}```\n"));
        }
        WidgetNode::Diff { text, path } => {
            if let Some(p) = path {
                out.push_str(&format!("{pad}--- {p}\n"));
            }
            for line in text.lines() {
                out.push_str(&format!("{pad}{line}\n"));
            }
        }
        WidgetNode::Stats { items } => {
            for item in items {
                let delta = item
                    .delta
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                out.push_str(&format!("{pad}{}: {}{delta}\n", item.label, item.value));
            }
        }
        WidgetNode::Badge { text, .. } => {
            out.push_str(&format!("{pad}[{text}]\n"));
        }
        WidgetNode::Button { label, .. } => {
            out.push_str(&format!("{pad}[{label}]\n"));
        }
        WidgetNode::Tabs { tabs, active, .. } => {
            let line: Vec<String> = tabs
                .iter()
                .map(|t| {
                    if active.as_deref() == Some(t.id.as_str()) {
                        format!("[{}]", t.label)
                    } else {
                        t.label.clone()
                    }
                })
                .collect();
            out.push_str(&format!("{pad}{}\n", line.join(" | ")));
        }
        WidgetNode::Input {
            placeholder, value, ..
        } => {
            let shown = if value.is_empty() {
                placeholder.as_deref().unwrap_or("")
            } else {
                value.as_str()
            };
            out.push_str(&format!("{pad}> {shown}\n"));
        }
        WidgetNode::Unknown => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn emit_json_nodes_and_card_apc_and_plain() {
        let args = EmitArgs {
            id: Some("t1".into()),
            title: Some("Summary".into()),
            icon: Some("sparkles".into()),
            json: Some(r#"[{"kind":"badge","text":"ok","tone":"success"}]"#.into()),
            plain: false,
            apc: true,
            sub: None,
        };
        let spec = build_spec(&args, &mut Cursor::new(b"")).unwrap();
        let mut apc_out = Vec::new();
        emit_spec(&spec, false, &mut apc_out).unwrap();
        assert!(apc_out.starts_with(b"\x1b_thurm;flow;"));
        assert!(apc_out.ends_with(b"\x1b\\"));
        let json_slice = &apc_out[b"\x1b_thurm;flow;".len()..apc_out.len() - 2];
        let (parsed, _, _) = parse_and_validate_flow_card(json_slice).unwrap();
        assert_eq!(parsed.id.as_deref(), Some("t1"));
        assert_eq!(parsed.title.as_deref(), Some("Summary"));

        let mut plain_out = Vec::new();
        emit_spec(&spec, true, &mut plain_out).unwrap();
        let plain = String::from_utf8(plain_out).unwrap();
        assert!(plain.contains("Summary"));
        assert!(plain.contains("[ok]"));
        assert!(!plain.contains('\x1b'));
    }

    #[test]
    fn emit_table_from_flags_tsv_csv_and_json() {
        // Flags.
        let args = EmitArgs {
            id: None,
            title: Some("Services".into()),
            icon: None,
            json: None,
            plain: true,
            apc: false,
            sub: Some(EmitSub::Table {
                headers: Some("Name,Status".into()),
                rows: vec!["api,up".into(), "db,ok".into()],
                format: TableFormat::Auto,
            }),
        };
        let spec = build_spec(&args, &mut Cursor::new(b"")).unwrap();
        let plain = render_plain_card(&spec);
        assert!(plain.contains("Name"));
        assert!(plain.contains("api"));
        assert!(plain.contains("db"));

        // TSV from stdin.
        let tsv_args = EmitArgs {
            id: None,
            title: None,
            icon: None,
            json: None,
            plain: true,
            apc: false,
            sub: Some(EmitSub::Table {
                headers: None,
                rows: vec![],
                format: TableFormat::Auto,
            }),
        };
        let tsv_spec = build_spec(&tsv_args, &mut Cursor::new(b"k\tv\na\t1\n")).unwrap();
        assert!(matches!(tsv_spec.nodes[0], WidgetNode::Table { .. }));

        // JSON array of objects from stdin.
        let json_spec =
            build_spec(&tsv_args, &mut Cursor::new(br#"[{"name":"x","count":3}]"#)).unwrap();
        let json_plain = render_plain_card(&json_spec);
        assert!(json_plain.contains("name"));
        assert!(json_plain.contains("3"));
    }

    #[test]
    fn emit_card_rejects_oversized_and_sanitizes_diff_crlf() {
        let args = EmitArgs {
            id: None,
            title: Some("Patch".into()),
            icon: None,
            json: None,
            plain: true,
            apc: false,
            sub: Some(EmitSub::Card {
                markdown: Some("See [docs](https://example.com)".into()),
                code: None,
                lang: None,
                diff: Some("-".into()),
                path: Some("src/lib.rs".into()),
                kvs: vec!["files=1".into()],
            }),
        };
        let diff = "+added\r\n-removed\r\n";
        let spec = build_spec(&args, &mut Cursor::new(diff.as_bytes())).unwrap();
        let plain = render_plain_card(&spec);
        assert!(plain.contains("files: 1"));
        assert!(plain.contains("+added"));
        assert!(plain.contains("src/lib.rs"));

        let huge = vec![b'a'; MAX_STDIN_BYTES + 16];
        let err = read_bounded_stdin(&mut Cursor::new(huge), MAX_STDIN_BYTES);
        assert!(err.is_err());

        // Non-http URL in markdown rejected before emitting APC.
        let bad_args = EmitArgs {
            id: None,
            title: None,
            icon: None,
            json: None,
            plain: false,
            apc: true,
            sub: Some(EmitSub::Card {
                markdown: Some("[evil](javascript:alert(1))".into()),
                code: None,
                lang: None,
                diff: None,
                path: None,
                kvs: vec![],
            }),
        };
        assert!(build_spec(&bad_args, &mut Cursor::new(b"")).is_err());
    }

    #[test]
    fn emit_edge_cases_malformed_tables_utf8_duplicate_stdin_and_plain_env() {
        let table_args = |format: TableFormat| EmitArgs {
            id: None,
            title: None,
            icon: None,
            json: None,
            plain: true,
            apc: false,
            sub: Some(EmitSub::Table {
                headers: None,
                rows: vec![],
                format,
            }),
        };

        // Empty JSON array `[]`, array of empty objects `[{}]`, and mixed JSON array.
        assert!(build_spec(&table_args(TableFormat::Json), &mut Cursor::new(b"[]")).is_err());
        assert!(build_spec(&table_args(TableFormat::Json), &mut Cursor::new(b"[{}]")).is_err());
        assert!(
            build_spec(
                &table_args(TableFormat::Json),
                &mut Cursor::new(br#"[{"a":1}, "not-an-object"]"#)
            )
            .is_err()
        );

        // Unclosed CSV quote.
        assert!(
            build_spec(
                &table_args(TableFormat::Csv),
                &mut Cursor::new(b"a,b\n\"unclosed,2\n")
            )
            .is_err()
        );

        // >16 columns rejected.
        let wide_hdr = (0..17).map(|i| format!("c{i}")).collect::<Vec<_>>().join(",");
        let wide_row = (0..17).map(|i| format!("v{i}")).collect::<Vec<_>>().join(",");
        let wide_csv = format!("{wide_hdr}\n{wide_row}\n");
        assert!(
            build_spec(&table_args(TableFormat::Csv), &mut Cursor::new(wide_csv.as_bytes()))
                .is_err()
        );

        // >128 rows rejected.
        let mut many_csv = String::from("a,b\n");
        for i in 0..129 {
            many_csv.push_str(&format!("{i},ok\n"));
        }
        assert!(
            build_spec(&table_args(TableFormat::Csv), &mut Cursor::new(many_csv.as_bytes()))
                .is_err()
        );

        // Invalid UTF-8 stdin rejected.
        assert!(read_bounded_stdin(&mut Cursor::new([0xff, 0xfe]), MAX_STDIN_BYTES).is_err());

        // Duplicate `-` stdin reference rejected.
        let dup_stdin = EmitArgs {
            id: None,
            title: None,
            icon: None,
            json: None,
            plain: true,
            apc: false,
            sub: Some(EmitSub::Card {
                markdown: Some("-".into()),
                code: Some("-".into()),
                lang: None,
                diff: None,
                path: None,
                kvs: vec![],
            }),
        };
        assert!(build_spec(&dup_stdin, &mut Cursor::new(b"hello")).is_err());

        // THURM_PLAIN=1 forces plain output even when --apc and TTY are set.
        assert!(should_emit_plain(false, true, true, Some("1")));
        assert!(should_emit_plain(false, true, true, Some("true")));
        assert!(should_emit_plain(false, true, true, Some("yes")));
        assert!(should_emit_plain(true, true, true, None));
        assert!(!should_emit_plain(false, true, false, None));
        assert!(should_emit_plain(false, false, false, None));
        assert!(!should_emit_plain(false, false, true, None));
    }
}
