//! `mgrep` — search the memory-layer filesystem.
//!
//! Usage: mgrep [FLAGS] PATTERN [PATH ...]
//!
//!   -i          case-insensitive
//!   -F          fixed-string (literal) match instead of regex
//!   -w          match whole words only
//!   -l          list matching file paths only
//!   -c          print a count of matching lines per file
//!   -n          number matching lines (default on; use -N to disable)
//!   -N          do not number lines
//!   PATTERN     a regex (or literal with -F)
//!   PATH ...    root-relative paths to search (default: ".", recursive)
//!
//! Directories are searched recursively. All paths are jailed to the memory
//! root. Output paths are root-relative so the vault's absolute location never
//! leaks.
//!
//! ── Semantic-recall seam ──────────────────────────────────────────────
//! Today `mgrep` is a deterministic literal/regex scan over rendered `.md`
//! files — it needs no daemon and works fully offline. When the memoryd daemon
//! exists, queries that want *meaning* rather than *text* should route through
//! `route_query` to the daemon's Tier-2 retrieval pipeline (BM25 + cosine +
//! RRF + rerank) instead of scanning files. That single function is the only
//! place that has to change; see its body for the integration point.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::exit;

use memfs::{display_rel, fail, jail, require_root, within_root, MemError};
use regex::RegexBuilder;

struct Opts {
    ignore_case: bool,
    fixed: bool,
    word: bool,
    files_only: bool,
    count: bool,
    number: bool,
    pattern: String,
    paths: Vec<String>,
}

fn parse_args() -> Result<Opts, String> {
    let mut ignore_case = false;
    let mut fixed = false;
    let mut word = false;
    let mut files_only = false;
    let mut count = false;
    let mut number = true;
    let mut positional: Vec<String> = Vec::new();
    let mut after_flags = false;

    for arg in std::env::args().skip(1) {
        if !after_flags && arg == "--" {
            after_flags = true;
        } else if !after_flags && arg.starts_with('-') && arg.len() > 1 {
            for ch in arg.chars().skip(1) {
                match ch {
                    'i' => ignore_case = true,
                    'F' => fixed = true,
                    'w' => word = true,
                    'l' => files_only = true,
                    'c' => count = true,
                    'n' => number = true,
                    'N' => number = false,
                    other => return Err(format!("unknown flag -{other}")),
                }
            }
        } else {
            positional.push(arg);
        }
    }

    if positional.is_empty() {
        return Err("usage: mgrep [FLAGS] PATTERN [PATH ...]".to_string());
    }
    let pattern = positional.remove(0);
    if positional.is_empty() {
        positional.push(".".to_string());
    }
    Ok(Opts {
        ignore_case,
        fixed,
        word,
        files_only,
        count,
        number,
        pattern,
        paths: positional,
    })
}

fn main() {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("mgrep: {e}");
            exit(2);
        }
    };

    let root = match require_root() {
        Ok(r) => r,
        Err(e) => exit(fail("mgrep", &e)),
    };

    exit(route_query(&root, &opts));
}

/// Entry point for a query. Currently always runs the deterministic literal /
/// regex scan. This is the seam where a future daemon-backed semantic recall
/// would branch in (e.g. when `$MEMORYD_SOCKET` is set or a `--semantic` flag
/// is passed), falling back to `literal_search` when the daemon is unavailable
/// so offline behaviour never regresses.
fn route_query(root: &Path, opts: &Opts) -> i32 {
    // TODO(daemon): if a memoryd socket is reachable, send the query to the
    // Tier-2 retrieval pipeline and stream back ranked root-relative paths.
    // For now, fall through to deterministic local search.
    literal_search(root, opts)
}

fn literal_search(root: &Path, opts: &Opts) -> i32 {
    let mut pattern = if opts.fixed {
        regex::escape(&opts.pattern)
    } else {
        opts.pattern.clone()
    };
    if opts.word {
        pattern = format!(r"\b(?:{pattern})\b");
    }
    let re = match RegexBuilder::new(&pattern)
        .case_insensitive(opts.ignore_case)
        .build()
    {
        Ok(re) => re,
        Err(e) => {
            eprintln!("mgrep: invalid pattern: {e}");
            return 2;
        }
    };

    let mut files: Vec<std::path::PathBuf> = Vec::new();
    let mut code = 1; // 1 = no matches, like grep
    for p in &opts.paths {
        let target = match jail(root, p) {
            Ok(t) => t,
            Err(e) => {
                code = fail("mgrep", &e);
                continue;
            }
        };
        if !target.exists() {
            eprintln!("mgrep: {p}: no such entry");
            code = 2;
            continue;
        }
        if let Err(e) = collect_files(root, &target, &mut files) {
            code = fail("mgrep", &e);
        }
    }

    let mut any_match = false;
    for file in files {
        match search_file(root, &file, &re, opts) {
            Ok(true) => any_match = true,
            Ok(false) => {}
            Err(e) => {
                eprintln!("mgrep: {}: {e}", display_rel(root, &file));
                if code == 1 {
                    code = 2;
                }
            }
        }
    }

    if any_match {
        0
    } else {
        code
    }
}

/// Recursively gather regular files under `path`, in sorted order so output is
/// deterministic. Skips dot-entries and any entry that resolves outside the
/// memory root (a symlink pointing out of the vault).
fn collect_files(root: &Path, path: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<(), MemError> {
    if !within_root(root, path) {
        return Ok(());
    }
    if path.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if !path.is_dir() {
        return Ok(());
    }
    let mut entries: Vec<_> = std::fs::read_dir(path)
        .map_err(|e| MemError::Io(path.to_path_buf(), e))?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let child = entry.path();
        // Skip anything that escapes the vault via a symlink.
        if !within_root(root, &child) {
            continue;
        }
        if child.is_dir() {
            collect_files(root, &child, out)?;
        } else if child.is_file() {
            out.push(child);
        }
    }
    Ok(())
}

/// Search a single file. Returns Ok(true) if it had at least one match.
fn search_file(
    root: &Path,
    file: &Path,
    re: &regex::Regex,
    opts: &Opts,
) -> std::io::Result<bool> {
    let rel = display_rel(root, file);
    let mut reader = BufReader::new(File::open(file)?);

    // Skip binary files: peek the first chunk for a NUL byte.
    if looks_binary(&mut reader)? {
        return Ok(false);
    }

    let mut matched = false;
    let mut match_count = 0u64;
    let mut lineno = 0u64;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        lineno += 1;
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\n', '\r']);
        if re.is_match(line) {
            matched = true;
            match_count += 1;
            if !opts.files_only && !opts.count {
                if opts.number {
                    println!("{rel}:{lineno}:{line}");
                } else {
                    println!("{rel}:{line}");
                }
            }
        }
    }

    if matched && opts.files_only {
        println!("{rel}");
    } else if matched && opts.count {
        println!("{rel}:{match_count}");
    }
    Ok(matched)
}

/// Heuristic binary detection: a NUL byte in the first 8 KiB. The buffered
/// reader is left positioned at the start so the real scan re-reads from byte 0.
fn looks_binary<R: BufRead + Read>(reader: &mut R) -> std::io::Result<bool> {
    let peek = reader.fill_buf()?;
    let window = &peek[..peek.len().min(8192)];
    Ok(window.contains(&0))
}
