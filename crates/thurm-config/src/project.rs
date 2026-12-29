//! Per-repository `.thurm.toml` project task bootstrap configuration.
//!
//! Lives at `<repo_root>/.thurm.toml` and defines optional `setup` / `teardown` hook commands
//! (never executed without explicit SHA-256-pinned trust), safe `cache_symlinks` (strictly
//! validated against a case-insensitive secret/VCS path denylist), default `backend`, and `base`.

use serde::{Deserialize, Serialize};

pub const PROJECT_CONFIG_FILENAME: &str = ".thurm.toml";
pub const PROJECT_CONFIG_MAX_BYTES: usize = 64 * 1024;
pub const TASK_MAX_COMMANDS: usize = 16;
pub const TASK_MAX_COMMAND_BYTES: usize = 4096;
pub const TASK_MAX_CACHE_SYMLINKS: usize = 32;
pub const TASK_MAX_SYMLINK_PATH_BYTES: usize = 512;
pub const TASK_MAX_BASE_REF_BYTES: usize = 256;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct ProjectConfig {
    pub task: ProjectTaskConfig,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TaskBackend {
    #[default]
    Auto,
    Cow,
    GitWorktree,
    JjWorkspace,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct ProjectTaskConfig {
    /// Commands run sequentially inside the newly created worktree (requires explicit trust).
    pub setup: Vec<String>,
    /// Commands run sequentially inside the worktree prior to cleanup (requires explicit trust).
    pub teardown: Vec<String>,
    /// Repo-relative directory paths symlinked from the main repository into the worktree
    /// (e.g. `["target", "node_modules", ".venv"]`). Secrets and VCS dirs are hard-rejected.
    pub cache_symlinks: Vec<String>,
    /// Preferred local backend (`"auto"`, `"cow"`, `"git-worktree"`, `"jj-workspace"`).
    pub backend: TaskBackend,
    /// Optional default base commit/branch reference (validated like `validate_base_ref`).
    pub base: Option<String>,
}

/// Parses and validates `.thurm.toml` text, returning any unknown-key warnings (so older Thurm
/// versions ignore newer project keys rather than failing).
pub fn parse_project_config(text: &str) -> Result<(ProjectConfig, Vec<String>), String> {
    if text.len() > PROJECT_CONFIG_MAX_BYTES {
        return Err(format!(
            "{PROJECT_CONFIG_FILENAME} exceeds {PROJECT_CONFIG_MAX_BYTES} bytes"
        ));
    }
    let mut warnings = Vec::new();
    let de = toml::Deserializer::parse(text)
        .map_err(|e| crate::edit::format_toml_error(text, e.message(), e.span()))?;
    let mut cfg: ProjectConfig = serde_ignored::deserialize(de, |path| {
        warnings.push(format!(
            "unknown key `{path}` in {PROJECT_CONFIG_FILENAME} ignored"
        ));
    })
    .map_err(|e| crate::edit::format_toml_error(text, e.message(), e.span()))?;

    validate_commands("task.setup", &cfg.task.setup)?;
    validate_commands("task.teardown", &cfg.task.teardown)?;

    if cfg.task.cache_symlinks.len() > TASK_MAX_CACHE_SYMLINKS {
        return Err(format!(
            "task.cache_symlinks exceeds {TASK_MAX_CACHE_SYMLINKS} entries"
        ));
    }
    let mut normalized_symlinks = Vec::with_capacity(cfg.task.cache_symlinks.len());
    for raw in &cfg.task.cache_symlinks {
        let norm = validate_cache_symlink_rel_path(raw)?;
        if !normalized_symlinks.contains(&norm) {
            normalized_symlinks.push(norm);
        }
    }
    cfg.task.cache_symlinks = normalized_symlinks;

    if let Some(ref base) = cfg.task.base {
        cfg.task.base = Some(validate_base_ref(base)?);
    }

    Ok((cfg, warnings))
}

fn validate_commands(field: &str, cmds: &[String]) -> Result<(), String> {
    if cmds.len() > TASK_MAX_COMMANDS {
        return Err(format!("{field} exceeds {TASK_MAX_COMMANDS} commands"));
    }
    for (idx, cmd) in cmds.iter().enumerate() {
        if cmd.trim().is_empty() {
            return Err(format!("{field}[{idx}] cannot be empty"));
        }
        if cmd.len() > TASK_MAX_COMMAND_BYTES {
            return Err(format!(
                "{field}[{idx}] exceeds {TASK_MAX_COMMAND_BYTES} bytes"
            ));
        }
        if cmd.contains('\0') {
            return Err(format!("{field}[{idx}] contains a NUL byte"));
        }
    }
    Ok(())
}

/// Validates a base commit/branch reference for `[task].base` or CLI/UI `--base`.
pub fn validate_base_ref(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("base reference cannot be empty".into());
    }
    if trimmed.len() > TASK_MAX_BASE_REF_BYTES {
        return Err(format!(
            "base reference exceeds {TASK_MAX_BASE_REF_BYTES} bytes"
        ));
    }
    if trimmed.starts_with('-') {
        return Err("base reference cannot start with '-'".into());
    }
    if trimmed.contains("..") {
        return Err("base reference cannot contain '..'".into());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\u{2028}' || c == '\u{2029}')
    {
        return Err("base reference cannot contain whitespace or control characters".into());
    }
    Ok(trimmed.to_owned())
}

const SECRET_EXACT_NAMES: &[&str] = &[
    ".env",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".git",
    ".jj",
    ".hg",
    ".svn",
    ".secrets",
    "secrets.json",
    "secrets.yaml",
    "secrets.yml",
    "secrets.toml",
];

const SECRET_EXTENSIONS: &[&str] = &[
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".jks",
    ".keystore",
    ".kdbx",
    ".ovpn",
    ".age",
    ".gpg",
    ".asc",
];

const SSH_KEY_PREFIXES: &[&str] = &["id_rsa", "id_ed25519", "id_ecdsa", "id_dsa"];

fn is_benign_env_template(lower_filename: &str) -> bool {
    if matches!(
        lower_filename,
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
    ) {
        return true;
    }
    let Some(rest) = lower_filename.strip_prefix(".env.") else {
        return false;
    };
    for suffix in [".example", ".sample", ".template", ".dist"] {
        if let Some(stem) = rest.strip_suffix(suffix)
            && !stem.is_empty()
            && !stem.starts_with('.')
            && !stem.ends_with('.')
        {
            return true;
        }
    }
    false
}

fn is_secret_component(lower_comp: &str) -> bool {
    if SECRET_EXACT_NAMES.contains(&lower_comp) {
        return true;
    }
    if lower_comp.starts_with(".env.") || lower_comp.starts_with(".secrets.") {
        return true;
    }
    if SSH_KEY_PREFIXES.iter().any(|p| {
        lower_comp == *p
            || lower_comp
                .strip_prefix(p)
                .is_some_and(|rest| rest.starts_with(['.', '_', '-']))
    }) {
        return true;
    }
    SECRET_EXTENSIONS
        .iter()
        .any(|ext| lower_comp.ends_with(ext))
}

/// Returns `true` when `rel_path` names a secret, credential, private key, or VCS metadata path.
///
/// Matches case-insensitively across all path components (protecting case-insensitive APFS) while
/// allowing explicit benign `.env` templates (`.env.example`, `.env.sample`, `.env.template`,
/// `.env.dist`, and `.env.<name>.{example,sample,template,dist}`) as final filenames when not
/// nested inside a secret/VCS directory.
pub fn is_secret_path(rel_path: &str) -> bool {
    let comps: Vec<&str> = rel_path
        .split(['/', '\\'])
        .filter(|c| !c.is_empty())
        .collect();
    if comps.is_empty() {
        return false;
    }
    for (idx, comp) in comps.iter().enumerate() {
        let lower = comp.to_ascii_lowercase();
        let is_last = idx + 1 == comps.len();
        if is_last && is_benign_env_template(&lower) {
            return false;
        }
        if is_secret_component(&lower) {
            return true;
        }
    }
    false
}

/// Validates and normalizes a repo-relative `cache_symlinks` entry.
pub fn validate_cache_symlink_rel_path(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("cache_symlinks path cannot be empty".into());
    }
    if raw.len() > TASK_MAX_SYMLINK_PATH_BYTES {
        return Err(format!(
            "cache_symlinks path exceeds {TASK_MAX_SYMLINK_PATH_BYTES} bytes"
        ));
    }
    if raw.starts_with('/') || raw.starts_with('~') {
        return Err(format!(
            "cache_symlinks path {raw:?} must be relative to the repository root"
        ));
    }
    if raw.contains('\\') {
        return Err(format!(
            "cache_symlinks path {raw:?} cannot contain backslashes"
        ));
    }
    if raw
        .chars()
        .any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}')
    {
        return Err(format!(
            "cache_symlinks path {raw:?} contains disallowed control or separator characters"
        ));
    }
    let norm = raw.trim_end_matches('/');
    if norm.is_empty() {
        return Err("cache_symlinks path cannot be empty".into());
    }
    for comp in norm.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(format!(
                "cache_symlinks path {raw:?} contains invalid component {comp:?}"
            ));
        }
    }
    if is_secret_path(norm) {
        return Err(format!(
            "cache_symlinks path {raw:?} is a secret or VCS directory and cannot be symlinked"
        ));
    }
    Ok(norm.to_owned())
}

/// Reads `<repo_root>/.thurm.toml` safely using `openat` + `O_NOFOLLOW`, rejecting symlinks,
/// special files, and files larger than [`PROJECT_CONFIG_MAX_BYTES`].
#[cfg(unix)]
pub fn read_project_config_bytes(repo_root: &std::path::Path) -> Result<Option<Vec<u8>>, String> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let c_root = CString::new(repo_root.as_os_str().as_bytes())
        .map_err(|_| "repository root contains interior NUL byte".to_owned())?;
    let dir_raw = unsafe {
        libc::open(
            c_root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if dir_raw < 0 {
        return Err(format!(
            "cannot open repository root {}: {}",
            repo_root.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `dir_raw` is a newly opened fd owned here.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(dir_raw) };

    let c_name = CString::new(PROJECT_CONFIG_FILENAME).expect("static filename has no NUL");
    let file_raw = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if file_raw < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(format!(
                "{PROJECT_CONFIG_FILENAME} must be a regular file, not a symlink"
            ));
        }
        return Err(format!(
            "cannot open {}: {err}",
            repo_root.join(PROJECT_CONFIG_FILENAME).display()
        ));
    }
    // SAFETY: `file_raw` is a newly opened fd owned here.
    let file_fd = unsafe { OwnedFd::from_raw_fd(file_raw) };

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file_fd.as_raw_fd(), &mut st) } != 0 {
        return Err(format!(
            "cannot stat {}: {}",
            repo_root.join(PROJECT_CONFIG_FILENAME).display(),
            std::io::Error::last_os_error()
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(format!("{PROJECT_CONFIG_FILENAME} must be a regular file"));
    }
    let fl = unsafe { libc::fcntl(file_fd.as_raw_fd(), libc::F_GETFL) };
    if fl >= 0 && (fl & libc::O_NONBLOCK) != 0 {
        let _ = unsafe { libc::fcntl(file_fd.as_raw_fd(), libc::F_SETFL, fl & !libc::O_NONBLOCK) };
    }
    if st.st_size < 0 || (st.st_size as u64) > PROJECT_CONFIG_MAX_BYTES as u64 {
        return Err(format!(
            "{PROJECT_CONFIG_FILENAME} exceeds {PROJECT_CONFIG_MAX_BYTES} bytes"
        ));
    }

    let file = std::fs::File::from(file_fd);
    let mut buf = Vec::with_capacity((st.st_size as usize).min(PROJECT_CONFIG_MAX_BYTES));
    file.take((PROJECT_CONFIG_MAX_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read {PROJECT_CONFIG_FILENAME}: {e}"))?;
    if buf.len() > PROJECT_CONFIG_MAX_BYTES {
        return Err(format!(
            "{PROJECT_CONFIG_FILENAME} exceeds {PROJECT_CONFIG_MAX_BYTES} bytes"
        ));
    }
    Ok(Some(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_valid_and_warn_unknown_keys() {
        let toml = r#"
[task]
setup = ["cargo fetch", "echo hi"]
teardown = ["echo bye"]
cache_symlinks = ["target", "node_modules/", "target"]
backend = "cow"
base = "main"
future_flag = true
"#;
        let (cfg, warnings) = parse_project_config(toml).unwrap();
        assert_eq!(cfg.task.setup, vec!["cargo fetch", "echo hi"]);
        assert_eq!(cfg.task.teardown, vec!["echo bye"]);
        assert_eq!(cfg.task.cache_symlinks, vec!["target", "node_modules"]);
        assert_eq!(cfg.task.backend, TaskBackend::Cow);
        assert_eq!(cfg.task.base.as_deref(), Some("main"));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("future_flag"), "{warnings:?}");
    }

    #[test]
    fn secret_path_denylist_is_case_insensitive_with_template_exceptions() {
        for secret in [
            ".env",
            ".ENV",
            "sub/.env.local",
            "sub/.ENV.PRODUCTION",
            ".netrc",
            ".npmrc",
            ".pypirc",
            ".git-credentials",
            ".ssh",
            ".SSH/id_ed25519",
            ".gnupg/secring.gpg",
            ".aws/credentials",
            ".azure",
            ".kube/config",
            ".docker/config.json",
            ".git/config",
            ".jj/repo",
            ".hg",
            ".svn",
            ".secrets",
            ".secrets.local",
            "secrets.json",
            "SECRETS.YAML",
            "secrets.yml",
            "secrets.toml",
            "id_rsa",
            "id_rsa.pub",
            "ID_ED25519",
            "id_ecdsa.pem",
            "id_dsa_work",
            "certs/server.PEM",
            "tls/private.Key",
            "bundle.p12",
            "win.pfx",
            "store.jks",
            "app.keystore",
            "vault.kdbx",
            "vpn.ovpn",
            "secret.age",
            "key.gpg",
            "key.asc",
            ".ssh/.env.example",
            ".git/.env.sample",
        ] {
            assert!(is_secret_path(secret), "expected secret: {secret}");
        }

        for benign in [
            "target",
            "node_modules",
            ".venv",
            "src/main.rs",
            ".env.example",
            ".ENV.EXAMPLE",
            ".env.sample",
            ".env.template",
            ".env.dist",
            "config/.env.prod.example",
            "config/.env.staging.sample",
            ".env.dev.template",
            ".env.ci.dist",
            "env.example",
            "keyfile.txt",
        ] {
            assert!(!is_secret_path(benign), "expected benign: {benign}");
        }
    }

    #[test]
    fn cache_symlink_validation_rejects_escapes_and_secrets() {
        assert_eq!(
            validate_cache_symlink_rel_path("target/").unwrap(),
            "target"
        );
        assert_eq!(
            validate_cache_symlink_rel_path(".venv/cache").unwrap(),
            ".venv/cache"
        );
        for bad in [
            "",
            "   ",
            "/",
            "/etc",
            "~/target",
            "a\\b",
            ".",
            "..",
            "a/../b",
            "a//b",
            "a\nb",
            "a\0b",
            "a\u{2028}b",
            ".env",
            ".SSH",
            ".git",
            "sub/.env.local",
            "certs/foo.pem",
        ] {
            assert!(
                validate_cache_symlink_rel_path(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn base_ref_validation_rejects_flags_ranges_and_whitespace() {
        assert_eq!(validate_base_ref("  main  ").unwrap(), "main");
        for bad in ["", "   ", "-p", "--upload-pack=x", "a..b", "a b", "a\nb", "a\0b"] {
            assert!(validate_base_ref(bad).is_err(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_project_config_rejects_symlinks_and_oversized_files() {
        let dir = std::env::temp_dir().join(format!("thurm-proj-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(read_project_config_bytes(&dir).unwrap(), None);

        let target = dir.join("other.toml");
        std::fs::write(&target, "[task]\nsetup = [\"echo pwn\"]\n").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(".thurm.toml")).unwrap();
        let err = read_project_config_bytes(&dir).unwrap_err();
        assert!(err.contains("symlink"), "{err}");

        std::fs::remove_file(dir.join(".thurm.toml")).unwrap();
        std::fs::write(dir.join(".thurm.toml"), vec![b'a'; PROJECT_CONFIG_MAX_BYTES + 1]).unwrap();
        let err = read_project_config_bytes(&dir).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");

        std::fs::write(dir.join(".thurm.toml"), "[task]\nbackend = \"cow\"\n").unwrap();
        let bytes = read_project_config_bytes(&dir).unwrap().unwrap();
        let (cfg, _) = parse_project_config(std::str::from_utf8(&bytes).unwrap()).unwrap();
        assert_eq!(cfg.task.backend, TaskBackend::Cow);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
