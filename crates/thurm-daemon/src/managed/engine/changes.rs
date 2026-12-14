use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

#[derive(Serialize)]
pub(super) struct Snapshot {
    files: Vec<Change>,
    truncated: bool,
    pub(super) revision: String,
}

#[derive(Serialize)]
struct Change {
    path: String,
    patch: String,
}

pub(super) fn snapshot(cwd: &str, roots: &[PathBuf]) -> Result<Snapshot, String> {
    checkout::verify(cwd, roots)?;
    let top = checkout::repository(cwd, roots)?;
    checkout::safe_config(&top)?;
    let head = checkout::head(&top)?;
    // One process pairs NUL-delimited paths with patches from the same diff.
    // Disable rename pairing so selecting a deletion cannot include another file.
    let bytes = match checkout::git(
        &top,
        &[
            "diff",
            "--raw",
            "-z",
            "--patch",
            "--no-relative",
            "--no-color",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=all",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "-O/dev/null",
            &head,
            "--",
        ],
    ) {
        Ok(bytes) => bytes,
        Err(e) if e == "Git output too large" => {
            return Ok(Snapshot {
                files: Vec::new(),
                truncated: true,
                revision: String::new(),
            });
        }
        Err(e) => return Err(e),
    };
    let mut hash = Sha256::new();
    hash.update(head);
    hash.update(&bytes);
    let mut result = Snapshot {
        files: Vec::new(),
        truncated: false,
        revision: URL_SAFE_NO_PAD.encode(hash.finalize()),
    };
    if bytes.is_empty() {
        return Ok(result);
    }
    let invalid = "cannot match Git patches to paths";
    let end = bytes.windows(2).position(|w| w == [0, 0]).ok_or(invalid)?;
    let mut records = bytes[..end].split(|b| *b == 0);
    let mut patches = bytes[end + 2..].split_inclusive(|b| *b == b'\n').peekable();
    while let Some(meta) = records.next() {
        let path = records.next().ok_or(invalid)?;
        if !meta.starts_with(b":") {
            return Err(invalid.into());
        }
        // A type change has one raw record but separate delete and add patches.
        let sections = if meta.ends_with(b" T") { 2 } else { 1 };
        let mut patch = Vec::new();
        for _ in 0..sections {
            let header = patches
                .next()
                .filter(|line| line.starts_with(b"diff --git "))
                .ok_or(invalid)?;
            patch.extend_from_slice(header);
            while let Some(line) = patches.next_if(|line| !line.starts_with(b"diff --git ")) {
                patch.extend_from_slice(line);
            }
        }
        let (Ok(path), Ok(patch)) = (std::str::from_utf8(path), String::from_utf8(patch)) else {
            result.truncated = true;
            continue;
        };
        if result.files.len() >= 128
            || thurm_config::project::is_secret_path(path)
            || path.chars().any(char::is_control)
            || patch
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
            || patch.lines().any(|line| line.starts_with("Binary files "))
        {
            result.truncated = true;
            continue;
        }
        result.files.push(Change {
            path: path.into(),
            patch,
        });
    }
    if patches.next().is_some() {
        return Err(invalid.into());
    }
    Ok(result)
}

pub(super) fn selected(
    req: &Value,
    cwd: &str,
    roots: &[PathBuf],
) -> Result<(Option<String>, String), String> {
    if req.get("change_paths").is_none() && req.get("change_revision").is_none() {
        return Ok((None, String::new()));
    }
    let paths = req["change_paths"]
        .as_array()
        .filter(|v| v.len() <= 128)
        .ok_or("invalid change paths")?;
    if paths.is_empty() {
        return Ok((None, String::new()));
    }
    let revision = field(req, "change_revision")?;
    let snapshot = snapshot(cwd, roots)?;
    if snapshot.revision != revision {
        return Err("Changes are stale. Refresh changes.".into());
    }
    let mut wanted = paths
        .iter()
        .map(|p| p.as_str().ok_or("invalid change path"))
        .collect::<Result<BTreeSet<_>, _>>()?;
    if wanted.len() != paths.len() {
        return Err("duplicate change path".into());
    }
    let mut content = String::new();
    for file in snapshot.files {
        if wanted.remove(file.path.as_str()) {
            content.push_str(&json!(file).to_string());
            content.push('\n');
        }
    }
    if !wanted.is_empty() {
        return Err("selected change unavailable".into());
    }
    Ok((Some(snapshot.revision), content))
}
