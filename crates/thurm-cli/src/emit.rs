//! `thurm emit` — fire-and-forget in-band rich flow output (`ESC _ thurm;flow;<json> ESC \`).
//!
//! Writes validated APC flow cards directly to stdout when attached to a TTY inside a Thurm pane
//! (`THURM_PANE_ID` set), or when `--apc` is explicitly requested (e.g. over SSH without the
//! env marker). Falls back to clean plain text on non-Thurm TTYs, redirected stdout, `--plain`,
//! or `THURM_PLAIN=1`.
//!
//! Precedence: `--plain` / `THURM_PLAIN` (truthy) always wins; otherwise `--apc` forces APC;
//! otherwise APC is used only when stdout is a TTY and `THURM_PANE_ID` is set and non-empty.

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
    #[arg(long = "json", value_name = "JSON|-")]
    pub card_json: Option<String>,
    /// Blocks propagation of the root global `--json` output-mode flag into `emit`, where
    /// `--json` carries the card payload instead.
    #[arg(id = "json", long = "thurm-internal-no-output-json", hide = true)]
    pub _suppress_global_json: bool,
    /// Force plain-text fallback output instead of APC escape sequences.
    #[arg(long, global = true)]
    pub plain: bool,
    /// Force APC escape output (for SSH sessions without `THURM_PANE_ID` or non-TTY sinks;
    /// ignored if `--plain` or `THURM_PLAIN=1`).
    #[arg(long, global = true)]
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

fn has_auto_apc_marker(
    pane_id: Option<&std::ffi::OsStr>,
    tmux: Option<&std::ffi::OsStr>,
    sty: Option<&std::ffi::OsStr>,
) -> bool {
    let has_pane = pane_id.is_some_and(|v| !v.is_empty());
    let in_multiplexer =
        tmux.is_some_and(|v| !v.is_empty()) || sty.is_some_and(|v| !v.is_empty());
    has_pane && !in_multiplexer
}

fn should_emit_plain(
    plain_flag: bool,
    apc_flag: bool,
    is_tty: bool,
    has_thurm_marker: bool,
    plain_env: Option<&str>,
) -> bool {
    let env_plain = plain_env
        .is_some_and(|v| matches!(v, "1" | "true" | "TRUE" | "yes" | "YES"));
    plain_flag || env_plain || (!apc_flag && !(is_tty && has_thurm_marker))
}

pub fn run(args: EmitArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let spec = build_spec(&args, &mut io::stdin().lock())?;
    let is_tty = io::stdout().is_terminal();
    let has_thurm_marker = has_auto_apc_marker(
        std::env::var_os(thurm_proto::ENV_PANE_ID).as_deref(),
        std::env::var_os("TMUX").as_deref(),
        std::env::var_os("STY").as_deref(),
    );
    let plain_env = std::env::var("THURM_PLAIN").ok();
    let use_plain = should_emit_plain(
        args.plain,
        args.apc,
        is_tty,
        has_thurm_marker,
        plain_env.as_deref(),
    );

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
    if args.card_json.is_some() && args.sub.is_some() {
        return Err("--json cannot be combined with a `card` or `table` subcommand".into());
    }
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
            let stdin_refs = [markdown, code, diff]
                .into_iter()
                .filter(|opt| opt.as_deref() == Some("-"))
                .count();
            if stdin_refs > 1 {
                return Err("stdin (`-`) can only be referenced once per command".into());
            }

            let mut nodes = Vec::new();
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
                let raw = resolve_text_arg(md, stdin, WIDGET_MAX_MARKDOWN_BYTES)?;
                nodes.push(WidgetNode::Markdown {
                    text: sanitize_widget_string(&raw, WIDGET_MAX_MARKDOWN_BYTES, true),
                });
            }
            if let Some(c) = code {
                let raw = resolve_text_arg(c, stdin, WIDGET_MAX_CODE_BYTES)?;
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
                let raw = resolve_text_arg(d, stdin, WIDGET_MAX_DIFF_BYTES)?;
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
            let raw_json = match args.card_json.as_deref() {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum CsvFieldState {
    Start,
    Unquoted,
    Quoted,
    ClosedQuote,
}

fn parse_csv_records(raw: &str, max_records: usize) -> Result<Vec<Vec<String>>, String> {
    let mut records = Vec::new();
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut state = CsvFieldState::Start;
    let mut chars = raw.chars().peekable();
    let mut saw_field_content = false;

    while let Some(c) = chars.next() {
        match state {
            CsvFieldState::Quoted => {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        cur.push('"');
                    } else {
                        state = CsvFieldState::ClosedQuote;
                    }
                } else {
                    cur.push(c);
                }
            }
            CsvFieldState::ClosedQuote => match c {
                ',' => {
                    fields.push(std::mem::take(&mut cur));
                    state = CsvFieldState::Start;
                }
                '\n' => {
                    fields.push(std::mem::take(&mut cur));
                    records.push(std::mem::take(&mut fields));
                    if records.len() > max_records {
                        return Err(format!("CSV exceeds maximum of {max_records} records"));
                    }
                    state = CsvFieldState::Start;
                    saw_field_content = false;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    fields.push(std::mem::take(&mut cur));
                    records.push(std::mem::take(&mut fields));
                    if records.len() > max_records {
                        return Err(format!("CSV exceeds maximum of {max_records} records"));
                    }
                    state = CsvFieldState::Start;
                    saw_field_content = false;
                }
                _ => {
                    return Err(format!(
                        "unexpected character {c:?} after closing quote in CSV input"
                    ));
                }
            },
            CsvFieldState::Start | CsvFieldState::Unquoted => match c {
                '"' if state == CsvFieldState::Start => {
                    state = CsvFieldState::Quoted;
                    saw_field_content = true;
                }
                ',' => {
                    fields.push(std::mem::take(&mut cur));
                    state = CsvFieldState::Start;
                    saw_field_content = true;
                }
                '\n' | '\r' => {
                    if c == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    if !fields.is_empty() || !cur.is_empty() || saw_field_content {
                        fields.push(std::mem::take(&mut cur));
                        records.push(std::mem::take(&mut fields));
                        if records.len() > max_records {
                            return Err(format!("CSV exceeds maximum of {max_records} records"));
                        }
                    }
                    state = CsvFieldState::Start;
                    saw_field_content = false;
                }
                _ => {
                    cur.push(c);
                    state = CsvFieldState::Unquoted;
                    saw_field_content = true;
                }
            },
        }
    }

    if state == CsvFieldState::Quoted {
        return Err("unclosed quote in CSV input".into());
    }
    if !fields.is_empty() || !cur.is_empty() || saw_field_content {
        fields.push(cur);
        records.push(fields);
        if records.len() > max_records {
            return Err(format!("CSV exceeds maximum of {max_records} records"));
        }
    }
    Ok(records)
}

fn parse_csv_line(line: &str) -> Result<Vec<String>, String> {
    let mut records = parse_csv_records(line, 1)?;
    match records.len() {
        0 => Ok(vec![String::new()]),
        1 => Ok(records.pop().unwrap()),
        _ => Err("CSV flag value must be a single record".into()),
    }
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
    if raw.trim().is_empty() {
        return Err("table input is empty".into());
    }
    let trimmed = raw.trim();
    let first_line = raw.lines().find(|l| !l.is_empty());
    let effective = match format {
        TableFormat::Auto => {
            if trimmed.starts_with('[') {
                TableFormat::Json
            } else if first_line.is_some_and(|l| l.contains('\t')) {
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
            if first.is_object() {
                let mut headers: Vec<String> = Vec::new();
                let mut seen = std::collections::HashSet::new();
                for item in &arr {
                    let obj = item
                        .as_object()
                        .ok_or("JSON table array elements must all be objects")?;
                    for key in obj.keys() {
                        if seen.insert(key.as_str()) {
                            if headers.len() >= WIDGET_MAX_TABLE_COLUMNS {
                                return Err(format!(
                                    "table must have 1..={WIDGET_MAX_TABLE_COLUMNS} columns"
                                ));
                            }
                            headers.push(key.clone());
                        }
                    }
                }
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
            let mut lines = raw.lines().filter(|l| !l.is_empty());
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
            let mut records = parse_csv_records(raw, WIDGET_MAX_TABLE_ROWS + 1)?;
            if records.is_empty() {
                return Err("CSV table input is empty".into());
            }
            let hdr = records.remove(0);
            Ok((hdr, records))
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

fn is_zero_width_scalar(c: char) -> bool {
    let cp = c as u32;
    c.is_control()
        || matches!(
            cp,
            0x0300..=0x036F
                | 0x0483..=0x0489
                | 0x0591..=0x05BD
                | 0x05BF
                | 0x05C1..=0x05C2
                | 0x05C4..=0x05C5
                | 0x05C7
                | 0x0610..=0x061A
                | 0x064B..=0x065F
                | 0x0670
                | 0x06D6..=0x06DC
                | 0x06DF..=0x06E4
                | 0x06E7..=0x06E8
                | 0x06EA..=0x06ED
                | 0x1AB0..=0x1AFF
                | 0x1DC0..=0x1DFF
                | 0x200B..=0x200F
                | 0x20D0..=0x20FF
                | 0xFE00..=0xFE0F
                | 0xFE20..=0xFE2F
                | 0x1F3FB..=0x1F3FF
                | 0xE0100..=0xE01EF
        )
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}

fn is_wide_scalar(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F680..=0x1F6FF
            | 0x1F900..=0x1F9FF
            | 0x1FA00..=0x1FAFF
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    )
}

fn display_width(s: &str) -> usize {
    let mut width = 0usize;
    let mut last_char_width = 0usize;
    let mut in_zwj = false;
    let mut pending_ri = false;

    for c in s.chars() {
        if c == '\u{200D}' {
            // Join the following scalar into the current emoji cluster.
            in_zwj = true;
            continue;
        }
        if c == '\u{FE0F}' {
            // Emoji presentation selector widens a narrow base glyph to 2 cells.
            if !in_zwj && last_char_width == 1 {
                width += 1;
                last_char_width = 2;
            }
            continue;
        }
        if c == '\u{FE0E}' {
            // Text presentation selector narrows a base glyph if still tracked as 2.
            continue;
        }
        if is_zero_width_scalar(c) {
            continue;
        }
        if is_regional_indicator(c) {
            if in_zwj {
                in_zwj = false;
                continue;
            }
            if pending_ri {
                // Pair of regional indicators forms a single 2-cell flag glyph.
                pending_ri = false;
                last_char_width = 2;
            } else {
                width += 2;
                last_char_width = 2;
                pending_ri = true;
            }
            continue;
        }
        pending_ri = false;
        if in_zwj {
            in_zwj = false;
            // Widening a narrow ZWJ sequence base (e.g. heart/woman) stays within 2 cells.
            if last_char_width == 1 {
                width += 1;
                last_char_width = 2;
            }
            continue;
        }
        let w = if is_wide_scalar(c) { 2 } else { 1 };
        width += w;
        last_char_width = w;
    }
    width
}

fn push_padded_cell(out: &mut String, text: &str, col_width: usize) {
    out.push_str(text);
    let pad = col_width.saturating_sub(display_width(text));
    for _ in 0..pad {
        out.push(' ');
    }
}

pub fn render_plain_card(spec: &FlowCardSpec) -> String {
    let mut out = String::new();
    if let Some(ref title) = spec.title {
        out.push_str(title);
        out.push('\n');
        for _ in 0..display_width(title).min(60) {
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
            let mut widths: Vec<usize> = columns.iter().map(|c| display_width(&c.label)).collect();
            for row in rows {
                for (i, cell) in row.cells.iter().enumerate() {
                    if let Some(w) = widths.get_mut(i) {
                        *w = (*w).max(display_width(cell));
                    }
                }
            }
            out.push_str(&pad);
            for (i, col) in columns.iter().enumerate() {
                if i > 0 {
                    out.push_str("  ");
                }
                push_padded_cell(out, &col.label, widths[i]);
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
                        push_padded_cell(out, cell, *width);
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
            card_json: Some(r#"[{"kind":"badge","text":"ok","tone":"success"}]"#.into()),
            _suppress_global_json: false,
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
            card_json: None,
            _suppress_global_json: false,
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
            card_json: None,
            _suppress_global_json: false,
            plain: true,
            apc: false,
            sub: Some(EmitSub::Table {
                headers: None,
                rows: vec![],
                format: TableFormat::Auto,
            }),
        };
        let tsv_spec = build_spec(&tsv_args, &mut Cursor::new(b"k\tv\na\t1\n")).unwrap();
        match &tsv_spec.nodes[0] {
            WidgetNode::Table { columns, rows, .. } => {
                assert_eq!(columns.len(), 2);
                assert_eq!(columns[0].label, "k");
                assert_eq!(columns[1].label, "v");
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].cells, vec!["a", "1"]);
            }
            other => panic!("expected Table node, got {other:?}"),
        }

        // JSON array of objects from stdin, preserving keys introduced after the first row.
        let json_spec = build_spec(
            &tsv_args,
            &mut Cursor::new(br#"[{"name":"api"},{"name":"db","status":"down"}]"#),
        )
        .unwrap();
        match &json_spec.nodes[0] {
            WidgetNode::Table { columns, rows, .. } => {
                let labels: Vec<&str> = columns.iter().map(|c| c.label.as_str()).collect();
                assert_eq!(labels, vec!["name", "status"]);
                assert_eq!(rows[0].cells, vec!["api", ""]);
                assert_eq!(rows[1].cells, vec!["db", "down"]);
            }
            other => panic!("expected Table node, got {other:?}"),
        }
    }

    #[test]
    fn emit_card_rejects_oversized_and_sanitizes_diff_crlf() {
        let args = EmitArgs {
            id: None,
            title: Some("Patch".into()),
            icon: None,
            card_json: None,
            _suppress_global_json: false,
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
            card_json: None,
            _suppress_global_json: false,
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
        struct PanicReader;
        impl Read for PanicReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                panic!("stdin must not be read for invalid command");
            }
        }

        let table_args = |format: TableFormat| EmitArgs {
            id: None,
            title: None,
            icon: None,
            card_json: None,
            _suppress_global_json: false,
            plain: true,
            apc: false,
            sub: Some(EmitSub::Table {
                headers: None,
                rows: vec![],
                format,
            }),
        };

        // `--json` combined with a subcommand is rejected before reading stdin.
        let combo = EmitArgs {
            id: None,
            title: None,
            icon: None,
            card_json: Some("-".into()),
            _suppress_global_json: false,
            plain: true,
            apc: false,
            sub: Some(EmitSub::Table {
                headers: Some("a,b".into()),
                rows: vec!["1,2".into()],
                format: TableFormat::Auto,
            }),
        };
        assert!(build_spec(&combo, &mut PanicReader).is_err());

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

        // Trailing characters after closing CSV quote rejected on both flags and stdin.
        assert!(parse_csv_line("\"in\"valid,ok").is_err());
        assert!(
            build_spec(
                &table_args(TableFormat::Csv),
                &mut Cursor::new(b"a,b\n\"in\"valid,ok\n")
            )
            .is_err()
        );

        // Quoted newline inside a CSV field stays a single cell.
        let multiline_csv = "h1,h2\n\"line1\r\nline2\",ok\n";
        let ml_spec = build_spec(
            &table_args(TableFormat::Csv),
            &mut Cursor::new(multiline_csv.as_bytes()),
        )
        .unwrap();
        match &ml_spec.nodes[0] {
            WidgetNode::Table { columns, rows, .. } => {
                assert_eq!(columns.len(), 2);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].cells, vec!["line1  line2", "ok"]);
            }
            other => panic!("expected Table node, got {other:?}"),
        }

        // Rows wider than headers are rejected rather than truncated.
        let wide_row_args = EmitArgs {
            id: None,
            title: None,
            icon: None,
            card_json: None,
            _suppress_global_json: false,
            plain: true,
            apc: false,
            sub: Some(EmitSub::Table {
                headers: Some("a,b".into()),
                rows: vec!["1,2,3".into()],
                format: TableFormat::Auto,
            }),
        };
        assert!(build_spec(&wide_row_args, &mut Cursor::new(b"")).is_err());

        // Leading empty TSV header field stays aligned in both explicit TSV and Auto mode.
        for fmt in [TableFormat::Tsv, TableFormat::Auto] {
            let spec =
                build_spec(&table_args(fmt), &mut Cursor::new(b"\tStatus\n\tup\n")).unwrap();
            match &spec.nodes[0] {
                WidgetNode::Table { columns, rows, .. } => {
                    assert_eq!(columns.len(), 2);
                    assert_eq!(columns[0].label, "");
                    assert_eq!(columns[1].label, "Status");
                    assert_eq!(rows.len(), 1);
                    assert_eq!(rows[0].cells, vec!["", "up"]);
                }
                other => panic!("expected Table node, got {other:?}"),
            }
        }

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

        // Duplicate `-` stdin reference rejected BEFORE reading stdin.
        let dup_stdin = EmitArgs {
            id: None,
            title: None,
            icon: None,
            card_json: None,
            _suppress_global_json: false,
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
        assert!(build_spec(&dup_stdin, &mut PanicReader).is_err());

        // Plain-text table alignment uses terminal display width (wide CJK vs ASCII).
        let wide_table = FlowCardSpec {
            v: FLOW_APC_VERSION,
            nodes: vec![WidgetNode::Table {
                id: None,
                columns: vec![
                    TableColumn {
                        id: "c0".into(),
                        label: "Key".into(),
                        align: TableAlign::Left,
                        width_weight: None,
                    },
                    TableColumn {
                        id: "c1".into(),
                        label: "Val".into(),
                        align: TableAlign::Left,
                        width_weight: None,
                    },
                ],
                rows: vec![
                    TableRow {
                        id: None,
                        cells: vec!["列".into(), "1".into()],
                        tone: Default::default(),
                    },
                    TableRow {
                        id: None,
                        cells: vec!["a".into(), "2".into()],
                        tone: Default::default(),
                    },
                ],
                empty_text: None,
                selectable: false,
                selected_row: None,
            }],
            ..Default::default()
        };
        let rendered = render_plain_card(&wide_table);
        let lines: Vec<&str> = rendered.lines().collect();
        let col2_pos = |line: &str, needle: &str| {
            let idx = line.find(needle).unwrap();
            display_width(&line[..idx])
        };
        assert_eq!(col2_pos(lines[0], "Val"), col2_pos(lines[1], "1"));
        assert_eq!(col2_pos(lines[0], "Val"), col2_pos(lines[2], "2"));

        // String-level display width accounts for combining marks, VS16, ZWJ, skin-tone modifiers,
        // and regional indicator flag pairs.
        assert_eq!(display_width("e\u{0301}"), 1);
        assert_eq!(display_width("⚠\u{FE0F}"), 2);
        assert_eq!(display_width("👍🏽"), 2);
        assert_eq!(display_width("🇺🇸"), 2);
        assert_eq!(display_width("👩\u{200D}💻"), 2);

        // Inherited THURM_PANE_ID inside tmux or screen falls back to plain unless --apc is passed.
        assert!(has_auto_apc_marker(Some("42".as_ref()), None, None));
        assert!(has_auto_apc_marker(
            Some("42".as_ref()),
            Some("".as_ref()),
            Some("".as_ref())
        ));
        assert!(!has_auto_apc_marker(
            Some("42".as_ref()),
            Some("/tmp/tmux-1000/default,1,0".as_ref()),
            None
        ));
        assert!(!has_auto_apc_marker(
            Some("42".as_ref()),
            None,
            Some("1234.pts-0.host".as_ref())
        ));
        assert!(!has_auto_apc_marker(None, None, None));

        // THURM_PLAIN=1 forces plain output even when --apc, TTY, and marker are set.
        assert!(should_emit_plain(false, true, true, true, Some("1")));
        assert!(should_emit_plain(false, true, true, true, Some("true")));
        assert!(should_emit_plain(false, true, true, true, Some("yes")));
        assert!(should_emit_plain(true, true, true, true, None));
        assert!(!should_emit_plain(false, true, false, false, None));
        assert!(should_emit_plain(false, false, false, true, None));
        // Non-Thurm TTY (no capability marker) falls back to plain text.
        assert!(should_emit_plain(false, false, true, false, None));
        // Thurm TTY with capability marker emits APC.
        assert!(!should_emit_plain(false, false, true, true, None));
    }
}
