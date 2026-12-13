use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

const MAX_DISCOVERED_FILES: usize = 120;
const MAX_TOTAL_CONTEXT_BYTES: usize = 44_000;
const MAX_SINGLE_FILE_BYTES: usize = 6_000;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "data",
    "node_modules",
    ".venv",
    ".agents",
    ".gemini",
];

const CORE_PRIORITY_FILES: &[&str] = &[
    "README.md",
    "docs/mcp-contract.md",
    "docs/ci-cd-status.md",
    "Cargo.toml",
    "compose.yaml",
    "Dockerfile",
    ".github/workflows/ci.yml",
    "src/lib.rs",
    "src/main.rs",
    "src/bin/orchestrator.rs",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoFileSnippet {
    pub relative_path: String,
    pub content: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoContextSnapshot {
    pub file_tree: Vec<String>,
    pub snippets: Vec<RepoFileSnippet>,
}

pub fn build_repo_snapshot(
    repo_root: &Path,
    question: &str,
) -> Result<RepoContextSnapshot, io::Error> {
    let canonical_root = fs::canonicalize(repo_root)?;
    if !canonical_root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "repo_root must be a directory",
        ));
    }

    let mut file_tree = Vec::new();
    collect_files(&canonical_root, &canonical_root, &mut file_tree)?;
    file_tree.sort();

    let question_tokens = tokenize_question(question);
    let mut selected_order = Vec::new();
    let mut seen = HashSet::new();

    for path in &file_tree {
        let lower = path.to_ascii_lowercase();
        if question_tokens
            .iter()
            .any(|token| lower.contains(token.as_str()))
            && seen.insert(path.clone())
        {
            selected_order.push(path.clone());
        }
    }

    for core in CORE_PRIORITY_FILES {
        if file_tree.iter().any(|path| path == core) && seen.insert((*core).to_owned()) {
            selected_order.push((*core).to_owned());
        }
    }

    for path in &file_tree {
        if path.starts_with("src/") && seen.insert(path.clone()) {
            selected_order.push(path.clone());
        }
    }

    for path in &file_tree {
        if seen.insert(path.clone()) {
            selected_order.push(path.clone());
        }
    }

    let mut snippets = Vec::new();
    let mut remaining_bytes = MAX_TOTAL_CONTEXT_BYTES;

    for rel_path in selected_order {
        if remaining_bytes < 256 {
            break;
        }
        let full_path = canonical_root.join(&rel_path);
        let Ok(canonical_file) = fs::canonicalize(&full_path) else {
            continue;
        };
        if !canonical_file.starts_with(&canonical_root) {
            continue;
        }
        let Ok(bytes) = fs::read(&canonical_file) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };

        let budget = MAX_SINGLE_FILE_BYTES.min(remaining_bytes);
        let (snippet_text, truncated) = truncate_utf8_boundary(text, budget);
        if snippet_text.is_empty() {
            continue;
        }
        remaining_bytes = remaining_bytes.saturating_sub(snippet_text.len());
        snippets.push(RepoFileSnippet {
            relative_path: rel_path,
            content: snippet_text,
            truncated,
        });
    }

    Ok(RepoContextSnapshot {
        file_tree,
        snippets,
    })
}

fn collect_files(
    canonical_root: &Path,
    dir: &Path,
    out: &mut Vec<String>,
) -> Result<(), io::Error> {
    if out.len() >= MAX_DISCOVERED_FILES {
        return Ok(());
    }

    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    entries.sort();

    for path in entries {
        if out.len() >= MAX_DISCOVERED_FILES {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if meta.is_dir() {
            if IGNORED_DIRS.contains(&name) {
                continue;
            }
            collect_files(canonical_root, &path, out)?;
        } else if meta.is_file() && is_allowed_file(name) {
            let Ok(canonical_file) = fs::canonicalize(&path) else {
                continue;
            };
            if !canonical_file.starts_with(canonical_root) {
                continue;
            }
            if let Ok(rel) = canonical_file.strip_prefix(canonical_root) {
                let normalized = rel.to_string_lossy().replace('\\', "/");
                out.push(normalized);
            }
        }
    }

    Ok(())
}

fn is_allowed_file(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if lower == ".env"
        || lower.starts_with(".env.")
        || lower == "cargo.lock"
        || lower.ends_with(".sqlite3")
        || lower.ends_with(".sqlite3-journal")
        || lower.ends_with(".log")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.contains("secret")
        || lower.contains("credential")
    {
        return false;
    }

    matches!(
        lower.as_str(),
        "dockerfile" | ".dockerignore" | ".gitignore"
    ) || lower.ends_with(".md")
        || lower.ends_with(".rs")
        || lower.ends_with(".toml")
        || lower.ends_with(".yml")
        || lower.ends_with(".yaml")
        || lower.ends_with(".json")
}

fn tokenize_question(question: &str) -> Vec<String> {
    question
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '.' && ch != '/')
        .map(str::trim)
        .filter(|token| token.len() >= 3)
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

fn truncate_utf8_boundary(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir() -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "presentor-repo-ctx-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn reads_allowed_files_and_skips_sensitive_files() {
        let root = temp_dir();
        fs::create_dir_all(root.join("src")).expect("create src");
        fs::create_dir_all(root.join(".git")).expect("create .git");
        fs::write(root.join("README.md"), "# Demo Repo").expect("write readme");
        fs::write(root.join("src/gateway.rs"), "pub fn parse() {}").expect("write gateway");
        fs::write(root.join(".env"), "TELEGRAM_BOT_TOKEN=secret").expect("write .env");
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main").expect("write .git");
        fs::write(root.join("state.sqlite3"), "binary").expect("write db");

        let snapshot = build_repo_snapshot(&root, "Explain gateway.rs").expect("build snapshot");

        assert!(snapshot.file_tree.contains(&"README.md".to_owned()));
        assert!(snapshot.file_tree.contains(&"src/gateway.rs".to_owned()));
        assert!(!snapshot.file_tree.iter().any(|p| p.contains(".env")));
        assert!(!snapshot.file_tree.iter().any(|p| p.contains(".git")));
        assert!(!snapshot.file_tree.iter().any(|p| p.contains("sqlite3")));
        assert_eq!(snapshot.snippets[0].relative_path, "src/gateway.rs");

        let _ = fs::remove_dir_all(root);
    }
}
