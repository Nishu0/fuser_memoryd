# memoryd-fs — jailed `ls` / `cat` / `grep` for a memory layer

Three small Rust binaries that give an agent the shell reflexes it already has
(`ls`, `cat`, `grep`) **scoped to a single memory-layer root**. They are
deliberately not general-purpose tools: every path is reinterpreted as
root-relative and locked inside the memory root, so an agent can navigate and
read its memory but is structurally unable to touch anything else on the
machine.

| Binary  | Role                          | Analogue |
| ------- | ----------------------------- | -------- |
| `mls`   | list memory entries           | `ls`     |
| `mcat`  | print memory files            | `cat`    |
| `mgrep` | search memory contents        | `grep`   |

Named with an `m` prefix so they never shadow the real `ls`/`cat`/`grep`.

## The memory root

Resolved once, the same way by all three commands:

1. `$MEMORYD_ROOT` if set (a leading `~` is expanded).
2. Otherwise `~/.memoryd/vault`.

The root must exist; commands error cleanly if it doesn't. Every argument is
treated as **relative to this root**:

- `mcat /personal/health/x.md` and `mcat personal/health/x.md` are the same
  file inside the root (a leading `/` does not mean the system root).
- `..` is resolved lexically and **cannot climb above the root** —
  `mcat ../secret` is denied.
- A symlink inside the vault that points outside it is rejected, both on direct
  access and during recursive `mgrep`/`mls -R` traversal. Internal data never
  leaks out of the vault.

## Usage

```sh
export MEMORYD_ROOT=~/.memoryd/vault   # or rely on the default

mls                                    # list the root
mls -R                                 # recurse the whole tree
mls -l personal/health                 # long format (type, size, name)

mcat personal/health/medications.md    # print a file
mcat -n projects/auth/jwt-rotation.md  # with line numbers

mgrep jsonwebtoken                      # regex search, whole vault, recursive
mgrep -i secret projects/               # case-insensitive, scoped subtree
mgrep -F "v9.0.1"                       # literal (fixed-string) match
mgrep -w rotate                         # whole-word match
mgrep -l antibiotics                    # list matching files only
mgrep -c medications                    # count matches per file
```

### Flags

- `mls`  — `-a` (dotfiles), `-l` (long), `-R` (recursive)
- `mcat` — `-n` (number lines)
- `mgrep` — `-i` (ignore case), `-F` (literal), `-w` (word), `-l` (files only),
  `-c` (count), `-n`/`-N` (line numbers, on by default)

`mgrep` patterns use the modern `regex` crate syntax (`a|b`, not `a\|b`).
Searches are recursive by default and skip binary files and dot-entries.

## Build

```sh
cargo build --release       # binaries land in target/release/{mls,mcat,mgrep}
cargo test                  # jail / path-normalization tests
```

Install onto `PATH`, e.g.:

```sh
install target/release/mls target/release/mcat target/release/mgrep ~/.local/bin/
```

## Notes for wiring into memoryd

`mgrep` today is a deterministic literal/regex scan over the rendered `.md`
files — no daemon, fully offline. The single function `route_query` in
`src/bin/mgrep.rs` is the seam where a future daemon-backed **semantic recall**
(Tier-2 BM25 + cosine + RRF + rerank) plugs in, with the local scan as the
offline fallback so behaviour never regresses when the daemon is down. Likewise
`mcat` is where on-demand virtual paths (`.../current.md`, `recall/<query>`)
would be rendered from the store rather than read from disk.
