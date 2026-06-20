//! `mcat` — print memory-layer files to stdout.
//!
//! Usage: mcat [-n] PATH [PATH ...]
//!
//!   -n          number output lines
//!   PATH ...    root-relative file paths
//!
//! All paths are jailed to the memory root. Directories are rejected (use
//! `mls`). When the daemon exists, virtual paths such as
//! `personal/health/current.md` or `recall/<query>` will be rendered on demand
//! here — for now this reads the rendered `.md` files on disk.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::process::exit;

use memfs::{fail, jail, require_root};

fn main() {
    let mut number = false;
    let mut paths: Vec<String> = Vec::new();
    let mut after_flags = false;
    for arg in std::env::args().skip(1) {
        if !after_flags && arg == "--" {
            after_flags = true;
        } else if !after_flags && arg == "-n" {
            number = true;
        } else if !after_flags && arg.starts_with('-') && arg.len() > 1 {
            eprintln!("mcat: unknown flag {arg}");
            exit(2);
        } else {
            paths.push(arg);
        }
    }

    if paths.is_empty() {
        eprintln!("mcat: usage: mcat [-n] PATH [PATH ...]");
        exit(2);
    }

    let root = match require_root() {
        Ok(r) => r,
        Err(e) => exit(fail("mcat", &e)),
    };

    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut code = 0;
    let mut lineno = 1u64;

    for p in &paths {
        let target = match jail(&root, p) {
            Ok(t) => t,
            Err(e) => {
                code = fail("mcat", &e);
                continue;
            }
        };
        if target.is_dir() {
            eprintln!("mcat: {p}: is a directory");
            code = 1;
            continue;
        }
        let file = match File::open(&target) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("mcat: {p}: {e}");
                code = 1;
                continue;
            }
        };
        let mut reader = BufReader::new(file);
        if let Err(e) = emit(&mut reader, &mut out, number, &mut lineno) {
            eprintln!("mcat: {p}: {e}");
            code = 1;
        }
    }
    exit(code);
}

fn emit<R: BufRead, W: Write>(
    reader: &mut R,
    out: &mut W,
    number: bool,
    lineno: &mut u64,
) -> io::Result<()> {
    if !number {
        return io::copy(reader, out).map(|_| ());
    }
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        write!(out, "{:>6}\t", lineno)?;
        out.write_all(&line)?;
        *lineno += 1;
    }
    Ok(())
}
