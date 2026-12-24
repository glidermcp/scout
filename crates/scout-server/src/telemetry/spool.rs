//! Offline telemetry spool: `~/.glidermcp/spool-scout.jsonl`.
//!
//! One full envelope per line, ≤100 lines / ≤256 KB, drop-oldest. Access is
//! interprocess-safe via OS advisory file locking (two scout processes under
//! one user share this file — telemetry.md requires per-product files AND
//! interprocess-safe access). Drained lines whose `schema` differs from the
//! running client's are deliberately dropped (the spec's version gate).

use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;

pub const MAX_LINES: usize = 100;
pub const MAX_BYTES: usize = 256 * 1024;
pub const SCHEMA_VERSION: u64 = 2;

/// Append one envelope line, enforcing the caps (drop-oldest). Failures are
/// swallowed — the spool is best-effort by contract.
pub fn append(path: &Path, envelope_line: &str) {
    let _ = try_append(path, envelope_line);
}

fn try_append(path: &Path, envelope_line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;

    let mut lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.push(envelope_line);
    while lines.len() > MAX_LINES || lines.iter().map(|l| l.len() + 1).sum::<usize>() > MAX_BYTES {
        if lines.is_empty() {
            break;
        }
        lines.remove(0); // drop-oldest
    }
    let rewritten = lines.join("\n") + "\n";
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(rewritten.as_bytes())?;
    // The advisory lock releases when `file` closes.
    Ok(())
}

/// Take every spooled envelope of the current schema version, emptying the
/// file. Lines with a different `schema` are dropped (version gate); corrupt
/// lines are skipped. The caller re-`append`s any envelope it fails to send.
pub fn drain(path: &Path) -> Vec<String> {
    try_drain(path).unwrap_or_default()
}

fn try_drain(path: &Path) -> std::io::Result<Vec<String>> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    file.lock()?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    file.set_len(0)?;

    let kept = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter(|l| {
            serde_json::from_str::<serde_json::Value>(l)
                .ok()
                .and_then(|v| v.get("schema").and_then(|s| s.as_u64()))
                == Some(SCHEMA_VERSION)
        })
        .map(str::to_string)
        .collect();
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(schema: u64, tag: &str) -> String {
        format!(r#"{{"schema":{schema},"product":"scout","tag":"{tag}"}}"#)
    }

    #[test]
    fn spool_drain_preserves_original_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool-scout.jsonl");
        append(&path, &envelope(2, "a"));
        append(&path, &envelope(2, "b"));
        let drained = drain(&path);
        assert_eq!(drained.len(), 2);
        assert!(drained[0].contains("\"a\"") && drained[1].contains("\"b\""));
        assert!(drain(&path).is_empty(), "drain empties the file");
    }

    #[test]
    fn spool_drops_foreign_schema_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool-scout.jsonl");
        append(&path, &envelope(1, "old"));
        append(&path, &envelope(2, "current"));
        append(&path, "corrupt {not json");
        let drained = drain(&path);
        assert_eq!(
            drained.len(),
            1,
            "only the current-schema line survives the gate"
        );
        assert!(drained[0].contains("current"));
    }

    #[test]
    fn line_cap_drops_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool-scout.jsonl");
        for i in 0..(MAX_LINES + 5) {
            append(&path, &envelope(2, &format!("e{i}")));
        }
        let drained = drain(&path);
        assert_eq!(drained.len(), MAX_LINES);
        assert!(
            drained[0].contains("e5"),
            "oldest five dropped: {}",
            drained[0]
        );
        assert!(
            drained
                .last()
                .unwrap()
                .contains(&format!("e{}", MAX_LINES + 4))
        );
    }

    #[test]
    fn byte_cap_drops_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool-scout.jsonl");
        let big = "x".repeat(10_000);
        for i in 0..40 {
            append(&path, &format!(r#"{{"schema":2,"i":{i},"pad":"{big}"}}"#));
        }
        let meta = std::fs::metadata(&path).unwrap();
        assert!(
            meta.len() as usize <= MAX_BYTES + 16,
            "byte cap enforced: {}",
            meta.len()
        );
        let drained = drain(&path);
        assert!(
            drained.len() < 40,
            "older lines were dropped for the byte cap"
        );
        assert!(drained.last().unwrap().contains("\"i\":39"));
    }
}
