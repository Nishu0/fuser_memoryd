//! Computed-content helpers for the FUSE mount's virtual surfaces.
//!
//! These are the deterministic, daemon-free stand-ins for the architecture's
//! computed filesystem: reading `recall/<query>` runs [`search`], and reading
//! `profile.md` runs [`profile`]. Both operate purely over the rendered `.md`
//! files in the vault — no SQLite, no model, fully offline. When the memoryd
//! daemon exists, these are the two functions that would delegate to its
//! Tier-2 retrieval / profile rendering instead.

use std::fs;
use std::path::{Path, PathBuf};

use crate::within_root;

const MAX_FILES: usize = 10;
const MAX_SNIPPETS_PER_FILE: usize = 5;
const BINARY_SNIFF: usize = 8192;

/// Run a ranked keyword search over the vault and render the result as text.
///
/// The query is split into lowercase terms; every text file is scored by total
/// term frequency, and the top files are returned with their best matching
/// lines as `path:lineno: line`. This is the honest, buildable version of
/// "`cat recall/<query>` does search" — ranked, not just literal.
pub fn search(root: &Path, query: &str) -> String {
    let terms = terms_of(query);
    if terms.is_empty() {
        return format!("# recall: (empty query)\n\nNothing to search for in '{query}'.\n");
    }

    let mut files = Vec::new();
    collect_text_files(root, root, &mut files);

    let mut scored: Vec<Scored> = Vec::new();
    for file in &files {
        if let Some(hit) = score_file(root, file, &terms) {
            scored.push(hit);
        }
    }
    scored.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.rel.cmp(&b.rel)));

    let mut out = String::new();
    out.push_str(&format!(
        "# recall: {query}\n\n_Computed ranked search over {} files — terms: {}_\n\n",
        files.len(),
        terms.join(", ")
    ));
    if scored.is_empty() {
        out.push_str("No matches.\n");
        return out;
    }
    for hit in scored.into_iter().take(MAX_FILES) {
        out.push_str(&format!("## {} (score {})\n", hit.rel, hit.score));
        for (lineno, line) in hit.snippets {
            out.push_str(&format!("{}:{}: {}\n", hit.rel, lineno, line.trim_end()));
        }
        out.push('\n');
    }
    out
}

/// Render a synthesized profile of the vault: its top-level topics and a peek
/// at each. A computed view, not a stored file.
pub fn profile(root: &Path) -> String {
    let mut out = String::new();
    out.push_str("# profile\n\n_Computed overview of the memory vault._\n\n");

    let mut dirs = Vec::new();
    let mut top_files = Vec::new();
    if let Ok(rd) = fs::read_dir(root) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if !within_root(root, &path) {
                continue;
            }
            if path.is_dir() {
                dirs.push((name, path));
            } else if path.is_file() {
                top_files.push(name);
            }
        }
    }
    dirs.sort();
    top_files.sort();

    if !dirs.is_empty() {
        out.push_str("## Topics\n");
        for (name, path) in &dirs {
            let mut files = Vec::new();
            collect_text_files(root, path, &mut files);
            out.push_str(&format!("- `{name}/` — {} file(s)\n", files.len()));
        }
        out.push('\n');
    }
    if !top_files.is_empty() {
        out.push_str("## Top-level notes\n");
        for name in &top_files {
            out.push_str(&format!("- `{name}`\n"));
        }
        out.push('\n');
    }
    if dirs.is_empty() && top_files.is_empty() {
        out.push_str("_The vault is empty._\n");
    }
    out
}

struct Scored {
    rel: String,
    score: u64,
    snippets: Vec<(u64, String)>,
}

fn terms_of(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect();
    terms.sort();
    terms.dedup();
    terms
}

fn score_file(root: &Path, file: &Path, terms: &[String]) -> Option<Scored> {
    let bytes = fs::read(file).ok()?;
    if bytes.iter().take(BINARY_SNIFF).any(|b| *b == 0) {
        return None; // binary
    }
    let text = String::from_utf8_lossy(&bytes);
    let lower = text.to_lowercase();

    let mut score = 0u64;
    for term in terms {
        score += lower.matches(term.as_str()).count() as u64;
    }
    if score == 0 {
        return None;
    }

    let mut snippets = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let ll = line.to_lowercase();
        if terms.iter().any(|t| ll.contains(t.as_str())) {
            snippets.push((i as u64 + 1, line.to_string()));
            if snippets.len() >= MAX_SNIPPETS_PER_FILE {
                break;
            }
        }
    }
    Some(Scored { rel: crate::display_rel(root, file), score, snippets })
}

/// Recursively collect regular text files under `dir`, skipping dot-entries and
/// any path that escapes the root via a symlink.
fn collect_text_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !within_root(root, &path) {
            continue;
        }
        if path.is_dir() {
            collect_text_files(root, &path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_vault(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("memfs-recall-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("personal/health")).unwrap();
        fs::create_dir_all(dir.join("projects/auth")).unwrap();
        fs::write(
            dir.join("personal/health/medications.md"),
            "metformin 500mg\nlisinopril\n",
        )
        .unwrap();
        fs::write(
            dir.join("projects/auth/jwt-rotation.md"),
            "standardized on jsonwebtoken v9\nrotate secret every 90 days\n",
        )
        .unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn search_finds_and_ranks_matches() {
        let root = temp_vault("search");
        let out = search(&root, "jsonwebtoken rotate");
        assert!(out.contains("projects/auth/jwt-rotation.md"), "out: {out}");
        assert!(out.contains("jsonwebtoken"));
        // A query term that doesn't appear should not pull in the meds file.
        assert!(!out.contains("medications.md"), "out: {out}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn search_empty_query_is_handled() {
        let root = temp_vault("empty");
        let out = search(&root, "   ");
        assert!(out.contains("empty query"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn profile_lists_topics() {
        let root = temp_vault("profile");
        let out = profile(&root);
        assert!(out.contains("`personal/`"));
        assert!(out.contains("`projects/`"));
        let _ = fs::remove_dir_all(&root);
    }
}
