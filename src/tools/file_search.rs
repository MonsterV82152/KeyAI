//! `file_search` tool: literal or regex grep over the configured roots.
//!
//! Uses `ignore::WalkBuilder` (gitignore-aware, hidden files skipped, no
//! symlink following), enforces a per-file size cap, a total ~2s time budget,
//! and the shared sensitive-path deny policy.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use regex::RegexBuilder;
use serde_json::{json, Value};

use super::{
    canonical_roots, collapse_whitespace, guard, required_str, truncate_chars, Tool, ToolContext,
    ToolOutput,
};
use crate::config::expand_tilde;
use crate::error::{KeyAiError, Result};

/// Total wall-clock budget for one search.
const TIME_BUDGET: Duration = Duration::from_secs(2);
/// Maximum snippet length returned per hit.
const SNIPPET_CHARS: usize = 240;

pub struct FileSearchTool;

impl Tool for FileSearchTool {
    fn name(&self) -> &'static str {
        "file_search"
    }

    fn description(&self) -> &'static str {
        "Search the user's files for a literal string or regex (case-insensitive). Returns a JSON array of {path, line, snippet}. Use read_file to see full context."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Text or regex to search for"},
                "root": {"type": "string", "description": "Optional directory to search; must be inside the configured roots"},
                "regex": {"type": "boolean", "description": "Treat query as a regex (default false: literal match)"}
            },
            "required": ["query"]
        })
    }

    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let query = required_str(&args, "query")?;
        let cfg = &ctx.config.tools.file_search;
        let use_regex = args.get("regex").and_then(Value::as_bool).unwrap_or(false);

        let roots = search_roots(&args, cfg.roots.as_slice())?;
        let pattern = if use_regex {
            query.to_string()
        } else {
            regex::escape(query)
        };
        let re = RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .build()
            .map_err(|e| KeyAiError::Tool(format!("invalid search pattern: {e}")))?;

        let max_results = cfg.max_results.max(1) as usize;
        let deadline = Instant::now() + TIME_BUDGET;
        let mut hits: Vec<Value> = Vec::new();
        let mut files_with_hits: HashSet<PathBuf> = HashSet::new();

        'search: for root in &roots {
            let walker = ignore::WalkBuilder::new(root)
                .hidden(true)
                .git_ignore(cfg.respect_gitignore)
                .git_global(cfg.respect_gitignore)
                .git_exclude(cfg.respect_gitignore)
                // Honor .gitignore even in trees without a .git directory.
                .require_git(false)
                .follow_links(false)
                .max_filesize(Some(cfg.max_file_bytes))
                .build();
            for entry in walker {
                if Instant::now() >= deadline || ctx.cancel.load(Ordering::SeqCst) {
                    break 'search;
                }
                let Ok(entry) = entry else { continue };
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let path = entry.path();
                if guard::is_sensitive(path) {
                    continue;
                }
                let Ok(bytes) = std::fs::read(path) else {
                    continue; // unreadable files are skipped, not fatal
                };
                if bytes.contains(&0) {
                    continue; // binary
                }
                let text = String::from_utf8_lossy(&bytes);
                for (idx, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        hits.push(json!({
                            "path": path.display().to_string(),
                            "line": idx + 1,
                            "snippet": truncate_chars(&collapse_whitespace(line.trim()), SNIPPET_CHARS),
                        }));
                        files_with_hits.insert(path.to_path_buf());
                        if hits.len() >= max_results {
                            break 'search;
                        }
                    }
                }
            }
        }

        let content = serde_json::to_string(&hits)
            .map_err(|e| KeyAiError::Tool(format!("could not serialize hits: {e}")))?;
        Ok(ToolOutput {
            display: format!("{} hits in {} files", hits.len(), files_with_hits.len()),
            content,
        })
    }
}

/// Configured roots, or a single caller-specified root that must itself be
/// inside the configured roots (and not sensitive).
fn search_roots(args: &Value, configured: &[String]) -> Result<Vec<PathBuf>> {
    let canonical = canonical_roots(configured);
    let Some(requested) = args
        .get("root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        if canonical.is_empty() {
            return Err(KeyAiError::Tool(
                "no usable search roots; configure existing directories in tools.file_search.roots"
                    .to_string(),
            ));
        }
        return Ok(canonical);
    };
    let expanded = expand_tilde(requested);
    let root = expanded.canonicalize().map_err(|e| {
        KeyAiError::Tool(format!(
            "root '{}' cannot be accessed: {e}",
            expanded.display()
        ))
    })?;
    if !root.is_dir() {
        return Err(KeyAiError::Tool(format!(
            "root '{}' is not a directory",
            root.display()
        )));
    }
    if !canonical.iter().any(|r| root.starts_with(r)) {
        return Err(KeyAiError::Tool(format!(
            "root '{}' is outside the configured search roots",
            root.display()
        )));
    }
    if guard::is_sensitive(&root) {
        return Err(KeyAiError::Tool(format!(
            "root '{}' is a sensitive path",
            root.display()
        )));
    }
    Ok(vec![root])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::secret::InMemoryStore;
    use std::sync::Arc;

    fn setup() -> (tempfile::TempDir, Config) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join(".ssh")).unwrap();
        std::fs::write(root.join("a.txt"), "hello rust world\nsecond line\n").unwrap();
        std::fs::write(root.join("b.rs"), "fn main() { // Rust\n}\n").unwrap();
        std::fs::write(root.join("sub/c.md"), "rusty things\n").unwrap();
        std::fs::write(root.join(".env"), "rust_secret=1\n").unwrap();
        std::fs::write(root.join(".ssh/id_rsa"), "rust key material\n").unwrap();
        std::fs::write(root.join("ignored.txt"), "rust but ignored\n").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.join("big.bin"), vec![b'r'; 4096]).unwrap();
        let mut config = Config::default();
        config.tools.file_search.roots = vec![root.display().to_string()];
        config.tools.file_search.max_file_bytes = 1024;
        (tmp, config)
    }

    fn run_search(config: &Config, args: Value) -> Result<ToolOutput> {
        let ctx = ToolContext::new(config.clone(), Arc::new(InMemoryStore::new())).unwrap();
        FileSearchTool.run(args, &ctx)
    }

    fn hits(out: &ToolOutput) -> Vec<Value> {
        serde_json::from_str(&out.content).unwrap()
    }

    #[test]
    fn literal_search_finds_hits_and_skips_sensitive_hidden_ignored_and_big() {
        let (_tmp, config) = setup();
        let out = run_search(&config, json!({"query": "rust"})).unwrap();
        let found = hits(&out);
        let paths: Vec<&str> = found.iter().map(|h| h["path"].as_str().unwrap()).collect();
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(paths.iter().any(|p| p.ends_with("a.txt")));
        assert!(paths.iter().any(|p| p.ends_with("b.rs")));
        assert!(paths.iter().any(|p| p.ends_with("sub/c.md")));
        // Sensitive (.env, .ssh), gitignored, and oversized files excluded.
        assert!(!paths.iter().any(|p| p.ends_with(".env")));
        assert!(!paths.iter().any(|p| p.contains(".ssh")));
        assert!(!paths.iter().any(|p| p.ends_with("ignored.txt")));
        assert!(!paths.iter().any(|p| p.ends_with("big.bin")));
        assert_eq!(out.display, "3 hits in 3 files");
        // Hit shape: 1-based line numbers and clean snippets.
        let a = found
            .iter()
            .find(|h| h["path"].as_str().unwrap().ends_with("a.txt"))
            .unwrap();
        assert_eq!(a["line"], 1);
        assert_eq!(a["snippet"], "hello rust world");
    }

    #[test]
    fn case_insensitive_and_regex_modes() {
        let (_tmp, config) = setup();
        // Literal uppercase still matches (case-insensitive).
        let out = run_search(&config, json!({"query": "RUST"})).unwrap();
        assert_eq!(hits(&out).len(), 3);
        // Regex mode: dot matches any char.
        let out = run_search(&config, json!({"query": "r.st", "regex": true})).unwrap();
        assert_eq!(hits(&out).len(), 3);
        // Literal mode: dot is escaped, no match.
        let out = run_search(&config, json!({"query": "r.st"})).unwrap();
        assert!(hits(&out).is_empty());
        // Invalid regex is a tool error.
        let err = run_search(&config, json!({"query": "(", "regex": true})).unwrap_err();
        assert!(err.to_string().contains("invalid search pattern"));
    }

    #[test]
    fn max_results_caps_hits() {
        let (_tmp, mut config) = setup();
        config.tools.file_search.max_results = 2;
        let out = run_search(&config, json!({"query": "rust"})).unwrap();
        assert_eq!(hits(&out).len(), 2);
        assert!(out.display.starts_with("2 hits in "));
    }

    #[test]
    fn root_argument_must_stay_inside_configured_roots() {
        let (tmp, config) = setup();
        let sub = tmp.path().join("sub");
        let out = run_search(
            &config,
            json!({"query": "rust", "root": sub.display().to_string()}),
        )
        .unwrap();
        let found = hits(&out);
        assert_eq!(found.len(), 1);
        assert!(found[0]["path"].as_str().unwrap().ends_with("c.md"));
        // Outside root rejected.
        let outside = tmp.path().parent().unwrap().display().to_string();
        let err = run_search(&config, json!({"query": "rust", "root": outside})).unwrap_err();
        assert!(err.to_string().contains("outside"));
    }

    #[test]
    fn gitignore_can_be_disabled() {
        let (_tmp, mut config) = setup();
        config.tools.file_search.respect_gitignore = false;
        let out = run_search(&config, json!({"query": "rust"})).unwrap();
        let found = hits(&out);
        let paths: Vec<&str> = found.iter().map(|h| h["path"].as_str().unwrap()).collect();
        assert!(paths.iter().any(|p| p.ends_with("ignored.txt")));
    }

    #[test]
    fn missing_query_or_roots_is_rejected() {
        let (_tmp, config) = setup();
        assert!(run_search(&config, json!({})).is_err());
        let mut no_roots = Config::default();
        no_roots.tools.file_search.roots = vec!["/nonexistent-keyai-root".into()];
        let err = run_search(&no_roots, json!({"query": "x"})).unwrap_err();
        assert!(err.to_string().contains("roots"));
    }
}
