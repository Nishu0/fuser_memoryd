//! `mls` — list entries in the memory-layer filesystem.
//!
//! Usage: mls [-a] [-l] [-R] [PATH ...]
//!
//!   -a          include dot-entries
//!   -l          long format (type, size, name)
//!   -R          recurse into subdirectories
//!   PATH ...    root-relative paths (default: ".")
//!
//! Directories are shown with a trailing `/`. All paths are jailed to the
//! memory root; nothing outside it is reachable.

use std::fs;
use std::path::Path;
use std::process::exit;

use memfs::{display_rel, fail, jail, require_root, within_root, MemError};

struct Opts {
    all: bool,
    long: bool,
    recursive: bool,
    paths: Vec<String>,
}

fn parse_args() -> Result<Opts, String> {
    let mut opts = Opts { all: false, long: false, recursive: false, paths: Vec::new() };
    let mut after_flags = false;
    for arg in std::env::args().skip(1) {
        if !after_flags && arg == "--" {
            after_flags = true;
        } else if !after_flags && arg.starts_with('-') && arg.len() > 1 {
            for ch in arg.chars().skip(1) {
                match ch {
                    'a' => opts.all = true,
                    'l' => opts.long = true,
                    'R' => opts.recursive = true,
                    other => return Err(format!("unknown flag -{other}")),
                }
            }
        } else {
            opts.paths.push(arg);
        }
    }
    if opts.paths.is_empty() {
        opts.paths.push(".".to_string());
    }
    Ok(opts)
}

fn main() {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("mls: {e}");
            exit(2);
        }
    };

    let root = match require_root() {
        Ok(r) => r,
        Err(e) => exit(fail("mls", &e)),
    };

    let mut code = 0;
    let multi = opts.paths.len() > 1;
    for (i, p) in opts.paths.iter().enumerate() {
        let target = match jail(&root, p) {
            Ok(t) => t,
            Err(e) => {
                code = fail("mls", &e);
                continue;
            }
        };
        if !target.exists() {
            eprintln!("mls: {p}: no such entry");
            code = 1;
            continue;
        }
        if target.is_file() {
            // Listing a file just echoes its name, like real `ls`.
            println!("{}", display_rel(&root, &target));
            continue;
        }
        if multi || opts.recursive {
            if i > 0 {
                println!();
            }
            println!("{}:", display_rel(&root, &target));
        }
        if let Err(e) = list_dir(&root, &target, &opts) {
            code = fail("mls", &e);
        }
    }
    exit(code);
}

fn list_dir(root: &Path, dir: &Path, opts: &Opts) -> Result<(), MemError> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| MemError::Io(dir.to_path_buf(), e))?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());

    let mut subdirs = Vec::new();
    for entry in &entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !opts.all && name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let is_dir = path.is_dir();
        if opts.long {
            print_long(&name, &path, is_dir);
        } else if is_dir {
            println!("{name}/");
        } else {
            println!("{name}");
        }
        // Only descend into real subdirectories of the vault, never through a
        // symlink that escapes the root.
        if opts.recursive && is_dir && within_root(root, &path) {
            subdirs.push(path);
        }
    }

    for sub in subdirs {
        println!();
        println!("{}:", display_rel(root, &sub));
        list_dir(root, &sub, opts)?;
    }
    Ok(())
}

fn print_long(name: &str, path: &Path, is_dir: bool) {
    let (kind, size) = match fs::metadata(path) {
        Ok(m) => (if is_dir { 'd' } else { '-' }, m.len()),
        Err(_) => ('?', 0),
    };
    let display = if is_dir { format!("{name}/") } else { name.to_string() };
    println!("{kind} {size:>10}  {display}");
}
