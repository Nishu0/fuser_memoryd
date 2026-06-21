# memoryd-fs — a memory layer your agent reaches with `ls` / `cat` / `grep`

Two surfaces over one jailed memory root, so an agent can navigate and read its
memory with reflexes it already has, while being structurally unable to touch
anything else on the machine:

1. **CLI tools** (`mls` / `mcat` / `mgrep`) — jailed `ls`/`cat`/`grep` that work
   anywhere, no daemon, fully offline.
2. **A real FUSE mount** (`memoryfs`, built on [`cberner/fuser`]) — mounts the
   vault so the *real* `ls`/`cat`/`grep` work against it, **plus** computed
   virtual paths (`recall/<query>`, `profile.md`) rendered live on read.

[`cberner/fuser`]: https://github.com/cberner/fuser

| Binary     | Role                                   | Analogue |
| ---------- | -------------------------------------- | -------- |
| `mls`      | list memory entries                    | `ls`     |
| `mcat`     | print memory files                     | `cat`    |
| `mgrep`    | search memory contents                 | `grep`   |
| `memoryfs` | mount the vault as a FUSE filesystem   | —        |

The CLI tools are named with an `m` prefix so they never shadow the real
`ls`/`cat`/`grep`. The FUSE mount is the opposite bet: it makes the *real*
commands work, by serving a computed filesystem the kernel routes to.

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

## The FUSE mount (`memoryfs`)

`memoryfs` mounts the vault read-only so the **real** `ls`/`cat`/`grep` work
against it, and adds computed virtual surfaces:

```
~/brain/                               (the mount)
  personal/health/medications.md       real file  (passthrough)
  projects/auth/jwt-rotation.md        real file  (passthrough)
  profile.md                           computed on read (vault overview)
  recall/<query>                       computed on read (ranked search)
```

So `cat ~/brain/recall/"secret rotation"` runs a ranked search and returns the
result as text; `cat ~/brain/profile.md` renders a live overview. The query
lives in the path and the content is computed by the daemon — the honest,
buildable version of "`cat` does search", with no SQLite or model required yet.
The same jail applies inside the mount: real symlinks that escape the vault are
hidden.

### Install a FUSE provider (macOS, Apple Silicon)

Use **fuse-t** — userspace, NFS-based, **no kernel extension, no reboot**:

```sh
brew install pkg-config
brew tap macos-fuse-t/cask
brew install fuse-t
```

(macFUSE also works but needs a kernel extension; on Apple Silicon that means
Recovery Mode + Reduced Security + a reboot. fuse-t avoids all of it.)

### Build and mount

```sh
cargo build --release --features fuse        # builds target/release/memoryfs
mkdir -p ~/brain
MEMORYD_ROOT=~/.memoryd/vault ./target/release/memoryfs ~/brain
# in another shell:
ls ~/brain
cat ~/brain/profile.md
cat ~/brain/recall/"jwt rotation"
# Ctrl-C the memoryfs process to unmount
```

Mountpoint resolution: first CLI arg, else `$MEMORYD_MOUNT`, else `~/brain`.

## Build

```sh
cargo build --release       # CLI tools only — no FUSE toolchain needed
cargo test                  # jail + recall tests (8)
cargo build --release --features fuse   # also builds memoryfs (needs fuse-t + pkg-config)
```

The `memoryfs` binary is gated behind the `fuse` feature, so a plain
`cargo build` of the CLI tools never requires libfuse or pkg-config. To
type-check `memoryfs` without installing a provider:

```sh
cargo check --features "fuse,fuser/macos-no-mount"
```

Install onto `PATH`, e.g.:

```sh
install target/release/mls target/release/mcat target/release/mgrep ~/.local/bin/
install target/release/memoryfs ~/.local/bin/    # if built with --features fuse
```

## Notes for wiring into memoryd

Search/recall is deterministic and offline today:

- `mgrep`'s `route_query` (`src/bin/mgrep.rs`) and `recall::search`
  (`src/recall.rs`) are the seams where a future daemon-backed **semantic
  recall** (Tier-2 BM25 + cosine + RRF + rerank) plugs in, with the local scan
  as the offline fallback so behaviour never regresses when the daemon is down.
- In the FUSE mount, `recall/<query>` and `profile.md` are rendered by
  `recall::search` / `recall::profile`. Pointing those two functions at the
  daemon is the whole integration; the filesystem plumbing doesn't change.
- The mount is read-only for now. `write()` (push content through the ingestion
  gate, tagged with an `agent_id`/`scope`) is the natural next addition.
