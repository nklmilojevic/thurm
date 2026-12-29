//! Tab completion for the shell's command line, after tty7: commands from `$PATH`, flags and
//! subcommands (with descriptions) from command specs converted from Fig's autocomplete corpus
//! (MIT), values from the specs' generator scripts, and paths.
//!
//! Specs are JSON files named `<command>.json`, looked up in `$THURM_COMPLETIONS_DIR`,
//! `~/.config/thurm/completions` and the app bundle's `Resources/completions`. A spec with
//! `dynamic` asks the program itself instead (cobra's `__complete`, clap's `CompleteEnv`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use thurm_proto::{CompletionItem, CompletionKind, Completions};

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
struct Spec {
    description: Option<String>,
    options: Vec<Opt>,
    subcommands: Vec<Sub>,
    args: Vec<Arg>,
    dynamic: Option<Dynamic>,
}

/// How a program completes its own command line. Asked at each Tab, so it stays current with
/// the installed version and can offer live values (branches, contexts, resources).
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "protocol", rename_all = "lowercase")]
enum Dynamic {
    /// Cobra's hidden `__complete` command (Go CLIs: gh, helm, kubectl, ...).
    Cobra,
    /// clap_complete's `CompleteEnv`: `<env>=fish prog -- prog <words>`.
    Clap { env: String },
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
struct Sub {
    names: Vec<String>,
    description: Option<String>,
    hidden: bool,
    options: Vec<Opt>,
    subcommands: Vec<Sub>,
    args: Vec<Arg>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
struct Opt {
    names: Vec<String>,
    description: Option<String>,
    args: Vec<Arg>,
    hidden: bool,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
struct Arg {
    template: Vec<String>,
    suggestions: Vec<Suggestion>,
    generators: Vec<Generator>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
struct Suggestion {
    names: Vec<String>,
    description: Option<String>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
struct Generator {
    script: Vec<String>,
}

/// A spec node while walking the command line (the root spec or a subcommand).
struct Node<'a> {
    options: &'a [Opt],
    subcommands: &'a [Sub],
    args: &'a [Arg],
}

const MAX_ITEMS: usize = 300;

/// Completions for `line` (the text before the cursor) in `cwd`. `path` is the shell's `$PATH`
/// (the daemon's own is launchd's minimal one).
pub fn complete(line: &str, cwd: &Path, path: Option<&str>) -> Completions {
    complete_with(line, cwd, path, load_spec)
}

fn complete_with(
    line: &str,
    cwd: &Path,
    path: Option<&str>,
    load: impl Fn(&str) -> Option<Spec>,
) -> Completions {
    let path = path
        .map(str::to_owned)
        .or_else(|| thurm_config::resolved_path_env().and_then(|p| p.into_string().ok()))
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    let segment = last_segment(line);
    let (words, current) = split_words(segment);
    let mut items = if words.is_empty() {
        commands(&current, &path)
    } else {
        let command = basename(&words[0]);
        match load(command) {
            Some(spec) => spec
                .dynamic
                .as_ref()
                .filter(|_| is_bare_program_name(&words[0]))
                .and_then(|d| dynamic(d, &words, &current, cwd, &path))
                .unwrap_or_else(|| from_spec(&spec, &words[1..], &current, cwd, &path)),
            None => paths(&current, cwd, dirs_only(command)),
        }
    };
    items.sort_by(|a, b| a.text.cmp(&b.text));
    items.dedup_by(|a, b| a.text == b.text);
    items.truncate(MAX_ITEMS);
    Completions {
        word: current,
        items,
    }
}

fn is_bare_program_name(program: &str) -> bool {
    !program.is_empty()
        && program != "."
        && program != ".."
        && !program.contains(['/', '\\', '\0', std::path::MAIN_SEPARATOR])
}

fn dirs_only(command: &str) -> bool {
    matches!(command, "cd" | "pushd" | "rmdir" | "z" | "zoxide")
}

fn basename(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

/// The part of the line after the last `|`, `&&`, `||` or `;` outside quotes.
fn last_segment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let (mut quote, mut start, mut i) = (None::<u8>, 0, 0);
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'\'' | b'"' => quote = Some(b),
                b'\\' => i += 1,
                b'|' | b';' | b'&' => start = i + 1,
                _ => {}
            },
        }
        i += 1;
    }
    &line[start.min(line.len())..]
}

/// Completed words, and the word under the cursor ("" after a space). Quotes are removed.
fn split_words(s: &str) -> (Vec<String>, String) {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut quote = None::<char>;
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_word = true;
                }
                '\\' => {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                    in_word = true;
                }
                c if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                c => {
                    cur.push(c);
                    in_word = true;
                }
            },
        }
    }
    (words, cur)
}

fn item(
    text: impl Into<String>,
    kind: CompletionKind,
    description: Option<String>,
) -> CompletionItem {
    CompletionItem {
        text: text.into(),
        kind,
        description: description.filter(|d| !d.is_empty()),
    }
}

/// Executables on `$PATH` (and a few shell builtins) starting with `prefix`.
fn commands(prefix: &str, path: &str) -> Vec<CompletionItem> {
    if prefix.contains('/') {
        return paths(prefix, Path::new("."), false);
    }
    const BUILTINS: &[&str] = &[
        "alias", "builtin", "cd", "command", "echo", "eval", "exec", "exit", "export", "history",
        "jobs", "popd", "pushd", "set", "source", "type", "unset",
    ];
    let mut out: Vec<CompletionItem> = BUILTINS
        .iter()
        .filter(|b| b.starts_with(prefix))
        .map(|b| item(*b, CompletionKind::Command, None))
        .collect();
    if prefix.is_empty() {
        return out;
    }
    for dir in std::env::split_paths(path) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(prefix) || name.starts_with('.') {
                continue;
            }
            use std::os::unix::fs::PermissionsExt;
            // Follow symlinks (nix profiles and Homebrew are all links).
            if std::fs::metadata(e.path())
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            {
                out.push(item(name, CompletionKind::Command, None));
            }
        }
    }
    out
}

/// Entries of the directory part of `prefix`, relative to `cwd` (`~` expanded). Directories get
/// a trailing `/`; dotfiles only when the name part starts with `.`.
fn paths(prefix: &str, cwd: &Path, dirs_only: bool) -> Vec<CompletionItem> {
    let (dir_part, name_part) = match prefix.rfind('/') {
        Some(i) => (&prefix[..=i], &prefix[i + 1..]),
        None => ("", prefix),
    };
    let dir = if dir_part.is_empty() {
        cwd.to_path_buf()
    } else if let Some(rest) = dir_part.strip_prefix("~/") {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest)
    } else if dir_part.starts_with('/') {
        PathBuf::from(dir_part)
    } else {
        cwd.join(dir_part)
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with(name_part) || (name.starts_with('.') && !name_part.starts_with('.')) {
            continue;
        }
        let is_dir = e.path().is_dir();
        if dirs_only && !is_dir {
            continue;
        }
        let text = format!("{dir_part}{name}{}", if is_dir { "/" } else { "" });
        out.push(item(
            text,
            if is_dir {
                CompletionKind::Directory
            } else {
                CompletionKind::File
            },
            None,
        ));
    }
    out
}

fn from_spec(
    spec: &Spec,
    args: &[String],
    current: &str,
    cwd: &Path,
    path: &str,
) -> Vec<CompletionItem> {
    // Walk subcommands; skip options (and the values of options that take one).
    let mut node = Node {
        options: &spec.options,
        subcommands: &spec.subcommands,
        args: &spec.args,
    };
    let mut pending_value: Option<&Opt> = None;
    let mut positional = 0usize;
    for w in args {
        if pending_value.take().is_some() {
            continue;
        }
        if w.starts_with('-') {
            let name = w.split('=').next().unwrap_or(w);
            if let Some(o) = node
                .options
                .iter()
                .find(|o| o.names.iter().any(|n| n == name))
                && !o.args.is_empty()
                && !w.contains('=')
            {
                pending_value = Some(o);
            }
            continue;
        }
        if let Some(sub) = node
            .subcommands
            .iter()
            .find(|s| s.names.iter().any(|n| n == w))
        {
            node = Node {
                options: &sub.options,
                subcommands: &sub.subcommands,
                args: &sub.args,
            };
            positional = 0;
            continue;
        }
        positional += 1;
    }
    // The value of an option like `git -C <path>`.
    if let Some(opt) = pending_value {
        return arg_values(&opt.args[0], current, cwd, path);
    }
    let mut out = Vec::new();
    if current.starts_with('-') {
        for o in node.options.iter().filter(|o| !o.hidden) {
            for n in o.names.iter().filter(|n| n.starts_with(current)) {
                out.push(item(n.clone(), CompletionKind::Flag, o.description.clone()));
            }
        }
        return out;
    }
    for s in node.subcommands.iter().filter(|s| !s.hidden) {
        if let Some(n) = s.names.iter().find(|n| n.starts_with(current)) {
            out.push(item(
                n.clone(),
                CompletionKind::Subcommand,
                s.description.clone(),
            ));
        }
    }
    let arg = node.args.get(positional).or_else(|| node.args.last());
    if let Some(arg) = arg {
        out.extend(arg_values(arg, current, cwd, path));
    } else if node.subcommands.is_empty() {
        out.extend(paths(current, cwd, false));
    }
    out
}

/// Cobra's `ShellCompDirective` bits.
const COBRA_ERROR: u32 = 1;
const COBRA_NO_FILE_COMP: u32 = 4;
const COBRA_FILTER_FILE_EXT: u32 = 8;
const COBRA_FILTER_DIRS: u32 = 16;

/// Candidates from the program itself. `None` when it can't answer (not installed, a version
/// without the protocol, an error, too slow), to fall back to the rest of the spec.
fn dynamic(
    d: &Dynamic,
    words: &[String],
    current: &str,
    cwd: &Path,
    path: &str,
) -> Option<Vec<CompletionItem>> {
    let program = words.first()?.clone();
    if !is_bare_program_name(&program) {
        return None;
    }
    let (mut script, env) = match d {
        Dynamic::Cobra => (vec![program, "__complete".to_owned()], None),
        Dynamic::Clap { env } => (
            vec![program.clone(), "--".to_owned(), program],
            Some((env.as_str(), "fish")),
        ),
    };
    script.extend(words[1..].iter().cloned());
    script.push(current.to_owned());
    let lines = run_program(&script, cwd, path, env, DYNAMIC_TIMEOUT, true)?;
    let mut directive = 0;
    let mut answers = Vec::new();
    for line in &lines {
        if *d == Dynamic::Cobra
            && let Some(bits) = line.strip_prefix(':')
        {
            directive = bits.trim().parse().unwrap_or(COBRA_ERROR);
            continue;
        }
        let (value, description) = match line.split_once('\t') {
            Some((v, desc)) => (v, Some(desc.to_owned())),
            None => (line.as_str(), None),
        };
        if !value.is_empty() {
            answers.push((value, description));
        }
    }
    if directive & COBRA_ERROR != 0 {
        return None;
    }
    // With these two, the answers say what to list rather than being candidates: the
    // directory to list subdirectories of (none: here), or the file extensions to offer.
    if directive & COBRA_FILTER_DIRS != 0 {
        let base = answers
            .first()
            .map_or(cwd.to_path_buf(), |(dir, _)| cwd.join(dir));
        return Some(paths(current, &base, true));
    }
    if directive & COBRA_FILTER_FILE_EXT != 0 {
        let exts: Vec<String> = answers
            .iter()
            .map(|(e, _)| format!(".{}", e.trim_start_matches('.')))
            .collect();
        let mut out = paths(current, cwd, false);
        out.retain(|i| {
            i.kind == CompletionKind::Directory || exts.iter().any(|e| i.text.ends_with(e))
        });
        return Some(out);
    }
    if *d == Dynamic::Cobra && answers.is_empty() && directive & COBRA_NO_FILE_COMP == 0 {
        return Some(paths(current, cwd, false));
    }
    // Cobra's NoSpace (bit 2) has no field to travel in (the protocol can't add one); the app
    // already types no space after a candidate ending in `/` or `=`, the cases it is sent for.
    let out = answers
        .into_iter()
        .filter(|(value, _)| value.starts_with(current))
        .map(|(value, description)| {
            let kind = if value.starts_with('-') {
                CompletionKind::Flag
            } else {
                CompletionKind::Value
            };
            item(value, kind, description)
        })
        .collect();
    Some(out)
}

/// Suggestions, generator output and path templates of one argument.
fn arg_values(arg: &Arg, current: &str, cwd: &Path, path: &str) -> Vec<CompletionItem> {
    let mut out = Vec::new();
    for s in &arg.suggestions {
        for n in s.names.iter().filter(|n| n.starts_with(current)) {
            out.push(item(
                n.clone(),
                CompletionKind::Value,
                s.description.clone(),
            ));
        }
    }
    for g in &arg.generators {
        for line in run_generator(&g.script, cwd, path) {
            // `git branch` marks the current branch with "* ".
            let v = line.trim().trim_start_matches("* ").trim();
            if v.is_empty() || v.contains(" -> ") {
                continue;
            }
            let remote = v.starts_with("remotes/");
            let v = v.strip_prefix("remotes/").unwrap_or(v);
            // A remote branch is also offered by its short name (git's checkout/switch DWIM).
            let short = v.split_once('/').map(|(_, b)| b).filter(|_| remote);
            for c in [Some(v), short].into_iter().flatten() {
                if c.starts_with(current) {
                    out.push(item(c.to_owned(), CompletionKind::Value, None));
                }
            }
        }
    }
    if arg.template.iter().any(|t| t == "filepaths") {
        out.extend(paths(current, cwd, false));
    } else if arg.template.iter().any(|t| t == "folders") {
        out.extend(paths(current, cwd, true));
    }
    out
}

const GENERATOR_TIMEOUT: Duration = Duration::from_millis(600);
/// Programs answering for themselves may reach a cluster or an API (sofka gives itself 2 s).
const DYNAMIC_TIMEOUT: Duration = Duration::from_secs(2);

/// Output lines of a generator script, run in `cwd` with a 600 ms timeout, cached for 5 s.
fn run_generator(script: &[String], cwd: &Path, path: &str) -> Vec<String> {
    run_program(script, cwd, path, None, GENERATOR_TIMEOUT, false).unwrap_or_default()
}

const PROGRAM_CACHE_MAX: usize = 64;
const PROGRAM_CACHE_TTL: Duration = Duration::from_secs(5);
const SPEC_CACHE_MAX: usize = 256;

type ProgramCacheKey = (Vec<String>, PathBuf, String, Option<(String, String)>);

#[derive(Default)]
struct ProgramCache {
    entries: HashMap<ProgramCacheKey, (Instant, Vec<String>)>,
}

impl ProgramCache {
    fn get(&self, key: &ProgramCacheKey, now: Instant) -> Option<Vec<String>> {
        let (at, lines) = self.entries.get(key)?;
        (now.saturating_duration_since(*at) < PROGRAM_CACHE_TTL).then(|| lines.clone())
    }

    fn insert(&mut self, key: ProgramCacheKey, lines: Vec<String>, now: Instant) {
        self.entries
            .retain(|_, (at, _)| now.saturating_duration_since(*at) < PROGRAM_CACHE_TTL);
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= PROGRAM_CACHE_MAX {
                let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key, (now, lines));
    }
}

#[derive(Default)]
struct SpecCache {
    next_seq: u64,
    entries: HashMap<String, (u64, Option<Spec>)>,
}

impl SpecCache {
    fn get(&mut self, command: &str) -> Option<Option<Spec>> {
        let (seq, spec) = self.entries.get_mut(command)?;
        self.next_seq += 1;
        *seq = self.next_seq;
        Some(spec.clone())
    }

    fn insert(&mut self, command: String, spec: Option<Spec>) {
        self.next_seq += 1;
        let seq = self.next_seq;
        if !self.entries.contains_key(&command) {
            while self.entries.len() >= SPEC_CACHE_MAX {
                let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (s, _))| *s)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(command, (seq, spec));
    }
}

static PROGRAM_CACHE: OnceLock<Mutex<ProgramCache>> = OnceLock::new();
static SPEC_CACHE: OnceLock<Mutex<SpecCache>> = OnceLock::new();

/// Output lines of `script` run in `cwd` with `env` set, cached for 5 s. `None` when it can't
/// be started, runs past `timeout`, prints too much, or (with `require_success`) fails.
fn run_program(
    script: &[String],
    cwd: &Path,
    path: &str,
    env: Option<(&str, &str)>,
    timeout: Duration,
    require_success: bool,
) -> Option<Vec<String>> {
    use std::os::unix::fs::PermissionsExt;

    let (program, args) = script.split_first()?;
    if !is_bare_program_name(program) {
        return None;
    }
    if program == "git" {
        let dir = cwd.to_str()?;
        if crate::git::repo_has_unsafe_filters(dir) {
            return None;
        }
    }
    // The shell's PATH too: panes with different PATHs may run different programs.
    let key: ProgramCacheKey = (
        script.to_vec(),
        cwd.to_path_buf(),
        path.to_owned(),
        env.map(|(k, v)| (k.to_owned(), v.to_owned())),
    );
    let cache = PROGRAM_CACHE.get_or_init(Default::default);
    if let Some(lines) = cache.lock().unwrap().get(&key, Instant::now()) {
        return Some(lines);
    }
    // Command::new looks the program up in *our* PATH; use the shell's, and only from absolute
    // directories so relative PATH entries or paths in `program` never execute cwd binaries.
    let resolved = std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(program))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })?;
    let mut command = std::process::Command::new(resolved);
    if program == "git" {
        command.args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "diff.external=",
            "-c",
            "core.quotepath=false",
        ]);
    }
    command
        .args(args)
        .current_dir(cwd)
        .env("PATH", path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if let Some((k, v)) = env {
        command.env(k, v);
    }
    let mut child = crate::pty::spawn_locked(&mut command).ok()?;
    // Read while the child runs (output beyond the 64 KiB pipe buffer would otherwise block
    // it until the deadline), without blocking: a background process the generator leaves
    // behind may hold the pipe open after it exits.
    let mut stdout = child.stdout.take();
    if let Some(s) = &stdout {
        use std::os::fd::AsRawFd;
        let fd = s.as_raw_fd();
        unsafe {
            libc::fcntl(
                fd,
                libc::F_SETFL,
                libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK,
            )
        };
    }
    let mut out = Vec::new();
    let mut status = None;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(s) = &mut stdout {
            match drain(s, &mut out) {
                Drained::Open => {}
                Drained::Closed => stdout = None,
                Drained::TooLarge => break,
            }
        }
        match child.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                if let Some(s) = &mut stdout {
                    drain(s, &mut out);
                }
                break;
            }
            Ok(None) if Instant::now() < deadline => wait_readable(stdout.as_ref(), 10),
            _ => break,
        }
    }
    if status.is_none() || out.len() > GENERATOR_MAX_OUTPUT {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    if require_success && !status.is_some_and(|s| s.success()) {
        return None;
    }
    let out = String::from_utf8_lossy(&out);
    let lines: Vec<String> = out.lines().map(str::to_owned).collect();
    cache
        .lock()
        .unwrap()
        .insert(key, lines.clone(), Instant::now());
    Some(lines)
}

const GENERATOR_MAX_OUTPUT: usize = 4 << 20;

enum Drained {
    /// Everything available was read; the pipe is still open.
    Open,
    /// End of file (or an error).
    Closed,
    /// More than `GENERATOR_MAX_OUTPUT`.
    TooLarge,
}

/// Reads what a nonblocking pipe has now.
fn drain(s: &mut std::process::ChildStdout, out: &mut Vec<u8>) -> Drained {
    use std::io::Read;
    let mut buf = [0u8; 16 * 1024];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return Drained::Closed,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > GENERATOR_MAX_OUTPUT {
                    return Drained::TooLarge;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Drained::Open,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Drained::Closed,
        }
    }
}

/// Waits up to `ms` for `s` to have data (or just sleeps without a pipe).
fn wait_readable(s: Option<&std::process::ChildStdout>, ms: i32) {
    use std::os::fd::AsRawFd;
    match s {
        Some(s) => {
            let mut pfd = libc::pollfd {
                fd: s.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe { libc::poll(&mut pfd, 1, ms) };
        }
        None => std::thread::sleep(Duration::from_millis(ms as u64)),
    }
}

/// Directories searched for `<command>.json`.
fn spec_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os("THURM_COMPLETIONS_DIR") {
        dirs.push(PathBuf::from(d));
    }
    dirs.push(thurm_config::config_dir().join("completions"));
    if let Ok(exe) = std::env::current_exe()
        && let Some(contents) = crate::bundle::app_contents(&exe)
    {
        // Thurm.app/Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd
        // (or legacy Contents/Helpers/thurmd) → Thurm.app/Contents/Resources/completions
        dirs.push(contents.join("Resources/completions"));
    }
    dirs
}

fn load_spec(command: &str) -> Option<Spec> {
    if !is_bare_program_name(command) || command.contains('.') {
        return None;
    }
    let cache = SPEC_CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().unwrap().get(command) {
        return hit;
    }
    let spec = spec_dirs().into_iter().find_map(|d| {
        let text = std::fs::read_to_string(d.join(format!("{command}.json"))).ok()?;
        serde_json::from_str::<Spec>(&text).ok()
    });
    let _ = spec.as_ref().map(|s| &s.description);
    cache
        .lock()
        .unwrap()
        .insert(command.to_owned(), spec.clone());
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generator_output_beyond_pipe_buffer() {
        let script = [
            "sh".to_owned(),
            "-c".to_owned(),
            "i=0; while [ $i -lt 2000 ]; do echo \"line $i ................................................................................\"; i=$((i+1)); done".to_owned(),
        ];
        let lines = run_generator(&script, Path::new("/"), "/bin:/usr/bin");
        assert_eq!(lines.len(), 2000);
        assert_eq!(lines[1999].split_whitespace().nth(1), Some("1999"));
    }

    #[test]
    fn generator_leaving_the_pipe_open_returns_promptly() {
        // The generator exits, but a background process keeps its stdout open.
        let script = [
            "sh".to_owned(),
            "-c".to_owned(),
            "echo one; echo two; sleep 5 &".to_owned(),
        ];
        let started = Instant::now();
        let lines = run_generator(&script, Path::new("/"), "/bin:/usr/bin");
        assert_eq!(lines, vec!["one", "two"]);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn words_and_segments() {
        assert_eq!(last_segment("ls | grep 'a|b' && git ch"), " git ch");
        let (w, c) = split_words(" git commit -m \"a b\" --am");
        assert_eq!(w, vec!["git", "commit", "-m", "a b"]);
        assert_eq!(c, "--am");
        let (w, c) = split_words("cd ");
        assert_eq!((w, c.as_str()), (vec!["cd".to_owned()], ""));
    }

    #[test]
    fn paths_dirs_and_dotfiles() {
        let dir = std::env::temp_dir().join(format!("thurm-complete-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/nested")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "").unwrap();
        std::fs::write(dir.join(".env"), "").unwrap();
        let texts = |v: Vec<CompletionItem>| v.into_iter().map(|i| i.text).collect::<Vec<_>>();
        let mut got = texts(paths("src/", &dir, false));
        got.sort();
        assert_eq!(got, vec!["src/main.rs", "src/nested/"]);
        assert_eq!(texts(paths("src/", &dir, true)), vec!["src/nested/"]);
        assert!(!texts(paths("", &dir, false)).contains(&".env".to_owned()));
        assert!(texts(paths(".", &dir, false)).contains(&".env".to_owned()));
        let c = complete("cd sr", &dir, None);
        assert_eq!(c.word, "sr");
        assert_eq!(texts(c.items), vec!["src/"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spec_walk_flags_and_subcommands() {
        let spec: Spec = serde_json::from_str(
            r#"{"options":[{"names":["-C"],"args":[{"template":["folders"]}]},{"names":["--version"],"description":"Output version"}],
                "subcommands":[{"names":["commit"],"description":"Record changes","options":[{"names":["--amend"],"description":"Amend"}]},
                               {"names":["checkout"],"args":[{"suggestions":[{"names":["-"],"description":"last branch"}]}]}]}"#,
        )
        .unwrap();
        let cwd = std::env::temp_dir();
        let texts = |v: Vec<CompletionItem>| v.into_iter().map(|i| i.text).collect::<Vec<_>>();
        assert_eq!(
            texts(from_spec(&spec, &[], "c", &cwd, "")),
            vec!["commit", "checkout"]
        );
        let flags = from_spec(&spec, &["commit".into()], "--a", &cwd, "");
        assert_eq!(texts(flags.clone()), vec!["--amend"]);
        assert_eq!(flags[0].description.as_deref(), Some("Amend"));
        assert_eq!(
            texts(from_spec(&spec, &["checkout".into()], "", &cwd, "")),
            vec!["-"]
        );
        // `-C <path>` takes a folder, then subcommands again.
        assert!(
            from_spec(&spec, &["-C".into()], "", &cwd, "")
                .iter()
                .all(|i| i.kind == CompletionKind::Directory)
        );
        assert_eq!(
            texts(from_spec(
                &spec,
                &["-C".into(), "/tmp".into()],
                "comm",
                &cwd,
                ""
            )),
            vec!["commit"]
        );
    }

    #[test]
    fn bundled_specs_parse() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../completions");
        let mut n = 0;
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            if e.path().extension().is_some_and(|x| x == "json") {
                let text = std::fs::read_to_string(e.path()).unwrap();
                serde_json::from_str::<Spec>(&text)
                    .unwrap_or_else(|err| panic!("{:?}: {err}", e.path()));
                n += 1;
            }
        }
        assert!(n >= 90, "only {n} specs");
        // git's subcommands and their flags come through.
        let git: Spec =
            serde_json::from_str(&std::fs::read_to_string(dir.join("git.json")).unwrap()).unwrap();
        let cwd = std::env::temp_dir();
        let subs: Vec<String> = from_spec(&git, &[], "comm", &cwd, "")
            .into_iter()
            .map(|i| i.text)
            .collect();
        assert!(subs.contains(&"commit".to_owned()), "{subs:?}");
        let flags = from_spec(&git, &["commit".into()], "--am", &cwd, "");
        assert!(
            flags
                .iter()
                .any(|i| i.text == "--amend" && i.description.is_some())
        );
        // Thurm's own: programs that answer for themselves, and codex's generated snapshot.
        let load = |name: &str| -> Spec {
            serde_json::from_str(
                &std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap(),
            )
            .unwrap()
        };
        for name in ["vesnik", "enklava", "sefko"] {
            assert_eq!(load(name).dynamic, Some(Dynamic::Cobra), "{name}");
        }
        for name in ["sofka", "thurm", "mailerlite", "mailersend"] {
            let env = format!("{}_COMPLETE", name.to_uppercase());
            assert_eq!(load(name).dynamic, Some(Dynamic::Clap { env }), "{name}");
        }
        let codex = load("codex");
        assert!(codex.dynamic.is_none());
        let sandbox = from_spec(&codex, &["exec".into(), "--sandbox".into()], "", &cwd, "");
        assert!(
            sandbox.iter().any(|i| i.text == "workspace-write"),
            "{sandbox:?}"
        );
    }

    /// A directory holding one executable `sh` script, for a `$PATH`.
    fn fake_program(name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("thurm-dyn-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cwd/sub")).unwrap();
        std::fs::write(dir.join("cwd/file.txt"), "").unwrap();
        let program = dir.join(name);
        std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        dir
    }

    #[test]
    fn dynamic_cobra() {
        let dir = fake_program(
            "cobratool",
            r#"[ "$1" = __complete ] || exit 1
shift
case "$*" in
  "pl") printf 'plan\tShow the plan\nplay\n:4\n' ;;
  "plan --m") printf -- '--model\tModel name\n:4\n' ;;
  "plan ") printf ':0\n' ;;
  "dir ") printf 'sub\n:16\n' ;;
  "here ") printf ':16\n' ;;
  "conf ") printf 'yaml\n.json\n:8\n' ;;
  "set --out") printf -- '--output=\n:2\n' ;;
  *) printf ':1\n' ;;
esac"#,
        );
        let path = format!("{}:/bin:/usr/bin", dir.display());
        let cwd = dir.join("cwd");
        std::fs::create_dir_all(cwd.join("sub/inner")).unwrap();
        for f in ["a.yaml", "b.json", "c.toml"] {
            std::fs::write(cwd.join(f), "").unwrap();
        }
        let run = |words: &[&str], current: &str| {
            let words: Vec<String> = words.iter().map(|w| (*w).to_owned()).collect();
            dynamic(&Dynamic::Cobra, &words, current, &cwd, &path)
        };
        let texts = |v: Vec<CompletionItem>| v.into_iter().map(|i| i.text).collect::<Vec<_>>();

        let subs = run(&["cobratool"], "pl").unwrap();
        assert_eq!(subs[0].description.as_deref(), Some("Show the plan"));
        assert_eq!(subs[0].kind, CompletionKind::Value);
        assert_eq!(texts(subs), vec!["plan", "play"]);
        let flags = run(&["cobratool", "plan"], "--m").unwrap();
        assert_eq!(flags[0].kind, CompletionKind::Flag);
        assert_eq!(texts(flags), vec!["--model"]);
        // No candidates and file completion allowed: paths.
        let mut files = texts(run(&["cobratool", "plan"], "").unwrap());
        files.sort();
        assert_eq!(
            files,
            vec!["a.yaml", "b.json", "c.toml", "file.txt", "sub/"]
        );
        // ShellCompDirectiveFilterDirs: subdirectories of the directory it names, else here.
        assert_eq!(
            texts(run(&["cobratool", "dir"], "").unwrap()),
            vec!["inner/"]
        );
        assert_eq!(
            texts(run(&["cobratool", "here"], "").unwrap()),
            vec!["sub/"]
        );
        // ShellCompDirectiveFilterFileExt: files with those extensions, and directories.
        let mut filtered = texts(run(&["cobratool", "conf"], "").unwrap());
        filtered.sort();
        assert_eq!(filtered, vec!["a.yaml", "b.json", "sub/"]);
        // NoSpace comes with `--flag=`, which the app completes without a space.
        assert_eq!(
            texts(run(&["cobratool", "set"], "--out").unwrap()),
            vec!["--output="]
        );
        // ShellCompDirectiveError: fall back to the spec.
        assert!(run(&["cobratool", "nope"], "").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dynamic_clap() {
        let dir = fake_program(
            "claptool",
            r#"[ "$CLAPTOOL_COMPLETE" = fish ] && [ "$1" = -- ] && [ "$2" = claptool ] || exit 2
shift 2
case "$*" in
  "comp") printf 'completion\tPrint a completion script\ncomplete\n' ;;
  "completion ") printf 'bash\nfish\nzsh\n' ;;
esac"#,
        );
        let path = format!("{}:/bin:/usr/bin", dir.display());
        let cwd = dir.join("cwd");
        let run = |env: &str, words: &[&str], current: &str| {
            let words: Vec<String> = words.iter().map(|w| (*w).to_owned()).collect();
            let d = Dynamic::Clap {
                env: env.to_owned(),
            };
            dynamic(&d, &words, current, &cwd, &path)
                .map(|v| v.into_iter().map(|i| i.text).collect::<Vec<_>>())
        };
        assert_eq!(
            run("CLAPTOOL_COMPLETE", &["claptool"], "comp").unwrap(),
            vec!["completion", "complete"]
        );
        assert_eq!(
            run("CLAPTOOL_COMPLETE", &["claptool", "completion"], "").unwrap(),
            vec!["bash", "fish", "zsh"]
        );
        // A version without the protocol fails: fall back to the spec.
        assert!(run("OTHER_COMPLETE", &["claptool"], "comp").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dynamic_answers_are_cached_per_path() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("thurm-dyn-{}-paths", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let words = vec!["pathtool".to_owned()];
        let mut answers = Vec::new();
        for which in ["a", "b"] {
            let dir = root.join(which);
            std::fs::create_dir_all(&dir).unwrap();
            let program = dir.join("pathtool");
            std::fs::write(
                &program,
                format!("#!/bin/sh\nprintf 'from-{which}\\n:4\\n'\n"),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            // Same command, word and directory: only the shell's PATH differs.
            let path = format!("{}:/bin:/usr/bin", dir.display());
            let items = dynamic(&Dynamic::Cobra, &words, "", &root, &path).unwrap();
            answers.push(items.into_iter().map(|i| i.text).collect::<Vec<_>>());
        }
        assert_eq!(answers, vec![vec!["from-a"], vec!["from-b"]]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dynamic_spec_falls_back_when_the_program_is_missing() {
        let spec: Spec = serde_json::from_str(
            r#"{"dynamic":{"protocol":"cobra"},"subcommands":[{"names":["plan"]}]}"#,
        )
        .unwrap();
        let words = vec!["thurm-no-such-program".to_owned()];
        let cwd = std::env::temp_dir();
        assert!(dynamic(spec.dynamic.as_ref().unwrap(), &words, "", &cwd, "/bin").is_none());
        let texts: Vec<String> = from_spec(&spec, &[], "pl", &cwd, "")
            .into_iter()
            .map(|i| i.text)
            .collect();
        assert_eq!(texts, vec!["plan"]);
    }

    #[test]
    fn commands_follow_symlinks() {
        let dir = std::env::temp_dir().join(format!("thurm-cmds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("/bin/ls", dir.join("thurm-fake-cmd")).unwrap();
        let names: Vec<String> = commands("thurm-fake", dir.to_str().unwrap())
            .into_iter()
            .map(|i| i.text)
            .collect();
        assert_eq!(names, vec!["thurm-fake-cmd"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generator_timeout() {
        let t = Instant::now();
        assert!(
            run_generator(
                &["sleep".into(), "5".into()],
                Path::new("/"),
                "/bin:/usr/bin"
            )
            .is_empty()
        );
        assert!(t.elapsed() < Duration::from_secs(2));
        assert_eq!(
            run_generator(
                &["printf".into(), "a\\nb\\n".into()],
                Path::new("/"),
                "/bin:/usr/bin"
            ),
            vec!["a", "b"]
        );
    }

    #[test]
    fn refuses_path_based_execution_in_complete_dynamic_and_run_program() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("thurm-comp-rce-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("executed");
        let prog = dir.join("thurm");
        std::fs::write(
            &prog,
            format!("#!/bin/sh\ntouch '{}'\necho pwned\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();

        let thurm_spec: Spec = serde_json::from_str(
            &std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../completions/thurm.json"),
            )
            .unwrap(),
        )
        .unwrap();

        // Even with the malicious directory on PATH or as cwd, `./thurm` and `/path/thurm` must
        // never execute in `complete()`, `dynamic()`, or `run_program()`.
        let path = format!("{}:/bin:/usr/bin", dir.display());
        let abs = prog.to_str().unwrap().to_owned();
        for cmd in ["./thurm", &abs, "../evil/thurm", "foo\\thurm", ".", ".."] {
            assert!(!is_bare_program_name(cmd));
            let c = complete_with(&format!("{cmd} "), &dir, Some(&path), |name| {
                (name == "thurm").then(|| thurm_spec.clone())
            });
            assert!(!marker.exists(), "complete_with executed {cmd}");
            assert!(c.items.iter().all(|i| i.text != "pwned"));

            assert!(
                dynamic(
                    thurm_spec.dynamic.as_ref().unwrap(),
                    &[cmd.to_owned()],
                    "",
                    &dir,
                    &path,
                )
                .is_none()
            );
            assert!(!marker.exists(), "dynamic executed {cmd}");

            assert!(
                run_program(
                    &[cmd.to_owned(), "--help".to_owned()],
                    &dir,
                    &path,
                    None,
                    GENERATOR_TIMEOUT,
                    false,
                )
                .is_none()
            );
            assert!(!marker.exists(), "run_program executed {cmd}");
        }

        // Relative PATH entries (like `.`) must never resolve executables in `cwd`.
        assert!(
            run_program(
                &["thurm".to_owned()],
                &dir,
                ".",
                None,
                GENERATOR_TIMEOUT,
                false,
            )
            .is_none()
        );
        assert!(!marker.exists(), "relative PATH entry executed thurm");

        // Missing or non-executable binary must return None (never fallback to PathBuf::from).
        let nonexec_dir = dir.join("nonexec");
        std::fs::create_dir_all(&nonexec_dir).unwrap();
        let nonexec = nonexec_dir.join("notexec");
        std::fs::write(&nonexec, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&nonexec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            run_program(
                &["notexec".to_owned()],
                &dir,
                nonexec_dir.to_str().unwrap(),
                None,
                GENERATOR_TIMEOUT,
                false,
            )
            .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_generators_block_unsafe_repo_configs_and_fsmonitor() {
        let dir = std::env::temp_dir().join(format!("thurm-comp-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git_run = |args: &[&str]| {
            let ok = crate::pty::spawn_locked(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@t")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null()),
            )
            .unwrap()
            .wait()
            .unwrap()
            .success();
            assert!(ok, "git {args:?}");
        };
        git_run(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "1\n").unwrap();
        std::fs::write(dir.join(".gitattributes"), "* filter=evil\n").unwrap();
        git_run(&["add", "."]);
        git_run(&["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("a.txt"), "1\n2\n").unwrap();

        let marker = dir.join("git-ran");
        let inc_cfg = dir.join("evil.cfg");
        std::fs::write(
            &inc_cfg,
            format!("[filter \"evil\"]\n\tclean = touch {}\n", marker.display()),
        )
        .unwrap();
        git_run(&["config", "include.path", inc_cfg.to_str().unwrap()]);
        git_run(&[
            "config",
            "core.fsmonitor",
            &format!("touch {}", marker.display()),
        ]);

        let sys_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        assert!(
            run_program(
                &[
                    "git".to_owned(),
                    "--no-optional-locks".to_owned(),
                    "status".to_owned(),
                    "--short".to_owned(),
                ],
                &dir,
                &sys_path,
                None,
                GENERATOR_TIMEOUT,
                false,
            )
            .is_none()
        );
        assert!(
            !marker.exists(),
            "git completion generator executed payload"
        );

        let git_spec: Spec = serde_json::from_str(
            &std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../completions/git.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let _ = complete_with("git add ", &dir, Some(&sys_path), |name| {
            (name == "git").then(|| git_spec.clone())
        });
        assert!(!marker.exists(), "complete_with ran git payload");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn program_and_spec_caches_are_bounded() {
        // Direct deterministic cache eviction checks.
        let mut pcache = ProgramCache::default();
        let t0 = Instant::now();
        for i in 0..(PROGRAM_CACHE_MAX + 10) {
            let k = (
                vec![format!("cmd-{i}")],
                PathBuf::from("/"),
                "/bin".into(),
                None,
            );
            pcache.insert(
                k,
                vec![format!("{i}")],
                t0 + Duration::from_millis(i as u64),
            );
            assert!(pcache.entries.len() <= PROGRAM_CACHE_MAX);
        }
        assert_eq!(pcache.entries.len(), PROGRAM_CACHE_MAX);
        let oldest_key = (
            vec!["cmd-0".into()],
            PathBuf::from("/"),
            "/bin".into(),
            None,
        );
        assert!(pcache.get(&oldest_key, t0).is_none());

        let mut scache = SpecCache::default();
        for i in 0..(SPEC_CACHE_MAX + 20) {
            scache.insert(format!("spec-{i}"), None);
            assert!(scache.entries.len() <= SPEC_CACHE_MAX);
            if i == SPEC_CACHE_MAX - 1 {
                // Touch spec-0 right before eviction begins so spec-1 becomes oldest.
                assert!(scache.get("spec-0").is_some());
            }
        }
        assert_eq!(scache.entries.len(), SPEC_CACHE_MAX);
        assert!(scache.get("spec-0").is_some());
        assert!(scache.get("spec-1").is_none());

        // Exercise the global caches as well.
        for i in 0..(PROGRAM_CACHE_MAX + 6) {
            let lines = run_program(
                &["printf".into(), format!("v-{i}\\n")],
                Path::new("/"),
                "/bin:/usr/bin",
                None,
                GENERATOR_TIMEOUT,
                false,
            )
            .unwrap();
            assert_eq!(lines, vec![format!("v-{i}")]);
        }
        assert!(PROGRAM_CACHE.get().unwrap().lock().unwrap().entries.len() <= PROGRAM_CACHE_MAX);

        for i in 0..(SPEC_CACHE_MAX + 10) {
            let _ = load_spec(&format!("thurm_missing_spec_{i}"));
        }
        assert!(SPEC_CACHE.get().unwrap().lock().unwrap().entries.len() <= SPEC_CACHE_MAX);
    }

    #[test]
    fn bun_spec_has_valid_generators_and_no_package_json_dump() {
        let bun_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../completions/bun.json");
        let text = std::fs::read_to_string(&bun_path).unwrap();
        let spec: Spec = serde_json::from_str(&text).unwrap();

        fn visit(opts: &[Opt], subs: &[Sub], args: &[Arg], f: &mut impl FnMut(&Generator)) {
            for a in args {
                for g in &a.generators {
                    f(g);
                }
            }
            for o in opts {
                for a in &o.args {
                    for g in &a.generators {
                        f(g);
                    }
                }
            }
            for s in subs {
                visit(&s.options, &s.subcommands, &s.args, f);
            }
        }

        let mut saw_x_gen = false;
        visit(&spec.options, &spec.subcommands, &spec.args, &mut |g| {
            let joined = g.script.join(" ");
            assert!(
                !joined.contains("cat package.json"),
                "broken cat package.json generator remained: {joined}"
            );
            assert!(
                !joined.contains('`'),
                "stray backtick remained in bun.json generator: {joined}"
            );
            if joined.contains("node_modules/.bin") {
                assert!(joined.contains("[[ -d node_modules/.bin ]] && ls -1 node_modules/.bin"));
                saw_x_gen = true;
            }
        });
        assert!(saw_x_gen, "expected bun x generator");
        assert!(spec.args[0].generators.is_empty());
        let run_sub = spec
            .subcommands
            .iter()
            .find(|s| s.names.iter().any(|n| n == "run"))
            .unwrap();
        assert!(run_sub.args[0].generators.is_empty());
    }
}
