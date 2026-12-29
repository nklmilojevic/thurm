//! The page's view of [`Session`]: pane ids as numbers, requests and events as JSON, cells
//! as a `Uint32Array`.

use thurm_proto::{CreatePane, KeyAction, PaneId, PaneSize, Request};
use wasm_bindgen::prelude::*;

use crate::session::{KeyResult, Session};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = crypto, js_name = getRandomValues)]
    fn get_random_values(buf: &mut [u8]);
}

#[wasm_bindgen(inline_js = r#"
const B=/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f\u061c\u200b-\u200f\u2028-\u202e\u2060-\u206f\ufeff]/g,
t=(v,m)=>{let r="",u=0;for(const x of v){const p=x.codePointAt(0),w=p<128?1:p<2048?2:p<65536?3:4;if(u+w>m)break;r+=x;u+=w}return r},
s=(v,m=4096)=>typeof v=="string"?t(v.replace(/\r/g,"").replace(/[\n\t]/g," ").replace(B,""),m):"",
M=(v,o,m=4096)=>{if(typeof v=="string")for(const l of v.split("\n"))o.push(s(l,m)+"\n")};
function N(n,d,b,o){
if(!n||typeof n!="object"||d>6||b.n--<=0)return;
const k=n.kind,A=Array.isArray;
if(k=="text"||k=="markdown")M(n.text,o,4096);
else if(k=="code")M(n.text,o,16384);
else if(k=="diff")M(n.text,o,32768);
else if(k=="key_value")o.push(s(n.key,256)+": "+s(n.value,1024)+"\n");
else if(k=="badge"||k=="button")o.push("["+s(n.text??n.label,256)+"]\n");
else if(k=="progress"){const rm=+n.max,mx=Number.isFinite(rm)&&rm>0?rm:1,rv=+n.value,vl=Number.isFinite(rv)?rv:0;o.push((s(n.label,256)||"Progress")+": "+Math.round(Math.max(0,Math.min(1,vl/mx))*100)+"%\n")}
else if(k=="list"){if(n.title)o.push(s(n.title,256)+"\n");const it=A(n.items)?n.items.slice(0,64):[];if(!it.length){if(n.empty_text)o.push(s(n.empty_text,256)+"\n")}else for(const i of it){if(b.n--<=0)break;o.push("- "+s(i?.title,256)+"\n")}}
else if(k=="table"){if(A(n.columns))o.push(n.columns.slice(0,16).map(c=>s(c?.label,128)).join("  ")+"\n");if(A(n.rows))for(const r of n.rows.slice(0,128))if(A(r?.cells))o.push(r.cells.slice(0,16).map(c=>s(c,256)).join("  ")+"\n")}
else if(k=="stats"&&A(n.items))for(const i of n.items.slice(0,16))o.push(s(i?.label,128)+": "+s(i?.value,128)+"\n");
else if(k=="section"||k=="row"){if(n.title)o.push(s(n.title,256)+"\n");if(A(n.children))for(const c of n.children)N(c,d+1,b,o)}
}
export function format_flow_card_plain_js(r){
try{const c=JSON.parse(r);if(!c||c.v!==1||!Array.isArray(c.nodes)||!c.nodes.length)return"";
const o=[],b={n:128};if(c.title)o.push(s(c.title,256)+"\n");for(const n of c.nodes)N(n,1,b,o);return t(o.join(""),65536)}catch{return""}
}
"#)]
extern "C" {
    pub(crate) fn format_flow_card_plain_js(raw: &str) -> String;
}

/// libghostty-vt has no source of secure random bytes on wasm32-freestanding: it gets the
/// browser's.
unsafe extern "C" fn random_secure(_: *mut std::ffi::c_void, buf: *mut u8, len: usize) -> bool {
    if buf.is_null() {
        return len == 0;
    }
    let out = unsafe { std::slice::from_raw_parts_mut(buf, len) };
    // getRandomValues fills at most 64 KiB per call.
    for chunk in out.chunks_mut(65_536) {
        get_random_values(chunk);
    }
    true
}

#[wasm_bindgen(start)]
fn start() {
    use ghostty_vt_rs_sys as ffi;
    let f: ffi::SysRandomSecureFn = Some(random_secure);
    unsafe {
        ffi::ghostty_sys_set(
            ffi::SysOption::GHOSTTY_SYS_OPT_RANDOM_SECURE,
            f.map_or(std::ptr::null(), |f| f as *const std::ffi::c_void),
        );
    }
}

fn pane(id: f64) -> PaneId {
    id as PaneId
}

fn size(cols: u16, rows: u16, cell_width: u16, cell_height: u16) -> PaneSize {
    PaneSize {
        cols,
        rows,
        cell_width,
        cell_height,
    }
}

#[wasm_bindgen]
pub struct Client {
    session: Session,
}

/// One pane's repaint: `meta` (JSON: size, cursor, colors, dirty rows, clusters, links,
/// title) and the dirty rows' cells.
#[wasm_bindgen]
pub struct DrawOut {
    meta: String,
    cells: Vec<u32>,
}

#[wasm_bindgen]
impl DrawOut {
    #[wasm_bindgen(getter)]
    pub fn meta(&self) -> String {
        self.meta.clone()
    }

    pub fn take_cells(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.cells)
    }
}

#[wasm_bindgen]
impl Client {
    #[wasm_bindgen(constructor)]
    pub fn new(dark: bool) -> Client {
        Client {
            session: Session::new(dark),
        }
    }

    pub fn receive(&mut self, bytes: &[u8]) -> Result<(), JsError> {
        self.session.receive(bytes).map_err(|e| JsError::new(&e))
    }

    pub fn take_outgoing(&mut self) -> Vec<u8> {
        self.session.take_outgoing()
    }

    /// A JSON array of events (see [`Session::take_events`]).
    pub fn take_events(&mut self) -> String {
        serde_json::to_string(&self.session.take_events()).unwrap_or_else(|_| "[]".into())
    }

    /// A `Request` as serde JSON (`"ListPanes"`, `{"AnswerPermission": {…}}`); returns its id.
    pub fn request(&mut self, json: &str) -> Result<f64, JsError> {
        let request: Request =
            serde_json::from_str(json).map_err(|e| JsError::new(&e.to_string()))?;
        Ok(self.session.request(request) as f64)
    }

    pub fn subscribe(&mut self, id: f64, cols: u16, rows: u16, cell_width: u16, cell_height: u16) {
        self.session
            .subscribe(pane(id), size(cols, rows, cell_width, cell_height));
    }

    pub fn unsubscribe(&mut self, id: f64) {
        self.session.unsubscribe(pane(id));
    }

    pub fn resize(&mut self, id: f64, cols: u16, rows: u16, cell_width: u16, cell_height: u16) {
        self.session
            .resize(pane(id), size(cols, rows, cell_width, cell_height));
    }

    pub fn set_read_only(&mut self, read_only: bool) {
        self.session.set_read_only(read_only);
    }

    pub fn is_read_only(&self) -> bool {
        self.session.is_read_only()
    }

    pub fn authenticate_share(&mut self, share_id: &str, secret: &str) -> f64 {
        self.session
            .authenticate_share(share_id.to_owned(), secret.to_owned()) as f64
    }

    pub fn share_status(&mut self) -> f64 {
        self.session.share_status() as f64
    }

    pub fn request_share_control(&mut self, reason: Option<String>) -> f64 {
        self.session.request_share_control(reason) as f64
    }

    pub fn update_presence(&mut self, id: f64, col: Option<u16>, row: Option<u16>) -> f64 {
        self.session.update_presence(pane(id), col, row) as f64
    }

    pub fn set_layout_if_match(&mut self, json: &str, expected_rev: f64) -> f64 {
        self.session
            .set_layout_if_match(json.to_owned(), expected_rev.max(0.0) as u64) as f64
    }

    pub fn create_pane_idempotent(
        &mut self,
        json: &str,
        idempotency_key: Option<String>,
    ) -> Result<f64, JsError> {
        let pane = if json.trim().is_empty() {
            CreatePane::default()
        } else {
            let wrapped = format!(r#"{{"CreatePane":{json}}}"#);
            match serde_json::from_str::<Request>(&wrapped) {
                Ok(Request::CreatePane(pane)) => pane,
                Ok(_) => unreachable!(),
                Err(e) => return Err(JsError::new(&e.to_string())),
            }
        };
        Ok(self.session.create_pane_idempotent(pane, idempotency_key) as f64)
    }

    pub fn close_pane_undoable(&mut self, id: f64, undoable_for_secs: u32) -> f64 {
        self.session
            .close_pane_undoable(pane(id), undoable_for_secs) as f64
    }

    pub fn undo_close(&mut self) -> f64 {
        self.session.undo_close() as f64
    }

    pub fn set_appearance(&mut self, dark: bool) {
        self.session.set_appearance(dark);
    }

    pub fn copy_mode_enter(&mut self, id: f64) -> Option<String> {
        self.session
            .copy_mode_enter(pane(id))
            .map(|v| v.to_string())
    }

    pub fn copy_mode_exit(&mut self, id: f64) -> bool {
        self.session.copy_mode_exit(pane(id))
    }

    pub fn copy_mode_state(&self, id: f64) -> Option<String> {
        self.session
            .copy_mode_state(pane(id))
            .map(|v| v.to_string())
    }

    pub fn copy_mode_key(
        &mut self,
        id: f64,
        code: &str,
        key: &str,
        mods: u8,
        action: u8,
    ) -> String {
        let action = match action {
            1 => KeyAction::Repeat,
            2 => KeyAction::Release,
            _ => KeyAction::Press,
        };
        self.session
            .copy_mode_key(pane(id), code, key, mods, action)
            .to_string()
    }

    pub fn copy_mode_text(&mut self, id: f64, text: &str) -> String {
        self.session.copy_mode_text(pane(id), text).to_string()
    }

    pub fn focus(&mut self, id: f64, focused: bool) {
        self.session.focus(pane(id), focused);
    }

    /// `action`: 0 press, 1 repeat, 2 release. True when the key went to the terminal (the
    /// page prevents the browser's default).
    pub fn key(&mut self, id: f64, code: &str, key: &str, mods: u8, action: u8) -> bool {
        let action = match action {
            1 => KeyAction::Repeat,
            2 => KeyAction::Release,
            _ => KeyAction::Press,
        };
        matches!(
            self.session.key(pane(id), code, key, mods, action),
            KeyResult::Sent
        )
    }

    pub fn key_if_encoded(&mut self, id: f64, code: &str, key: &str, mods: u8, action: u8) -> bool {
        let action = match action {
            1 => KeyAction::Repeat,
            2 => KeyAction::Release,
            _ => KeyAction::Press,
        };
        self.session
            .key_if_encoded(pane(id), code, key, mods, action)
    }

    pub fn text(&mut self, id: f64, text: &str) {
        self.session.text(pane(id), text);
    }

    pub fn paste(&mut self, id: f64, text: &str) {
        self.session.paste(pane(id), text);
    }

    /// `kind`: 0 press, 1 release, 2 move. `button`: 0 left, 1 middle, 2 right, 3 back,
    /// 4 forward, other none.
    #[allow(clippy::too_many_arguments)]
    pub fn mouse(
        &mut self,
        id: f64,
        kind: u8,
        button: u8,
        mods: u8,
        clicks: u8,
        col: u16,
        row: u16,
        right_half: bool,
        x: u32,
        y: u32,
    ) {
        self.session.mouse(
            pane(id),
            kind,
            button,
            mods,
            clicks,
            col,
            row,
            right_half,
            x,
            y,
        );
    }

    pub fn wheel(&mut self, id: f64, lines: i32, col: u16, row: u16, mods: u8) {
        self.session.wheel(pane(id), lines, col, row, mods);
    }

    pub fn selection_text(&self, id: f64) -> String {
        self.session.selection_text(pane(id))
    }

    pub fn flow_cards(&self, id: f64) -> Option<String> {
        self.session.flow_cards_json(pane(id))
    }

    pub fn draw(&mut self, id: f64) -> Option<DrawOut> {
        let d = self.session.draw(pane(id))?;
        Some(DrawOut {
            meta: serde_json::to_string(&d).unwrap_or_default(),
            cells: d.cells,
        })
    }

    pub fn invalidate(&mut self, id: f64) {
        self.session.invalidate(pane(id));
    }

    pub fn next_deadline_ms(&self) -> f64 {
        self.session.next_deadline_ms()
    }

    pub fn tick(&mut self) {
        self.session.tick();
    }
}
