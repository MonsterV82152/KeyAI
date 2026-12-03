//! `read_file` tool: read a file inside the configured roots, with optional
//! 1-based inclusive line range and a byte cap. Output is line-numbered.

use std::io::Read;
use std::sync::atomic::Ordering;

use serde_json::{json, Value};

use super::{canonical_roots, guard, required_str, Tool, ToolContext, ToolOutput};
use crate::config::expand_tilde;
use crate::error::{KeyAiError, Result};

pub struct ReadFileTool;

impl Tool for ReadFileTool {
    fn name(&self) -> &'static str {
        "read_file"
    }

    fn description(&self) -> &'static str {
        "Read a text file inside the user's configured roots. Returns line-numbered content; optionally restrict to a 1-based inclusive line range."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path (absolute or ~-relative); must be inside the configured roots"},
                "start_line": {"type": "integer", "minimum": 1, "description": "First line to return (1-based, inclusive)"},
                "end_line": {"type": "integer", "minimum": 1, "description": "Last line to return (1-based, inclusive)"}
            },
            "required": ["path"]
        })
    }

    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = required_str(&args, "path")?;
        if ctx.cancel.load(Ordering::SeqCst) {
            return Err(KeyAiError::Tool("read_file cancelled".to_string()));
        }
        let roots = canonical_roots(&ctx.config.tools.file_search.roots);
        let expanded = expand_tilde(raw_path);
        let path = guard::resolve_within_roots(&expanded, &roots)?;
        if !path.is_file() {
            return Err(KeyAiError::Tool(format!(
                "'{}' is not a regular file",
                path.display()
            )));
        }

        let max_bytes = ctx.config.tools.read_file.max_bytes;
        let mut bytes = Vec::new();
        std::fs::File::open(&path)
            .map_err(|e| KeyAiError::Tool(format!("cannot open '{}': {e}", path.display())))?
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| KeyAiError::Tool(format!("cannot read '{}': {e}", path.display())))?;
        let capped = bytes.len() as u64 > max_bytes;
        bytes.truncate(max_bytes as usize);
        let text = String::from_utf8_lossy(&bytes);

        let lines: Vec<&str> = text.lines().collect();
        let start = optional_line(&args, "start_line")?.unwrap_or(1);
        let end = optional_line(&args, "end_line")?.unwrap_or(lines.len());
        if end < start {
            return Err(KeyAiError::Tool(format!(
                "end_line ({end}) must be >= start_line ({start})"
            )));
        }
        let first = (start - 1).min(lines.len());
        let last = end.min(lines.len());
        let selected = &lines[first..last.max(first)];

        let mut content = String::new();
        for (offset, line) in selected.iter().enumerate() {
            if offset > 0 {
                content.push('\n');
            }
            content.push_str(&format!("{}: {line}", start + offset));
        }
        if capped {
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&format!("… [truncated at {max_bytes} bytes]"));
        }
        Ok(ToolOutput {
            display: format!("{} ({} lines)", path.display(), selected.len()),
            content,
        })
    }
}

/// Parse an optional 1-based line argument; 0 or negatives are rejected.
fn optional_line(args: &Value, key: &str) -> Result<Option<usize>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| *n >= 1)
            .map(|n| Some(n as usize))
            .ok_or_else(|| KeyAiError::Tool(format!("'{key}' must be an integer >= 1"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::secret::InMemoryStore;
    use std::sync::Arc;

    fn setup() -> (tempfile::TempDir, Config) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("notes.txt"),
            "one\ntwo\nthree\nfour\nfive\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join(".env"), "SECRET=1\n").unwrap();
        let mut config = Config::default();
        config.tools.file_search.roots = vec![tmp.path().display().to_string()];
        (tmp, config)
    }

    fn run_read(config: &Config, args: Value) -> Result<ToolOutput> {
        let ctx = ToolContext::new(config.clone(), Arc::new(InMemoryStore::new())).unwrap();
        ReadFileTool.run(args, &ctx)
    }

    #[test]
    fn reads_file_with_line_numbers() {
        let (tmp, config) = setup();
        let path = tmp.path().join("notes.txt");
        let out = run_read(&config, json!({"path": path.display().to_string()})).unwrap();
        assert_eq!(out.content, "1: one\n2: two\n3: three\n4: four\n5: five");
        assert!(out.display.ends_with("(5 lines)"));
    }

    #[test]
    fn line_range_keeps_original_numbering() {
        let (tmp, config) = setup();
        let path = tmp.path().join("notes.txt");
        let out = run_read(
            &config,
            json!({"path": path.display().to_string(), "start_line": 2, "end_line": 3}),
        )
        .unwrap();
        assert_eq!(out.content, "2: two\n3: three");
        assert!(out.display.ends_with("(2 lines)"));
        // Range beyond EOF clamps; inverted range errors.
        let out = run_read(
            &config,
            json!({"path": path.display().to_string(), "start_line": 4, "end_line": 99}),
        )
        .unwrap();
        assert_eq!(out.content, "4: four\n5: five");
        assert!(run_read(
            &config,
            json!({"path": path.display().to_string(), "start_line": 3, "end_line": 2})
        )
        .is_err());
        assert!(run_read(
            &config,
            json!({"path": path.display().to_string(), "start_line": 0})
        )
        .is_err());
    }

    #[test]
    fn rejects_outside_root_and_sensitive_paths() {
        let (tmp, config) = setup();
        let outside = tempfile::tempdir().unwrap();
        let foreign = outside.path().join("foreign.txt");
        std::fs::write(&foreign, "nope").unwrap();
        let err = run_read(&config, json!({"path": foreign.display().to_string()})).unwrap_err();
        assert!(err.to_string().contains("outside"));
        // Traversal escape.
        let traversal = tmp.path().join("..").join("escape.txt");
        assert!(run_read(&config, json!({"path": traversal.display().to_string()})).is_err());
        // Sensitive file inside the root.
        let env = tmp.path().join(".env");
        let err = run_read(&config, json!({"path": env.display().to_string()})).unwrap_err();
        assert!(err.to_string().contains("sensitive"));
        // Missing file and directories.
        assert!(run_read(
            &config,
            json!({"path": tmp.path().join("nope").display().to_string()})
        )
        .is_err());
        assert!(run_read(&config, json!({"path": tmp.path().display().to_string()})).is_err());
        assert!(run_read(&config, json!({})).is_err());
    }

    #[test]
    fn byte_cap_adds_truncation_note() {
        let (tmp, mut config) = setup();
        config.tools.read_file.max_bytes = 8;
        let path = tmp.path().join("notes.txt");
        let out = run_read(&config, json!({"path": path.display().to_string()})).unwrap();
        assert!(
            out.content.contains("[truncated at 8 bytes]"),
            "{}",
            out.content
        );
        assert!(out.content.starts_with("1: one"));
        assert!(!out.content.contains("five"));
    }
}
