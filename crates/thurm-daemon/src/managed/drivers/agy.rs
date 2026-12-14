use serde_json::{Value, json};
use std::process::{Command, Stdio};
use std::time::Duration;

pub(super) fn discover(cmd: &mut Command) -> Result<(Value, Value), String> {
    cmd.arg("models").stdin(Stdio::null()).stderr(Stdio::null());
    let (status, stdout) =
        super::super::run_command(cmd, Duration::from_secs(3), 65536, "Antigravity")?;
    Ok((models(status, &stdout)?, Value::Null))
}

fn models(status: i32, stdout: &[u8]) -> Result<Value, String> {
    const UNAVAILABLE: &str = "Antigravity model discovery unavailable";
    if status != 0 {
        return Err(UNAVAILABLE.into());
    }
    let output = std::str::from_utf8(stdout).map_err(|_| UNAVAILABLE)?;
    let data: Vec<_> = output
        .lines()
        .filter_map(|line| {
            let (id, display) = line.split_once('\t')?;
            if id == "default"
                || !super::identifier(id)
                || display.trim().is_empty()
                || display.contains('\t')
            {
                return None;
            }
            Some(json!({"model": id}))
        })
        .take(512)
        .collect();
    Ok(json!({"data": data}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_model_ids_survive_discovery() {
        let output = concat!(
            "Loading models...\n",
            "gemini-4-neon-high\tPrivate label\r\n",
            "default\tDefault\n--flag\tFlag\n/private/path\tPath\n",
            "bad name\tName\nmissing\t  \nextra\tName\tOther\n",
            "claude-opus-5-5-low\tAnother label"
        );
        assert_eq!(
            models(0, output.as_bytes()).unwrap(),
            json!({"data":[{"model":"gemini-4-neon-high"},{"model":"claude-opus-5-5-low"}]})
        );
    }

    #[test]
    fn discovery_bounds_ids_and_record_count() {
        let output = format!(
            "{}\tLong\n{}",
            "a".repeat(257),
            "valid\tLabel\n".repeat(513)
        );
        let result = models(0, output.as_bytes()).unwrap();
        assert_eq!(result["data"][0]["model"], "valid");
        assert_eq!(result["data"].as_array().unwrap().len(), 512);
    }

    #[test]
    fn failures_do_not_forward_output() {
        for (status, output) in [
            (1, &b"partial\tPrivate label\n"[..]),
            (0, &b"private\xff"[..]),
        ] {
            assert_eq!(
                models(status, output).unwrap_err(),
                "Antigravity model discovery unavailable"
            );
        }
    }
}
