//! What programs in remote panes may do on this Mac. Enforced by the app on top of whatever
//! the remote daemon's own config allows, so a remote config can only be stricter.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thurm_config::{ClipboardRead, Config, Osc52Mode};
use thurm_proto::stream::Loopback;

/// Answer to an OSC 52 clipboard read (or write).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Deny,
    /// Prompt: "devbox wants to read your clipboard — Allow once / Always for devbox / Deny".
    Ask,
}

/// OSC 52 read, or a clipboard tool's paste or type listing, from a pane of `host` (`None`: this
/// Mac's daemon, whose own config already decided, as before remote workspaces).
pub fn clipboard_read(cfg: &Config, host: Option<&str>) -> Decision {
    let Some(host) = host else {
        return Decision::Allow;
    };
    if !matches!(cfg.terminal.osc52, Osc52Mode::Paste | Osc52Mode::CopyPaste) {
        return Decision::Deny;
    }
    match cfg.remote(host).map(|r| r.clipboard_read) {
        Some(ClipboardRead::Always) => Decision::Allow,
        Some(ClipboardRead::Never) => Decision::Deny,
        Some(ClipboardRead::Ask) => Decision::Ask,
        // A host the config no longer lists gets nothing.
        None => Decision::Deny,
    }
}

/// OSC 52 write, or a clipboard tool's copy or clear, from a pane of `host`: follows this Mac's
/// `terminal.osc52`.
pub fn clipboard_write(cfg: &Config, host: Option<&str>) -> Decision {
    if host.is_none() {
        return Decision::Allow;
    }
    if matches!(cfg.terminal.osc52, Osc52Mode::Copy | Osc52Mode::CopyPaste) {
        Decision::Allow
    } else {
        Decision::Deny
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "action")]
pub enum LinkAction {
    Open,
    /// Confirm before opening (a scheme that may start an app).
    Ask,
    /// A path on the remote host: never opened here; offer to copy it.
    CopyPath {
        path: String,
    },
    /// A file on this Mac: shown in Finder, never opened (it could be an app or a script).
    Reveal {
        path: String,
    },
    /// Not a URL at all.
    Ignore,
    /// A web link to the remote host's own loopback (`localhost`, `127.0.0.1`, `[::1]`,
    /// `0.0.0.0`): open it through a forward of `port` to this Mac.
    Forward {
        port: u16,
    },
    /// An external `http`/`https` link from a remote host whose query carries an OAuth loopback
    /// callback on `(port, at)`: open an exact-port temporary forward before opening the URL.
    ForwardCallback {
        port: u16,
        /// Loopback family matching the callback host (`Any` for `localhost` / `*.localhost`,
        /// `V4` for `127.0.0.1` / `[::ffff:127.0.0.1]`, `V6` for `[::1]`).
        #[serde(default, skip_serializing_if = "Loopback::is_any")]
        at: Loopback,
    },
}

/// Validated loopback endpoint for an OAuth callback redirect URL.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallbackEndpoint {
    pub port: u16,
    /// Loopback family matching the callback host (`Any` for `localhost` / `*.localhost`,
    /// `V4` for `127.0.0.1`, `V6` for `[::1]`).
    #[serde(default, skip_serializing_if = "Loopback::is_any")]
    pub at: Loopback,
}

impl CallbackEndpoint {
    /// Canonical loopback host for diagnostics (`localhost`, `127.0.0.1`, or `[::1]`).
    pub fn display_host(self) -> &'static str {
        match self.at {
            Loopback::Any => "localhost",
            Loopback::V4 => "127.0.0.1",
            Loopback::V6 => "[::1]",
        }
    }
}

/// An `http`/`https` URL to a loopback host, split for rewriting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalUrl<'a> {
    /// Lowercase.
    pub scheme: String,
    /// `user:pass@`, or empty.
    pub userinfo: &'a str,
    /// As written (`localhost`, `127.0.0.1`, `[::1]`, `0.0.0.0`).
    pub host: &'a str,
    /// The port written, or the scheme's.
    pub port: u16,
    /// Path, query and fragment, as written.
    pub rest: &'a str,
}

impl<'a> LocalUrl<'a> {
    /// `url` if it is a web link to a loopback host.
    pub fn parse(url: &'a str) -> Option<LocalUrl<'a>> {
        let (scheme, after) = url.split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        let default = match scheme.as_str() {
            "http" => 80,
            "https" => 443,
            _ => return None,
        };
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let (authority, rest) = after.split_at(end);
        let (userinfo, hostport) = match authority.rfind('@') {
            Some(i) => authority.split_at(i + 1),
            None => ("", authority),
        };
        let (host, port) = if hostport.starts_with('[') {
            let close = hostport.find(']')?;
            let (h, p) = hostport.split_at(close + 1);
            let port = if p.is_empty() {
                None
            } else {
                Some(p.strip_prefix(':')?)
            };
            (h, port)
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (hostport, None),
            }
        };
        let port = match port {
            None | Some("") => default,
            Some(p) => p.parse::<u16>().ok().filter(|&p| p != 0)?,
        };
        is_loopback_host(host).then_some(LocalUrl {
            scheme,
            userinfo,
            host,
            port,
            rest,
        })
    }
}

fn is_valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_strict_loopback_ip(ip: std::net::IpAddr) -> bool {
    ip.is_loopback()
        || match ip {
            std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
            std::net::IpAddr::V4(_) => false,
        }
}

fn is_loopback_ip(ip: std::net::IpAddr) -> bool {
    is_strict_loopback_ip(ip)
        || ip.is_unspecified()
        || match ip {
            std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified()),
            std::net::IpAddr::V4(_) => false,
        }
}

fn is_loopback_hostname(host: &str) -> bool {
    let normalized = host.strip_suffix('.').unwrap_or(host);
    if normalized.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if normalized.len() > ".localhost".len() {
        let split_at = normalized.len() - ".localhost".len();
        if normalized.is_char_boundary(split_at)
            && normalized[split_at..].eq_ignore_ascii_case(".localhost")
        {
            let prefix = &normalized[..split_at];
            return prefix.split('.').all(is_valid_dns_label);
        }
    }
    false
}

fn is_loopback_host_with(host: &str, check_ip: fn(std::net::IpAddr) -> bool) -> bool {
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner
            .parse::<std::net::Ipv6Addr>()
            .map(std::net::IpAddr::V6)
            .is_ok_and(check_ip);
    }
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        return check_ip(std::net::IpAddr::V4(v4));
    }
    is_loopback_hostname(host)
}

fn is_loopback_host(host: &str) -> bool {
    is_loopback_host_with(host, is_loopback_ip)
}

const MAX_OAUTH_URL_BYTES: usize = 16 * 1024;
const MAX_OAUTH_NESTED_DEPTH: usize = 3;
const MAX_OAUTH_QUERY_PARAMS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallbackParamTier {
    /// Canonical OAuth callback parameters (`redirect_uri`, `callback`, `callback_url`).
    Primary,
    /// Generic redirect/wrapper parameters (`redirect`, `redirect_url`, `return_to`,
    /// `continue`, `next`).
    Secondary,
}

fn classify_callback_param(name: &str) -> Option<CallbackParamTier> {
    if name.eq_ignore_ascii_case("redirect_uri")
        || name.eq_ignore_ascii_case("callback")
        || name.eq_ignore_ascii_case("callback_url")
    {
        Some(CallbackParamTier::Primary)
    } else if name.eq_ignore_ascii_case("redirect")
        || name.eq_ignore_ascii_case("redirect_url")
        || name.eq_ignore_ascii_case("return_to")
        || name.eq_ignore_ascii_case("continue")
        || name.eq_ignore_ascii_case("next")
    {
        Some(CallbackParamTier::Secondary)
    } else {
        None
    }
}

/// Tracks direct OAuth protocol signals seen in one enclosing query string. Generic redirect keys
/// (`redirect`, `redirect_url`, `return_to`, `continue`, `next`) only accept terminal loopback
/// URLs when the enclosing query carries unambiguous OAuth authorization evidence:
/// - OAuth 2.0 / OIDC authorization request (`client_id` + OAuth `response_type`),
/// - OAuth 2.0 PKCE request (`code_challenge` paired with `code_challenge_method` or `client_id`),
/// - or OAuth 1.0a authorization request (`oauth_token`).
#[derive(Default)]
struct OAuthSignals {
    has_client_id: bool,
    has_oauth_response_type: bool,
    has_code_challenge: bool,
    has_code_challenge_method: bool,
    has_oauth_token: bool,
}

fn is_oauth_response_type(value: &str) -> bool {
    let mut saw_token = false;
    for part in value.split([' ', '+']) {
        if part.is_empty() {
            continue;
        }
        if matches!(part, "code" | "token" | "id_token") {
            saw_token = true;
        } else {
            return false;
        }
    }
    saw_token
}

impl OAuthSignals {
    fn observe(&mut self, name: &str, raw_val: &str) {
        if name.eq_ignore_ascii_case("client_id") {
            self.has_client_id = true;
        } else if name.eq_ignore_ascii_case("response_type") {
            if let Some(decoded) = percent_decode_strict(raw_val)
                && is_oauth_response_type(&decoded)
            {
                self.has_oauth_response_type = true;
            }
        } else if name.eq_ignore_ascii_case("code_challenge") {
            self.has_code_challenge = true;
        } else if name.eq_ignore_ascii_case("code_challenge_method") {
            if let Some(decoded) = percent_decode_strict(raw_val)
                && (decoded.eq_ignore_ascii_case("S256") || decoded.eq_ignore_ascii_case("plain"))
            {
                self.has_code_challenge_method = true;
            }
        } else if name.eq_ignore_ascii_case("oauth_token") {
            self.has_oauth_token = true;
        }
    }

    fn is_strong(&self) -> bool {
        (self.has_client_id && self.has_oauth_response_type)
            || (self.has_code_challenge && (self.has_code_challenge_method || self.has_client_id))
            || self.has_oauth_token
    }
}

fn percent_decode_strict(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() {
                return None;
            }
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
            let val = u8::from_str_radix(hex, 16).ok()?;
            if val < 0x20 || val == 0x7F {
                return None;
            }
            out.push(val);
            i += 3;
        } else {
            if b[i] < 0x20 || b[i] == 0x7F {
                return None;
            }
            out.push(b[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.chars().any(is_unsafe_app_url_scalar) {
        return None;
    }
    Some(decoded)
}

fn is_valid_http_outer_host(authority: &str) -> Option<&str> {
    let hostport = match authority.rfind('@') {
        Some(i) => &authority[i + 1..],
        None => authority,
    };
    if hostport.is_empty() || hostport.contains('\\') {
        return None;
    }
    let (host, port_opt) = if hostport.starts_with('[') {
        let close = hostport.find(']')?;
        let host = &hostport[..=close];
        let rest = &hostport[close + 1..];
        let port = if rest.is_empty() {
            None
        } else {
            Some(rest.strip_prefix(':')?)
        };
        (host, port)
    } else {
        if hostport.contains('[') || hostport.contains(']') {
            return None;
        }
        match hostport.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hostport, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    if let Some(p) = port_opt
        && (p.is_empty()
            || !p.bytes().all(|b| b.is_ascii_digit())
            || p.parse::<u16>().ok().filter(|&n| n >= 1).is_none())
    {
        return None;
    }
    Some(host)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedCallback {
    /// Supported loopback callback (`localhost`/`*.localhost`, `127.0.0.1`, `[::ffff:127.0.0.1]`,
    /// or `[::1]`).
    Supported(CallbackEndpoint),
    /// Recognized loopback literal that local forwards cannot bind verbatim (other `127.0.0.0/8`
    /// addresses or IPv4-mapped IPv6 literals outside `127.0.0.1`): rejected explicitly rather than
    /// opening a broken forward or falling through to another parameter.
    UnsupportedLoopback,
    /// Not a loopback callback URL (e.g. external wrapper URL, non-http(s), missing port).
    NotLoopback,
}

/// Parses an OAuth loopback callback URL (`http://` or `https://` targeting `localhost`,
/// `*.localhost`, `127.0.0.1`, `[::ffff:127.0.0.1]` mapped to IPv4, or `[::1]` with an explicit
/// port `1..=65535`). Rejects userinfo, unspecified addresses, port 0, non-http(s) schemes, and
/// malformed/unsafe URLs; explicitly distinguishes recognized-but-unsupported loopback literals
/// (`127.0.0.2`, `[::ffff:127.0.0.2]`, ...).
fn parse_loopback_callback_endpoint(url: &str) -> ParsedCallback {
    if url.is_empty()
        || url.len() > MAX_OAUTH_URL_BYTES
        || url
            .chars()
            .any(|c| c.is_whitespace() || is_unsafe_app_url_scalar(c))
    {
        return ParsedCallback::NotLoopback;
    }
    let Some((scheme, after)) = url.split_once("://") else {
        return ParsedCallback::NotLoopback;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return ParsedCallback::NotLoopback;
    }
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = &after[..end];
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return ParsedCallback::NotLoopback;
    }
    let (host, port_str) = if authority.starts_with('[') {
        let Some(close) = authority.find(']') else {
            return ParsedCallback::NotLoopback;
        };
        let host = &authority[..=close];
        let rest = &authority[close + 1..];
        let Some(port_str) = rest.strip_prefix(':') else {
            return ParsedCallback::NotLoopback;
        };
        (host, port_str)
    } else {
        if authority.contains('[') || authority.contains(']') {
            return ParsedCallback::NotLoopback;
        }
        let Some(pair) = authority.split_once(':') else {
            return ParsedCallback::NotLoopback;
        };
        pair
    };
    if port_str.is_empty()
        || port_str.len() > 5
        || !port_str.bytes().all(|b| b.is_ascii_digit())
    {
        return ParsedCallback::NotLoopback;
    }
    let Some(port) = port_str.parse::<u16>().ok().filter(|&p| p >= 1) else {
        return ParsedCallback::NotLoopback;
    };
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let Ok(v6) = inner.parse::<std::net::Ipv6Addr>() else {
            return ParsedCallback::NotLoopback;
        };
        if v6 == std::net::Ipv6Addr::LOCALHOST {
            return ParsedCallback::Supported(CallbackEndpoint {
                port,
                at: Loopback::V6,
            });
        }
        if v6.to_ipv4_mapped() == Some(std::net::Ipv4Addr::LOCALHOST) {
            return ParsedCallback::Supported(CallbackEndpoint {
                port,
                at: Loopback::V4,
            });
        }
        if is_strict_loopback_ip(std::net::IpAddr::V6(v6)) {
            return ParsedCallback::UnsupportedLoopback;
        }
        return ParsedCallback::NotLoopback;
    }
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        if v4 == std::net::Ipv4Addr::LOCALHOST {
            return ParsedCallback::Supported(CallbackEndpoint {
                port,
                at: Loopback::V4,
            });
        }
        if v4.is_loopback() {
            return ParsedCallback::UnsupportedLoopback;
        }
        return ParsedCallback::NotLoopback;
    }
    if is_loopback_hostname(host) {
        return ParsedCallback::Supported(CallbackEndpoint {
            port,
            at: Loopback::Any,
        });
    }
    ParsedCallback::NotLoopback
}

fn extract_query(url: &str) -> Option<&str> {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let (_, query) = without_fragment.split_once('?')?;
    (!query.is_empty()).then_some(query)
}

fn nested_wrapper_query(decoded: &str) -> Option<&str> {
    if decoded.len() > MAX_OAUTH_URL_BYTES
        || decoded
            .chars()
            .any(|c| c.is_whitespace() || is_unsafe_app_url_scalar(c))
    {
        return None;
    }
    // Check root-relative paths first (excluding network-path references `//...` and `/\...`),
    // because a relative wrapper like `/oauth/authorize?redirect_uri=http://localhost:8080/cb`
    // contains `://` inside its query string.
    if decoded.starts_with('/') {
        if decoded.starts_with("//") || decoded.starts_with("/\\") {
            return None;
        }
        return extract_query(decoded);
    }
    // For absolute wrappers, only inspect a scheme appearing before any `/`, `?`, or `#`.
    let prefix_end = decoded.find(['/', '?', '#']).unwrap_or(decoded.len());
    let (scheme, after) = decoded.split_once("://")?;
    if scheme.len() >= prefix_end {
        return None;
    }
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let outer_host = is_valid_http_outer_host(&after[..end])?;
    if is_loopback_host(outer_host) {
        return None;
    }
    extract_query(decoded)
}

#[derive(Default)]
struct TierCandidates {
    endpoints: Vec<CallbackEndpoint>,
    has_unsupported: bool,
}

/// Scans `query` and nested wrapper queries within `remaining_params`. Returns `true` if every
/// query pair was inspected without hitting the scan budget, or `false` if any pairs were skipped.
fn collect_callback_endpoints(
    query: &str,
    depth: usize,
    remaining_params: &mut usize,
    primary: &mut TierCandidates,
    secondary: &mut TierCandidates,
) -> bool {
    let mut signals = OAuthSignals::default();
    let mut params: Vec<(CallbackParamTier, String)> = Vec::new();
    for pair in query.split('&') {
        if *remaining_params == 0 {
            return false;
        }
        *remaining_params -= 1;
        let Some((raw_key, raw_val)) = pair.split_once('=') else {
            continue;
        };
        if raw_val.is_empty() {
            continue;
        }
        let decoded_key;
        let key = if raw_key.contains('%') {
            let Some(k) = percent_decode_strict(raw_key) else {
                continue;
            };
            decoded_key = k;
            decoded_key.as_str()
        } else {
            raw_key
        };
        signals.observe(key, raw_val);
        let Some(tier) = classify_callback_param(key) else {
            continue;
        };
        let Some(decoded_val) = percent_decode_strict(raw_val) else {
            continue;
        };
        params.push((tier, decoded_val));
    }

    let has_oauth_signal = signals.is_strong();

    for (tier, decoded_val) in params {
        match parse_loopback_callback_endpoint(&decoded_val) {
            ParsedCallback::Supported(ep) => match tier {
                CallbackParamTier::Primary => primary.endpoints.push(ep),
                CallbackParamTier::Secondary if has_oauth_signal => secondary.endpoints.push(ep),
                CallbackParamTier::Secondary => {}
            },
            ParsedCallback::UnsupportedLoopback => match tier {
                CallbackParamTier::Primary => primary.has_unsupported = true,
                CallbackParamTier::Secondary if has_oauth_signal => {
                    secondary.has_unsupported = true;
                }
                CallbackParamTier::Secondary => {}
            },
            ParsedCallback::NotLoopback => {
                if depth < MAX_OAUTH_NESTED_DEPTH
                    && let Some(inner_query) = nested_wrapper_query(&decoded_val)
                    && !collect_callback_endpoints(
                        inner_query,
                        depth + 1,
                        remaining_params,
                        primary,
                        secondary,
                    )
                {
                    return false;
                }
            }
        }
    }
    true
}

/// Resolves a tier's candidates: `Some(None)` if empty, `Some(Some(ep))` if all candidates agree
/// on `ep`, or `None` if candidates conflict or include an unsupported loopback literal.
fn resolve_single_endpoint(tier: &TierCandidates) -> Option<Option<CallbackEndpoint>> {
    if tier.has_unsupported {
        return None;
    }
    let Some(&first) = tier.endpoints.first() else {
        return Some(None);
    };
    if tier.endpoints.iter().all(|&ep| ep == first) {
        Some(Some(first))
    } else {
        None
    }
}

/// Inspects an external `http://` or `https://` URL for an OAuth loopback callback parameter and
/// returns its validated loopback endpoint (`port` in `1..=65535` and loopback family).
///
/// Direct loopback URLs (e.g. `http://localhost:5173/...`) return `None` so existing direct
/// forwarding handles them unchanged. Canonical callback parameters (`redirect_uri`, `callback`,
/// `callback_url`) take precedence over generic redirect parameters (`redirect`, `redirect_url`,
/// `return_to`, `continue`, `next`); generic redirect parameters only accept terminal loopback
/// URLs when the enclosing query carries an OAuth signal, while still acting as wrappers around
/// nested authorization URLs. Conflicting endpoints, unsupported loopback literals, or truncated
/// query scans return `None` rather than guessing.
pub fn oauth_callback_endpoint(url: &str) -> Option<CallbackEndpoint> {
    if url.is_empty()
        || url.len() > MAX_OAUTH_URL_BYTES
        || url
            .chars()
            .any(|c| c.is_whitespace() || is_unsafe_app_url_scalar(c))
    {
        return None;
    }
    let (scheme, after) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let outer_host = is_valid_http_outer_host(&after[..end])?;
    if is_loopback_host(outer_host) {
        return None;
    }
    let query = extract_query(url)?;
    let mut remaining = MAX_OAUTH_QUERY_PARAMS;
    let mut primary = TierCandidates::default();
    let mut secondary = TierCandidates::default();
    if !collect_callback_endpoints(query, 0, &mut remaining, &mut primary, &mut secondary) {
        return None;
    }
    match resolve_single_endpoint(&primary) {
        Some(Some(ep)) => Some(ep),
        None => None,
        Some(None) => resolve_single_endpoint(&secondary).flatten(),
    }
}

/// Convenience wrapper returning only the port of [`oauth_callback_endpoint`].
pub fn oauth_callback_port(url: &str) -> Option<u16> {
    oauth_callback_endpoint(url).map(|ep| ep.port)
}

/// [`link`] when the config can't be read (being rewritten): a remote pane's link to its host's
/// loopback goes through a forward, as by default, never to this Mac's own port of that number,
/// a different program. Anything else as with no config.
pub fn link_without_config(host: Option<&str>, url: &str) -> LinkAction {
    if host.is_some() {
        if let Some(local) = LocalUrl::parse(url) {
            return LinkAction::Forward { port: local.port };
        }
        if let Some(ep) = oauth_callback_endpoint(url) {
            return LinkAction::ForwardCallback {
                port: ep.port,
                at: ep.at,
            };
        }
    }
    link(&Config::default(), host, url)
}

/// [`link`] against the config as last read: with the file unreadable (being rewritten), the
/// last one that loaded still decides, so a host's `forward_links = false` holds meanwhile.
#[derive(Default)]
pub struct Links {
    last: Mutex<Option<Config>>,
}

impl Links {
    pub const fn new() -> Links {
        Links {
            last: Mutex::new(None),
        }
    }

    /// Cmd-click on `url` in a pane of `host`, with `loaded` the config as read now (`None`:
    /// unreadable). With none ever read, [`link_without_config`].
    pub fn link(&self, loaded: Option<Config>, host: Option<&str>, url: &str) -> LinkAction {
        let mut last = self.last.lock();
        if let Some(cfg) = loaded {
            *last = Some(cfg);
        }
        match last.as_ref() {
            Some(cfg) => link(cfg, host, url),
            None => link_without_config(host, url),
        }
    }
}

/// Cmd-click on `url` in a pane of `host`. The URL comes from program output (OSC 8 or text),
/// so only web and mail links open directly, even in this Mac's panes: other schemes can start
/// apps (`smb:`, custom handlers) and a `file:` URL can name an app or a `.command` script. A
/// web link to a remote host's own loopback opens through a forward, unless that host has
/// `forward_links = false`.
pub fn link(cfg: &Config, host: Option<&str>, url: &str) -> LinkAction {
    if let Some(h) = host
        && cfg.remote(h).is_some_and(|r| r.effective_forward_links())
    {
        if let Some(local) = LocalUrl::parse(url) {
            return LinkAction::Forward { port: local.port };
        }
        if let Some(ep) = oauth_callback_endpoint(url) {
            return LinkAction::ForwardCallback {
                port: ep.port,
                at: ep.at,
            };
        }
    }
    let Some((scheme, rest)) = url.split_once(':') else {
        return LinkAction::Ignore;
    };
    let scheme = scheme.to_ascii_lowercase();
    if !scheme
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        || scheme.is_empty()
    {
        return LinkAction::Ignore;
    }
    if thurm_config::is_blocked_url_scheme(&scheme) && scheme != "file" {
        return LinkAction::Ignore;
    }
    match scheme.as_str() {
        "http" | "https" => LinkAction::Open,
        "mailto" if host.is_none() => LinkAction::Open,
        "file" => {
            // file://host/path or file:///path: the path part, percent-decoded.
            let rest = rest.strip_prefix("//").unwrap_or(rest);
            let path = match rest.find('/') {
                Some(i) => &rest[i..],
                None => "/",
            };
            let path = percent_decode(path);
            if host.is_none() {
                LinkAction::Reveal { path }
            } else {
                LinkAction::CopyPath { path }
            }
        }
        _ => LinkAction::Ask,
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Local application that can open a host file or directory path via its custom URL scheme.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OpenApp {
    Zed,
}

impl OpenApp {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            thurm_proto::ZED_TOOL => Ok(Self::Zed),
            _ => Err(format!("unsupported open app {raw:?}")),
        }
    }
}

fn is_unsafe_app_url_scalar(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0001}'
                | '\u{E0020}'..='\u{E007F}'
        )
}

fn decode_local_file_url(file_url: &str) -> Result<String, String> {
    if file_url.is_empty() {
        return Err("missing file:// URL".into());
    }
    if file_url.chars().any(is_unsafe_app_url_scalar) {
        return Err("file URL contains forbidden control or format characters".into());
    }
    let Some((scheme, after)) = file_url.split_once("://") else {
        return Err("expected a file:// URL".into());
    };
    if !scheme.eq_ignore_ascii_case("file") {
        return Err(format!("expected a file:// URL, got {scheme:?}"));
    }
    let Some((authority, rest)) = after.split_once('/') else {
        return Err("file:// URL must include an absolute path".into());
    };
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Err(format!("refusing non-local file:// host {authority:?}"));
    }
    if rest.contains('?') || rest.contains('#') {
        return Err("file:// URL must not contain query or fragment components".into());
    }

    let raw_bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(1 + raw_bytes.len());
    decoded.push(b'/');
    let mut i = 0;
    while i < raw_bytes.len() {
        if raw_bytes[i] == b'%' {
            if i + 2 >= raw_bytes.len() {
                return Err("file:// URL has an incomplete percent-escape".into());
            }
            let hex = std::str::from_utf8(&raw_bytes[i + 1..i + 3])
                .map_err(|_| "file:// URL has an invalid percent-escape".to_owned())?;
            let val = u8::from_str_radix(hex, 16)
                .map_err(|_| "file:// URL has an invalid percent-escape".to_owned())?;
            if val < 0x20 || val == 0x7F {
                return Err("file path contains forbidden control bytes".into());
            }
            decoded.push(val);
            i += 3;
        } else {
            if raw_bytes[i] < 0x20 || raw_bytes[i] == 0x7F {
                return Err("file path contains forbidden control bytes".into());
            }
            decoded.push(raw_bytes[i]);
            i += 1;
        }
    }
    let path = String::from_utf8(decoded).map_err(|_| "file path is not valid UTF-8".to_owned())?;
    if !path.starts_with('/') {
        return Err("file path must be absolute".into());
    }
    if path.chars().any(is_unsafe_app_url_scalar) {
        return Err("file path contains forbidden control or format characters".into());
    }
    if path.split('/').any(|seg| seg == "." || seg == "..") {
        return Err("file path must not contain '.' or '..' segments".into());
    }
    Ok(path)
}

fn encode_app_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = path.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b == b'/'
            || b == b':'
            || b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~')
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

fn encode_ssh_user(user: &str) -> Result<String, String> {
    if user.is_empty() {
        return Err("SSH user must not be empty".into());
    }
    if user.starts_with('-') {
        return Err("SSH user must not start with '-'".into());
    }
    if user.chars().any(|c| {
        c.is_whitespace()
            || is_unsafe_app_url_scalar(c)
            || matches!(c, '/' | '?' | '#' | '\\' | ':' | '%')
    }) {
        return Err("SSH user contains invalid characters".into());
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(user.len());
    for &b in user.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    Ok(out)
}

fn normalize_ssh_authority(raw: &str, fallback_user: Option<&str>) -> Result<String, String> {
    let mut s = raw.trim();
    if s.as_bytes()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"ssh://"))
    {
        s = &s[6..];
    }
    if let Some(stripped) = s.strip_suffix('/') {
        s = stripped;
    }
    if s.is_empty() {
        return Err("SSH host is empty".into());
    }
    if s.chars()
        .any(|c| c.is_whitespace() || is_unsafe_app_url_scalar(c) || matches!(c, '/' | '?' | '#' | '\\'))
    {
        return Err("SSH host contains invalid characters".into());
    }

    let (user_opt, hostport) = match s.rsplit_once('@') {
        Some((u, hp)) => (Some(encode_ssh_user(u)?), hp),
        None => (
            fallback_user
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(encode_ssh_user)
                .transpose()?,
            s,
        ),
    };

    if hostport.is_empty() {
        return Err("SSH host is empty".into());
    }
    if hostport.starts_with('-') {
        return Err("SSH host must not start with '-'".into());
    }

    let normalized_hostport = if hostport.starts_with('[') {
        let Some(close) = hostport.find(']') else {
            return Err("SSH host has an unclosed IPv6 bracket".into());
        };
        let inner = &hostport[1..close];
        if inner.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("SSH host has an invalid IPv6 address".into());
        }
        let rest = &hostport[close + 1..];
        if !rest.is_empty() {
            let port_str = rest
                .strip_prefix(':')
                .ok_or_else(|| "SSH host has invalid characters after IPv6 address".to_owned())?;
            if port_str.is_empty()
                || !port_str.bytes().all(|b| b.is_ascii_digit())
                || port_str.parse::<u16>().ok().filter(|&p| p >= 1).is_none()
            {
                return Err("SSH port must be 1..=65535".into());
            }
        }
        hostport.to_owned()
    } else if hostport.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{hostport}]")
    } else {
        if hostport.contains('[') || hostport.contains(']') {
            return Err("SSH host has stray brackets".into());
        }
        match hostport.split_once(':') {
            Some((host, port_str)) => {
                if host.is_empty() || host.starts_with('-') {
                    return Err("SSH host is invalid".into());
                }
                if !host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
                {
                    return Err("SSH host contains invalid characters".into());
                }
                if port_str.is_empty()
                    || !port_str.bytes().all(|b| b.is_ascii_digit())
                    || port_str.parse::<u16>().ok().filter(|&p| p >= 1).is_none()
                {
                    return Err("SSH port must be 1..=65535".into());
                }
                format!("{host}:{port_str}")
            }
            None => {
                if !hostport
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
                {
                    return Err("SSH host contains invalid characters".into());
                }
                hostport.to_owned()
            }
        }
    };

    match user_opt {
        Some(user) => Ok(format!("{user}@{normalized_hostport}")),
        None => Ok(normalized_hostport),
    }
}

/// Builds a local application URL (e.g. `zed://file/<path>` or `zed://ssh/<authority>/<path>`)
/// for a normalized `file://` path originating from `host` (`None` = local Mac).
pub fn app_url(
    cfg: &Config,
    host: Option<&str>,
    app: OpenApp,
    file_url: &str,
) -> Result<String, String> {
    let decoded_path = decode_local_file_url(file_url)?;
    let encoded_path = encode_app_path(&decoded_path);
    match app {
        OpenApp::Zed => match host {
            None => Ok(format!("zed://file{encoded_path}")),
            Some(name) => {
                let r = cfg
                    .remote(name)
                    .ok_or_else(|| format!("unknown remote host {name:?}"))?;
                if r.wireguard.is_some() {
                    return Err(format!(
                        "{name} connects through Thurm's built-in WireGuard tunnel, which Zed's ssh cannot reach directly"
                    ));
                }
                let target = r.ssh_target().ok_or_else(|| {
                    format!(
                        "{name} has no SSH host configured; set `host` under [[remote]] to open it in Zed"
                    )
                })?;
                let authority = normalize_ssh_authority(target, r.user.as_deref())?;
                Ok(format!("zed://ssh/{authority}{encoded_path}"))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(osc52: &str, remotes: &str) -> Config {
        Config::parse(&format!("[terminal]\nosc52 = \"{osc52}\"\n{remotes}")).unwrap()
    }

    const HOSTS: &str = r#"
[[remote]]
name = "devbox"
host = "devbox"
[[remote]]
name = "trusted"
host = "t"
clipboard_read = "always"
[[remote]]
name = "locked"
host = "l"
clipboard_read = "never"
"#;

    #[test]
    fn clipboard_reads_prompt_per_host() {
        let c = cfg("copy-paste", HOSTS);
        assert_eq!(clipboard_read(&c, None), Decision::Allow, "local unchanged");
        assert_eq!(clipboard_read(&c, Some("devbox")), Decision::Ask);
        assert_eq!(clipboard_read(&c, Some("trusted")), Decision::Allow);
        assert_eq!(clipboard_read(&c, Some("locked")), Decision::Deny);
        assert_eq!(clipboard_read(&c, Some("gone")), Decision::Deny);
        // The Mac's osc52 setting caps every host.
        let c = cfg("copy", HOSTS);
        assert_eq!(clipboard_read(&c, Some("trusted")), Decision::Deny);
        assert_eq!(clipboard_read(&c, Some("devbox")), Decision::Deny);
    }

    #[test]
    fn clipboard_writes_follow_the_mac() {
        assert_eq!(
            clipboard_write(&cfg("copy", HOSTS), Some("devbox")),
            Decision::Allow
        );
        assert_eq!(
            clipboard_write(&cfg("paste", HOSTS), Some("devbox")),
            Decision::Deny
        );
        assert_eq!(
            clipboard_write(&cfg("disabled", HOSTS), Some("devbox")),
            Decision::Deny
        );
        assert_eq!(
            clipboard_write(&cfg("disabled", HOSTS), None),
            Decision::Allow
        );
    }

    #[test]
    fn loopback_links_from_remote_panes_forward() {
        let c = cfg("copy", HOSTS);
        let r = Some("devbox");
        let fwd = |port| LinkAction::Forward { port };
        assert_eq!(link(&c, r, "http://localhost:5173/x?y#z"), fwd(5173));
        assert_eq!(link(&c, r, "HTTPS://LOCALHOST:8443"), fwd(8443));
        assert_eq!(link(&c, r, "http://127.0.0.1:3000"), fwd(3000));
        assert_eq!(link(&c, r, "http://[::1]:4000/"), fwd(4000));
        assert_eq!(link(&c, r, "http://0.0.0.0:8000"), fwd(8000));
        assert_eq!(link(&c, r, "http://localhost/"), fwd(80));
        assert_eq!(link(&c, r, "https://localhost"), fwd(443));
        assert_eq!(link(&c, r, "http://me:pw@localhost:9000/a"), fwd(9000));
        // Extended loopback hostnames and IP literals.
        assert_eq!(link(&c, r, "http://localhost.:8080/a"), fwd(8080));
        assert_eq!(link(&c, r, "http://foo.localhost:3000"), fwd(3000));
        assert_eq!(link(&c, r, "https://a.b.LOCALHOST.:8443/x"), fwd(8443));
        assert_eq!(link(&c, r, "http://127.0.0.2:80"), fwd(80));
        assert_eq!(link(&c, r, "http://127.255.255.254:8080"), fwd(8080));
        assert_eq!(link(&c, r, "http://[0:0:0:0:0:0:0:1]:4000"), fwd(4000));
        assert_eq!(link(&c, r, "http://[::]:5000"), fwd(5000));
        assert_eq!(link(&c, r, "http://[::ffff:127.0.0.1]:3000"), fwd(3000));
        assert_eq!(link(&c, r, "http://[::ffff:127.0.0.2]:3001"), fwd(3001));
        assert_eq!(link(&c, r, "http://[::ffff:0.0.0.0]:3002"), fwd(3002));
        // Not loopback, or not a web link.
        assert_eq!(
            link(&c, r, "http://localhost.example.com:80"),
            LinkAction::Open
        );
        assert_eq!(link(&c, r, "http://notlocalhost:80"), LinkAction::Open);
        assert_eq!(link(&c, r, "http://.localhost:80"), LinkAction::Open);
        assert_eq!(link(&c, r, "http://a..localhost:80"), LinkAction::Open);
        assert_eq!(link(&c, r, "http://localhost..:80"), LinkAction::Open);
        assert_eq!(
            link(&c, r, "http://[::ffff:192.168.1.1]:80"),
            LinkAction::Open
        );
        assert_eq!(link(&c, r, "http://[::1]garbage:80"), LinkAction::Open);
        assert_eq!(link(&c, r, "http://[127.0.0.1]:80"), LinkAction::Open);
        assert!(LocalUrl::parse("http://[::1]foo").is_none());
        assert!(LocalUrl::parse("http://[127.0.0.1]:80").is_none());
        assert!(LocalUrl::parse("http://.localhost:80").is_none());
        assert!(LocalUrl::parse("http://localhost..:80").is_none());
        assert!(LocalUrl::parse("http://[::ffff:192.168.1.1]:80").is_none());
        assert_eq!(link(&c, r, "ftp://localhost:21"), LinkAction::Ask);
        assert_eq!(link(&c, r, "http://localhost:99999"), LinkAction::Open);
        // This Mac's panes, a host that said no, a host the config no longer lists.
        assert_eq!(link(&c, None, "http://localhost:5173"), LinkAction::Open);
        let off = cfg(
            "copy",
            "[[remote]]\nname = \"devbox\"\nhost = \"devbox\"\nforward_links = false\n",
        );
        assert_eq!(link(&off, r, "http://localhost:5173"), LinkAction::Open);
        let direct = cfg(
            "copy",
            "[[remote]]\nname = \"directbox\"\nhost = \"directbox\"\nmode = \"direct\"\n",
        );
        assert_eq!(
            link(&direct, Some("directbox"), "http://localhost:5173"),
            LinkAction::Open
        );
        assert_eq!(
            link(&c, Some("gone"), "http://localhost:5173"),
            LinkAction::Open
        );
    }

    #[test]
    fn with_the_config_unreadable_a_remote_loopback_link_still_forwards() {
        let r = Some("devbox");
        assert_eq!(
            link_without_config(r, "http://localhost:5173/x"),
            LinkAction::Forward { port: 5173 }
        );
        assert_eq!(
            link_without_config(r, "https://example.com"),
            LinkAction::Open
        );
        assert_eq!(
            link_without_config(None, "http://localhost:5173"),
            LinkAction::Open
        );
        assert_eq!(link_without_config(r, "vscode://x"), LinkAction::Ask);
    }

    #[test]
    fn with_the_config_unreadable_the_last_one_read_decides() {
        let r = Some("devbox");
        let links = Links::new();
        // Never read: as by default.
        assert_eq!(
            links.link(None, r, "http://localhost:5173"),
            LinkAction::Forward { port: 5173 }
        );
        let off = cfg(
            "copy",
            "[[remote]]\nname = \"devbox\"\nhost = \"devbox\"\nforward_links = false\n",
        );
        assert_eq!(
            links.link(Some(off), r, "http://localhost:5173"),
            LinkAction::Open
        );
        // Being rewritten: the host still said no.
        assert_eq!(
            links.link(None, r, "http://localhost:5173"),
            LinkAction::Open
        );
        // Read again with the setting back on.
        assert_eq!(
            links.link(Some(cfg("copy", HOSTS)), r, "http://localhost:5173"),
            LinkAction::Forward { port: 5173 }
        );
    }

    #[test]
    fn links_from_remote_panes() {
        let c = cfg("copy", HOSTS);
        let link = |h: Option<&str>, u: &str| link(&c, h, u);
        let r = Some("devbox");
        assert_eq!(link(r, "https://example.com/x"), LinkAction::Open);
        assert_eq!(link(r, "HTTP://example.com"), LinkAction::Open);
        assert_eq!(link(r, "vscode://file/x"), LinkAction::Ask);
        assert_eq!(link(r, "mailto:me@x.org"), LinkAction::Ask);
        assert_eq!(
            link(r, "file://devbox/home/me/My%20File.txt"),
            LinkAction::CopyPath {
                path: "/home/me/My File.txt".into()
            }
        );
        assert_eq!(
            link(r, "file:///etc/hosts"),
            LinkAction::CopyPath {
                path: "/etc/hosts".into()
            }
        );
        assert_eq!(link(r, "not a url"), LinkAction::Ignore);
        // This Mac's panes: files are revealed, other schemes ask.
        assert_eq!(
            link(None, "file:///Users/me/x%20y.command"),
            LinkAction::Reveal {
                path: "/Users/me/x y.command".into()
            }
        );
        assert_eq!(link(None, "https://example.com"), LinkAction::Open);
        assert_eq!(link(None, "mailto:me@x.org"), LinkAction::Open);
        assert_eq!(link(None, "vscode://x"), LinkAction::Ask);
        assert_eq!(link(None, "smb://attacker/share"), LinkAction::Ask);
        for blocked in [
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "blob:https://example.com/123",
            "about:blank",
            "applescript://com.apple.scripteditor",
            "osascript:foo",
            "shortcuts://run-shortcut?name=evil",
            "x-man-page://ls",
            "scripteditor://foo",
            "x-apple.scripteditor://foo",
        ] {
            assert_eq!(link(None, blocked), LinkAction::Ignore, "{blocked}");
            assert_eq!(link(r, blocked), LinkAction::Ignore, "{blocked}");
        }
    }

    #[test]
    fn app_url_builds_local_and_remote_zed_urls() {
        assert_eq!(OpenApp::parse("zed").unwrap(), OpenApp::Zed);
        assert_eq!(OpenApp::parse(" ZED ").unwrap(), OpenApp::Zed);
        assert!(OpenApp::parse("vscode").is_err());

        let c = Config::parse(
            r#"
[wireguard.home]
private_key = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="
address = "10.0.10.2/32"
server_public_key = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI="
endpoint = "198.51.100.1:51820"

[[remote]]
name = "devbox"
host = "devbox"

[[remote]]
name = "userhost"
host = "alice@devbox.internal"

[[remote]]
name = "sshurl"
host = "ssh://alice@devbox.internal:2222"

[[remote]]
name = "sshurlslash"
host = "SSH://alice@devbox.internal:2222/"

[[remote]]
name = "ipv4"
host = "10.0.0.5"

[[remote]]
name = "ipv6bare"
host = "fd00::1"

[[remote]]
name = "ipv6user"
host = "alice@fd00::1"

[[remote]]
name = "ipv6bracket"
host = "[fd00::1]:2222"

[[remote]]
name = "tailnetonly"
tailnet = "box.tail1234.ts.net"

[[remote]]
name = "wgbox"
host = "alice@10.0.10.5"
wireguard = "home"
"#,
        )
        .unwrap();

        assert_eq!(
            app_url(&c, None, OpenApp::Zed, "file:///Users/nkl/proj").unwrap(),
            "zed://file/Users/nkl/proj"
        );
        assert_eq!(
            app_url(&c, None, OpenApp::Zed, "file://localhost/Users/nkl/proj").unwrap(),
            "zed://file/Users/nkl/proj"
        );
        assert_eq!(
            app_url(&c, Some("devbox"), OpenApp::Zed, "file:///work/repo").unwrap(),
            "zed://ssh/devbox/work/repo"
        );
        assert_eq!(
            app_url(&c, Some("userhost"), OpenApp::Zed, "file:///work/repo").unwrap(),
            "zed://ssh/alice@devbox.internal/work/repo"
        );
        assert_eq!(
            app_url(&c, Some("sshurl"), OpenApp::Zed, "file:///work/repo").unwrap(),
            "zed://ssh/alice@devbox.internal:2222/work/repo"
        );
        assert_eq!(
            app_url(&c, Some("sshurlslash"), OpenApp::Zed, "file:///work/repo").unwrap(),
            "zed://ssh/alice@devbox.internal:2222/work/repo"
        );
        assert_eq!(
            app_url(&c, Some("ipv4"), OpenApp::Zed, "file:///work/repo").unwrap(),
            "zed://ssh/10.0.0.5/work/repo"
        );
        assert_eq!(
            app_url(&c, Some("ipv6bare"), OpenApp::Zed, "file:///work/repo").unwrap(),
            "zed://ssh/[fd00::1]/work/repo"
        );
        assert_eq!(
            app_url(&c, Some("ipv6user"), OpenApp::Zed, "file:///work/repo").unwrap(),
            "zed://ssh/alice@[fd00::1]/work/repo"
        );
        assert_eq!(
            app_url(&c, Some("ipv6bracket"), OpenApp::Zed, "file:///work/repo").unwrap(),
            "zed://ssh/[fd00::1]:2222/work/repo"
        );

        // Special characters, unicode, and :line:col preservation.
        assert_eq!(
            app_url(
                &c,
                Some("devbox"),
                OpenApp::Zed,
                "file:///work/my%20dir/a%231%3F2%253/%E2%9C%93/%5Bx%5D/main.rs%3A42%3A10"
            )
            .unwrap(),
            "zed://ssh/devbox/work/my%20dir/a%231%3F2%253/%E2%9C%93/%5Bx%5D/main.rs:42:10"
        );

        // Errors.
        assert!(
            app_url(&c, Some("ghost"), OpenApp::Zed, "file:///work/repo")
                .unwrap_err()
                .contains("unknown remote host")
        );
        assert!(
            app_url(&c, Some("tailnetonly"), OpenApp::Zed, "file:///work/repo")
                .unwrap_err()
                .contains("no SSH host configured")
        );
        assert!(
            app_url(&c, Some("wgbox"), OpenApp::Zed, "file:///work/repo")
                .unwrap_err()
                .contains("WireGuard")
        );
        for bad_url in [
            "https://example.com/a",
            "file://evilhost/etc/passwd",
            "file://localhost",
            "file:///tmp/a?q=1",
            "file:///tmp/a#frag",
            "file:///tmp/a\nb",
            "file:///tmp/a\u{2028}b",
            "file:///tmp/a\u{202E}b",
            "file:///tmp/%00evil",
            "file:///tmp/%E2%80%AEevil",
            "file:///tmp/%FF",
            "file:///../attacker@evil.com/work",
            "file:///%2e%2e/attacker@evil.com/work",
            "file:///..%2Fattacker@evil.com/work",
            "file:///a/../../attacker@evil.com/work",
            "file:///./work",
            "file:///work/.",
            "file:///work/..",
            "",
        ] {
            assert!(
                app_url(&c, None, OpenApp::Zed, bad_url).is_err(),
                "expected error for {bad_url:?}"
            );
            assert!(
                app_url(&c, Some("devbox"), OpenApp::Zed, bad_url).is_err(),
                "expected remote error for {bad_url:?}"
            );
        }

        // Malicious/invalid SSH authorities fail closed without panicking on multi-byte UTF-8.
        for bad_host in [
            "devbox/evil",
            "devbox?x=1",
            "devbox#frag",
            "devbox\\evil",
            "dev box",
            "@devbox",
            "-oProxyCommand=evil",
            "-Jevil@devbox",
            "devbox:0",
            "devbox:99999",
            "[fd00::1]extra",
            "[not-ipv6]",
            "aééé",
            "😀😀",
            "séxxxx",
        ] {
            let mut bad_cfg = Config::default();
            bad_cfg.remote.push(thurm_config::RemoteConfig {
                name: "bad".into(),
                host: bad_host.into(),
                ..Default::default()
            });
            assert!(
                app_url(&bad_cfg, Some("bad"), OpenApp::Zed, "file:///work/repo").is_err(),
                "expected error for host {bad_host:?}"
            );
        }

        // Fallback SSH user starting with '-' also fails closed.
        let mut bad_user_cfg = Config::default();
        bad_user_cfg.remote.push(thurm_config::RemoteConfig {
            name: "baduser".into(),
            host: "devbox".into(),
            user: Some("-Jevil".into()),
            ..Default::default()
        });
        assert!(app_url(&bad_user_cfg, Some("baduser"), OpenApp::Zed, "file:///work/repo").is_err());
    }

    #[test]
    fn oauth_callback_port_detects_common_cli_and_nested_urls() {
        let ep = |port, at| CallbackEndpoint { port, at };
        // Real-world CLI OAuth patterns.
        assert_eq!(
            oauth_callback_endpoint(
                "https://claude.ai/oauth/authorize?code=true&redirect_uri=http%3A%2F%2Flocalhost%3A54321%2Fcallback&scope=user"
            ),
            Some(ep(54321, Loopback::Any))
        );
        assert_eq!(
            oauth_callback_endpoint(
                "https://auth.openai.com/oauth/authorize?response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"
            ),
            Some(ep(1455, Loopback::Any))
        );
        assert_eq!(
            oauth_callback_endpoint(
                "https://accounts.google.com/o/oauth2/auth?redirect_uri=http%3A%2F%2Flocalhost%3A8085%2F&response_type=code"
            ),
            Some(ep(8085, Loopback::Any))
        );
        // Canonical parameter names, case-insensitive keys.
        assert_eq!(
            oauth_callback_endpoint("https://example.com/auth?callback=http%3A%2F%2F127.0.0.1%3A9000%2Fcb"),
            Some(ep(9000, Loopback::V4))
        );
        assert_eq!(
            oauth_callback_endpoint("https://example.com/auth?CALLBACK_URL=https%3A%2F%2Flocalhost%3A8443%2Fcb"),
            Some(ep(8443, Loopback::Any))
        );
        // Generic redirect keys require strong OAuth evidence in the enclosing query
        // (`client_id` + OAuth `response_type`, PKCE `code_challenge` + method/`client_id`,
        // or OAuth 1.0a `oauth_token`).
        assert_eq!(
            oauth_callback_endpoint(
                "https://example.com/auth?client_id=cli&response_type=code&redirect=http%3A%2F%2Flocalhost%3A4001"
            ),
            Some(ep(4001, Loopback::Any))
        );
        assert_eq!(
            oauth_callback_endpoint(
                "https://example.com/auth?client_id=cli&response_type=code%20id_token&redirect_url=http%3A%2F%2Flocalhost%3A4002%2F"
            ),
            Some(ep(4002, Loopback::Any))
        );
        assert_eq!(
            oauth_callback_endpoint(
                "https://example.com/auth?code_challenge=abc&code_challenge_method=S256&return_to=http%3A%2F%2Flocalhost%3A4003%2Fdone"
            ),
            Some(ep(4003, Loopback::Any))
        );
        assert_eq!(
            oauth_callback_endpoint(
                "https://example.com/auth?client_id=cli&code_challenge=abc&continue=http%3A%2F%2Flocalhost%3A4004%2F"
            ),
            Some(ep(4004, Loopback::Any))
        );
        assert_eq!(
            oauth_callback_endpoint(
                "https://example.com/auth?next=http%3A%2F%2Flocalhost%3A4005%2F&oauth_token=req123"
            ),
            Some(ep(4005, Loopback::Any))
        );
        // Generic redirect keys WITHOUT strong OAuth evidence are ordinary web links, not OAuth callbacks.
        for ordinary in [
            "https://example.com/go?redirect=http%3A%2F%2Flocalhost%3A4001",
            "https://example.com/go?redirect_url=http%3A%2F%2Flocalhost%3A4002%2F",
            "https://example.com/login?return_to=http%3A%2F%2Flocalhost%3A4003%2Fdone",
            "https://example.com/login?continue=http%3A%2F%2Flocalhost%3A4004%2F",
            "https://example.com/login?next=http%3A%2F%2Flocalhost%3A4005%2F",
            "https://example.com/login?client_id=web&next=http%3A%2F%2Flocalhost%3A4006%2F",
            "https://example.com/login?response_type=code&next=http%3A%2F%2Flocalhost%3A4007%2F",
            "https://example.com/api?client_id=web&response_type=json&redirect=http%3A%2F%2Flocalhost%3A4008%2F",
            "https://example.com/api?code_challenge=abc&return_to=http%3A%2F%2Flocalhost%3A4009%2F",
            "https://example.com/api?callback=jsonpFn&next=http%3A%2F%2Flocalhost%3A4010%2F",
            "https://example.com/login?redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb&next=http%3A%2F%2Flocalhost%3A4011%2F",
        ] {
            assert_eq!(oauth_callback_endpoint(ordinary), None, "ordinary={ordinary}");
        }
        // Nested query inside absolute continue/return_to URL (e.g. Google ServiceLogin).
        assert_eq!(
            oauth_callback_endpoint(
                "https://accounts.google.com/ServiceLogin?continue=https%3A%2F%2Faccounts.google.com%2Fo%2Foauth2%2Fauth%3Fclient_id%3Dabc%26redirect_uri%3Dhttp%253A%252F%252Flocalhost%253A8085%252F"
            ),
            Some(ep(8085, Loopback::Any))
        );
        // Nested query inside relative `next` path (percent-encoded inner scheme).
        assert_eq!(
            oauth_callback_endpoint(
                "https://vercel.com/login?next=%2Foauth%2Fauthorize%3Fclient_id%3D123%26redirect_uri%3Dhttp%253A%252F%252F127.0.0.1%253A3456%252Fcb"
            ),
            Some(ep(3456, Loopback::V4))
        );
        // Relative wrapper whose decoded inner query contains a readable `http://` callback.
        assert_eq!(
            oauth_callback_endpoint(
                "https://idp.example.com/login?next=%2Foauth%2Fauthorize%3Fredirect_uri%3Dhttp%3A%2F%2Flocalhost%3A8080%2Fcb"
            ),
            Some(ep(8080, Loopback::Any))
        );
        // Network-path reference (`//...`) and backslash-prefixed relative wrappers are rejected.
        assert_eq!(
            oauth_callback_endpoint(
                "https://idp.example.com/login?next=%2F%2Fevil.com%2Foauth%3Fredirect_uri%3Dhttp%3A%2F%2Flocalhost%3A8080%2Fcb"
            ),
            None
        );
        assert_eq!(
            oauth_callback_endpoint(
                "https://idp.example.com/login?next=%2F%5Cevil.com%2Foauth%3Fredirect_uri%3Dhttp%3A%2F%2Flocalhost%3A8080%2Fcb"
            ),
            None
        );
        // Two levels of nesting still resolve (depth 2 <= MAX_OAUTH_NESTED_DEPTH).
        assert_eq!(
            oauth_callback_endpoint(
                "https://idp.example.com/step1?continue=https%3A%2F%2Fidp.example.com%2Fstep2%3Fnext%3Dhttps%253A%252F%252Fidp.example.com%252Foauth%253Fredirect_uri%253Dhttp%25253A%25252F%25252Flocalhost%25253A7777%25252Fcb"
            ),
            Some(ep(7777, Loopback::Any))
        );
    }

    #[test]
    fn oauth_callback_port_normalizes_loopback_and_rejects_invalid_targets() {
        for (cb, expected_port, expected_at) in [
            ("http://localhost:1/cb", 1, Loopback::Any),
            ("https://LOCALHOST:65535/cb", 65535, Loopback::Any),
            ("http://localhost.:8080/cb", 8080, Loopback::Any),
            ("http://app.localhost:3000/cb", 3000, Loopback::Any),
            ("https://a.b.LOCALHOST.:8443/cb", 8443, Loopback::Any),
            ("http://127.0.0.1:54321/cb", 54321, Loopback::V4),
            ("http://[::ffff:127.0.0.1]:4002/cb", 4002, Loopback::V4),
            ("http://[::ffff:7f00:1]:4004/cb", 4004, Loopback::V4),
            ("http://[::1]:4000/cb", 4000, Loopback::V6),
            ("https://[0:0:0:0:0:0:0:1]:4001/cb", 4001, Loopback::V6),
        ] {
            let encoded = cb
                .replace('%', "%25")
                .replace(':', "%3A")
                .replace('/', "%2F")
                .replace('[', "%5B")
                .replace(']', "%5D");
            let outer = format!("https://auth.example.com/authorize?redirect_uri={encoded}");
            assert_eq!(
                oauth_callback_endpoint(&outer),
                Some(CallbackEndpoint {
                    port: expected_port,
                    at: expected_at,
                }),
                "cb={cb}"
            );
        }

        // Recognized-but-unsupported loopback literals (non-127.0.0.1 in 127/8, or IPv4-mapped IPv6
        // outside 127.0.0.1) are rejected explicitly rather than opening a broken forward or
        // falling through.
        for unsupported_cb in [
            "http://127.0.0.2:8080/cb",
            "http://127.255.255.254:9090/cb",
            "http://[::ffff:127.12.34.56]:4003/cb",
            "http://[::ffff:7f00:2]:4005/cb",
        ] {
            let outer = format!(
                "https://auth.example.com/authorize?client_id=cli&response_type=code&redirect_uri={unsupported_cb}&next=http://localhost:3000/app"
            );
            assert_eq!(
                oauth_callback_endpoint(&outer),
                None,
                "expected None for unsupported loopback {unsupported_cb}"
            );
        }

        // Rejected: non-loopback, unspecified, missing/invalid port, non-http(s), userinfo, malformed.
        for bad_cb in [
            "http://localhost/cb",
            "https://localhost/cb",
            "http://localhost:/cb",
            "http://localhost:0/cb",
            "http://localhost:65536/cb",
            "http://localhost:+8080/cb",
            "http://localhost:8080:9090/cb",
            "http://0.0.0.0:8080/cb",
            "http://[::]:8080/cb",
            "http://[::ffff:0.0.0.0]:8080/cb",
            "http://[::ffff:192.168.1.1]:8080/cb",
            "http://localhost.evil.com:8080/cb",
            "http://127.0.0.1.evil.com:8080/cb",
            "http://notlocalhost:8080/cb",
            "http://.localhost:8080/cb",
            "http://a..localhost:8080/cb",
            "http://localhost..:8080/cb",
            "http://-bad.localhost:8080/cb",
            "http://bad-.localhost:8080/cb",
            "http://[127.0.0.1]:8080/cb",
            "http://[::1]extra:8080/cb",
            "http://user@localhost:8080/cb",
            "http://evil.com@localhost:8080/cb",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "ftp://localhost:21/cb",
            "ws://localhost:8080/cb",
            "data:text/html,hi",
            "not-a-url",
        ] {
            let outer = format!("https://auth.example.com/authorize?redirect_uri={bad_cb}");
            assert_eq!(oauth_callback_port(&outer), None, "expected None for {bad_cb}");
        }

        // Fragment is not query; unrecognized param ignored; malformed escapes / unsafe scalars ignored.
        assert_eq!(
            oauth_callback_port("https://auth.example.com/authorize#redirect_uri=http://localhost:8080/cb"),
            None
        );
        assert_eq!(
            oauth_callback_port("https://auth.example.com/authorize?other=http://localhost:8080/cb"),
            None
        );
        assert_eq!(
            oauth_callback_port("https://auth.example.com/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A8080%2F%00"),
            None
        );
        assert_eq!(
            oauth_callback_port("https://auth.example.com/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A8080%2F%FF"),
            None
        );
        assert_eq!(
            oauth_callback_port("https://auth.example.com/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A8080%2F%E2%80%AE"),
            None
        );
        assert_eq!(
            oauth_callback_port("https://auth.example.com/authorize?next=javascript:alert(1)?redirect_uri=http://localhost:8080"),
            None
        );
        assert_eq!(
            oauth_callback_port("https://auth.example.com/authorize?next=file:///tmp?redirect_uri=http://localhost:8080"),
            None
        );
        // Non-http(s) outer URL or direct loopback outer URL returns None.
        assert_eq!(
            oauth_callback_port("ftp://auth.example.com/a?redirect_uri=http://localhost:8080/cb"),
            None
        );
        assert_eq!(
            oauth_callback_port("http://localhost:5173/auth?redirect_uri=http://localhost:8080/cb"),
            None
        );
        assert_eq!(
            oauth_callback_port("http://localhost:99999/auth?redirect_uri=http://localhost:8080/cb"),
            None
        );
    }

    #[test]
    fn oauth_callback_port_resolves_multiple_params_deterministically() {
        // Agreeing duplicate params (same port and loopback family) succeed.
        assert_eq!(
            oauth_callback_endpoint(
                "https://auth.example.com/authorize?redirect_uri=http://localhost:54321/cb&callback=http://LOCALHOST:54321/cb"
            ),
            Some(CallbackEndpoint {
                port: 54321,
                at: Loopback::Any,
            })
        );
        // Conflicting loopback families on the same port are refused deterministically.
        assert_eq!(
            oauth_callback_endpoint(
                "https://auth.example.com/authorize?redirect_uri=http://127.0.0.1:54321/cb&callback=http://[::1]:54321/cb"
            ),
            None
        );
        // Canonical primary param (`redirect_uri`) takes precedence over secondary (`next`).
        assert_eq!(
            oauth_callback_endpoint(
                "https://auth.example.com/authorize?redirect_uri=http://localhost:54321/cb&next=http://localhost:3000/app"
            ),
            Some(CallbackEndpoint {
                port: 54321,
                at: Loopback::Any,
            })
        );
        // Conflicting primary params are refused deterministically (never guess).
        assert_eq!(
            oauth_callback_port(
                "https://auth.example.com/authorize?redirect_uri=http://localhost:54321/cb&callback=http://localhost:9999/cb"
            ),
            None
        );
        assert_eq!(
            oauth_callback_port(
                "https://auth.example.com/authorize?redirect_uri=http://localhost:54321/cb&redirect_uri=http://localhost:54322/cb"
            ),
            None
        );
        // Conflicting secondary params (with strong OAuth signal, no primary) are also refused.
        assert_eq!(
            oauth_callback_port(
                "https://auth.example.com/authorize?client_id=cli&response_type=code&continue=http://localhost:8080/a&next=http://localhost:9090/b"
            ),
            None
        );
        // Truncated query scan (> MAX_OAUTH_QUERY_PARAMS) discards all candidates so conflicting
        // parameters past the limit can never be silently ignored.
        let mut filler = String::new();
        for i in 0..MAX_OAUTH_QUERY_PARAMS {
            filler.push_str(&format!("&p{i}=1"));
        }
        let truncated_conflict = format!(
            "https://auth.example.com/authorize?redirect_uri=http://localhost:8080/cb{filler}&redirect_uri=http://localhost:9090/cb"
        );
        assert_eq!(oauth_callback_endpoint(&truncated_conflict), None);
        // Exact budget (MAX_OAUTH_QUERY_PARAMS pairs total) still completes cleanly.
        let mut exact_filler = String::new();
        for i in 0..(MAX_OAUTH_QUERY_PARAMS - 1) {
            exact_filler.push_str(&format!("&p{i}=1"));
        }
        let within_budget = format!(
            "https://auth.example.com/authorize?redirect_uri=http://localhost:8080/cb{exact_filler}"
        );
        assert_eq!(
            oauth_callback_endpoint(&within_budget),
            Some(CallbackEndpoint {
                port: 8080,
                at: Loopback::Any,
            })
        );
    }

    #[test]
    fn link_policy_returns_forward_callback_for_remote_oauth_urls_only() {
        let c = cfg("copy", HOSTS);
        let oauth = "https://claude.ai/oauth/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A54321%2Fcallback";
        let oauth_v6 = "https://claude.ai/oauth/authorize?redirect_uri=http%3A%2F%2F%5B%3A%3A1%5D%3A54321%2Fcallback";
        let oauth_v4 = "https://claude.ai/oauth/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A54321%2Fcallback";

        // Remote host with forwarding enabled -> ForwardCallback with validated loopback family.
        assert_eq!(
            link(&c, Some("devbox"), oauth),
            LinkAction::ForwardCallback {
                port: 54321,
                at: Loopback::Any,
            }
        );
        assert_eq!(
            link(&c, Some("devbox"), oauth_v6),
            LinkAction::ForwardCallback {
                port: 54321,
                at: Loopback::V6,
            }
        );
        assert_eq!(
            link(&c, Some("devbox"), oauth_v4),
            LinkAction::ForwardCallback {
                port: 54321,
                at: Loopback::V4,
            }
        );
        assert_eq!(
            serde_json::to_value(LinkAction::ForwardCallback {
                port: 54321,
                at: Loopback::Any,
            })
            .unwrap(),
            serde_json::json!({ "action": "forward_callback", "port": 54321 })
        );
        assert_eq!(
            serde_json::to_value(LinkAction::ForwardCallback {
                port: 54321,
                at: Loopback::V6,
            })
            .unwrap(),
            serde_json::json!({ "action": "forward_callback", "port": 54321, "at": "V6" })
        );
        // Ordinary remote links with `next=http://localhost:...` and no strong OAuth evidence remain Open.
        assert_eq!(
            link(
                &c,
                Some("devbox"),
                "https://docs.example.com/login?next=http%3A%2F%2Flocalhost%3A3000%2Fhome"
            ),
            LinkAction::Open
        );
        assert_eq!(
            link(
                &c,
                Some("devbox"),
                "https://app.example.com/login?client_id=web&next=http%3A%2F%2Flocalhost%3A3000%2Fhome"
            ),
            LinkAction::Open
        );
        // Config unreadable -> still forwards callback for remote host.
        assert_eq!(
            link_without_config(Some("devbox"), oauth),
            LinkAction::ForwardCallback {
                port: 54321,
                at: Loopback::Any,
            }
        );
        // Local host -> plain Open.
        assert_eq!(link(&c, None, oauth), LinkAction::Open);
        assert_eq!(link_without_config(None, oauth), LinkAction::Open);
        // Remote host with forward_links = false, direct mode, or unknown -> plain Open.
        let off = cfg(
            "copy",
            "[[remote]]\nname = \"devbox\"\nhost = \"devbox\"\nforward_links = false\n",
        );
        assert_eq!(link(&off, Some("devbox"), oauth), LinkAction::Open);
        let direct = cfg(
            "copy",
            "[[remote]]\nname = \"directbox\"\nhost = \"directbox\"\nmode = \"direct\"\n",
        );
        assert_eq!(link(&direct, Some("directbox"), oauth), LinkAction::Open);
        assert_eq!(link(&c, Some("gone"), oauth), LinkAction::Open);
        // Direct loopback outer URL keeps existing Forward behavior even with redirect_uri query.
        assert_eq!(
            link(
                &c,
                Some("devbox"),
                "http://localhost:5173/login?redirect_uri=http%3A%2F%2Flocalhost%3A54321%2Fcb"
            ),
            LinkAction::Forward { port: 5173 }
        );
        // Ambiguous conflicting callback ports fall back safely to plain Open (no arbitrary forward).
        assert_eq!(
            link(
                &c,
                Some("devbox"),
                "https://auth.example.com/oauth?redirect_uri=http://localhost:8080/a&callback=http://localhost:9090/b"
            ),
            LinkAction::Open
        );
    }
}
