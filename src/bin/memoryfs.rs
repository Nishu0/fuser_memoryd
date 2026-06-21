//! `memoryfs` — a real FUSE filesystem over the memoryd memory layer.
//!
//! Built on `cberner/fuser` (the de-facto Rust FUSE crate). On macOS it links
//! against a libfuse-compatible provider; `fuse-t` is recommended (userspace,
//! NFS-based, no kernel extension). See the README for install + mount steps.
//!
//! What it serves (read-only):
//!   * **passthrough** — every real `.md` file under the vault root is visible,
//!     so native `ls`/`cat`/`grep` work against the mount directly;
//!   * **`recall/<query>`** — a virtual directory; reading a path under it runs
//!     a ranked search and returns the result as text (computed on read);
//!   * **`profile.md`** — a computed overview of the vault, rendered on read.
//!
//! Everything is jailed to the vault root: real symlinks that escape the root
//! are hidden, exactly like the `mls`/`mcat`/`mgrep` commands.
//!
//! This binary only builds with `--features fuse` (which pulls in `fuser` and
//! `libc`), so the default `cargo build` of the CLI tools needs no FUSE
//! toolchain installed.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fuser::{
    AccessFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, Request,
};

use memfs::{fail, recall, require_root, within_root};

/// FUSE root inode is always 1.
const ROOT_INO: u64 = 1;
/// Attribute/entry cache lifetime handed to the kernel.
const TTL: Duration = Duration::from_secs(1);
const GEN: Generation = Generation(0);
const BLKSIZE: u32 = 4096;

/// A node in the computed tree. Real nodes passthrough to disk; the rest are
/// virtual surfaces rendered on demand.
#[derive(Clone)]
enum Node {
    /// A real, canonical path inside the vault root.
    Real(PathBuf),
    /// The virtual `recall/` directory at the root.
    RecallDir,
    /// A virtual `recall/<query>` result file.
    Recall(String),
    /// The computed `profile.md` at the root.
    Profile,
}

impl Node {
    /// Stable identity used to dedupe inodes across repeated lookups.
    fn key(&self) -> String {
        match self {
            Node::Real(p) => format!("R:{}", p.display()),
            Node::RecallDir => "V:recall".to_string(),
            Node::Recall(q) => format!("V:recall/{q}"),
            Node::Profile => "V:profile".to_string(),
        }
    }
}

struct Inner {
    next_ino: u64,
    nodes: HashMap<u64, Node>,
    by_key: HashMap<String, u64>,
    /// Cached rendered bytes for virtual files, keyed by inode.
    vcache: HashMap<u64, Arc<Vec<u8>>>,
}

impl Inner {
    /// Assign (or reuse) an inode for a node.
    fn intern(&mut self, node: Node) -> u64 {
        let key = node.key();
        if let Some(&ino) = self.by_key.get(&key) {
            return ino;
        }
        let ino = self.next_ino;
        self.next_ino += 1;
        self.by_key.insert(key, ino);
        self.nodes.insert(ino, node);
        ino
    }

    /// Render (and cache) the bytes of a virtual file inode.
    fn content(&mut self, ino: u64, root: &Path) -> Arc<Vec<u8>> {
        if let Some(c) = self.vcache.get(&ino) {
            return c.clone();
        }
        let bytes = match self.nodes.get(&ino).cloned() {
            Some(Node::Recall(q)) => recall::search(root, &q).into_bytes(),
            Some(Node::Profile) => recall::profile(root).into_bytes(),
            _ => Vec::new(),
        };
        let arc = Arc::new(bytes);
        self.vcache.insert(ino, arc.clone());
        arc
    }
}

struct MemoryFs {
    root: PathBuf,
    uid: u32,
    gid: u32,
    start: SystemTime,
    inner: Mutex<Inner>,
}

impl MemoryFs {
    fn new(root: PathBuf) -> Self {
        let mut nodes = HashMap::new();
        let mut by_key = HashMap::new();
        let root_node = Node::Real(root.clone());
        by_key.insert(root_node.key(), ROOT_INO);
        nodes.insert(ROOT_INO, root_node);
        MemoryFs {
            root,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            start: SystemTime::now(),
            inner: Mutex::new(Inner { next_ino: ROOT_INO + 1, nodes, by_key, vcache: HashMap::new() }),
        }
    }

    /// True when `dir` is the vault root (where virtual surfaces are injected).
    fn is_root(&self, dir: &Path) -> bool {
        dir == self.root
    }

    fn attr_for(&self, inner: &mut Inner, ino: u64) -> Option<FileAttr> {
        let node = inner.nodes.get(&ino)?.clone();
        let (kind, perm, nlink, size, times) = match &node {
            Node::Real(p) => {
                let meta = fs::metadata(p).ok()?;
                if meta.is_dir() {
                    (FileType::Directory, 0o555, 2, 0, self.times(&meta))
                } else {
                    (FileType::RegularFile, 0o444, 1, meta.len(), self.times(&meta))
                }
            }
            Node::RecallDir => (FileType::Directory, 0o555, 2, 0, self.epoch()),
            Node::Recall(_) | Node::Profile => {
                let bytes = inner.content(ino, &self.root);
                (FileType::RegularFile, 0o444, 1, bytes.len() as u64, self.epoch())
            }
        };
        let (atime, mtime, ctime, crtime) = times;
        Some(FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime,
            mtime,
            ctime,
            crtime,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLKSIZE,
            flags: 0,
        })
    }

    fn times(&self, meta: &fs::Metadata) -> (SystemTime, SystemTime, SystemTime, SystemTime) {
        let m = meta.modified().unwrap_or(self.start);
        let a = meta.accessed().unwrap_or(m);
        let c = meta.created().unwrap_or(m);
        (a, m, m, c)
    }

    fn epoch(&self) -> (SystemTime, SystemTime, SystemTime, SystemTime) {
        (self.start, self.start, self.start, self.start)
    }
}

impl Filesystem for MemoryFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let mut inner = self.inner.lock().unwrap();
        let parent_node = match inner.nodes.get(&parent.0) {
            Some(n) => n.clone(),
            None => return reply.error(Errno::ENOENT),
        };

        let child = match &parent_node {
            Node::Real(dir) => {
                let nm = name.to_string_lossy();
                if self.is_root(dir) && nm == "recall" && !self.root.join("recall").exists() {
                    Some(Node::RecallDir)
                } else if self.is_root(dir)
                    && nm == "profile.md"
                    && !self.root.join("profile.md").exists()
                {
                    Some(Node::Profile)
                } else {
                    // Real child: must exist and resolve inside the root.
                    match dir.join(name).canonicalize() {
                        Ok(c) if within_root(&self.root, &c) => Some(Node::Real(c)),
                        _ => None,
                    }
                }
            }
            // Any name under recall/ is a valid query.
            Node::RecallDir => Some(Node::Recall(name.to_string_lossy().into_owned())),
            // Files have no children.
            Node::Recall(_) | Node::Profile => None,
        };

        let node = match child {
            Some(n) => n,
            None => return reply.error(Errno::ENOENT),
        };
        let ino = inner.intern(node);
        match self.attr_for(&mut inner, ino) {
            Some(attr) => reply.entry(&TTL, &attr, GEN),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.nodes.contains_key(&ino.0) {
            return reply.error(Errno::ENOENT);
        }
        match self.attr_for(&mut inner, ino.0) {
            Some(attr) => reply.attr(&TTL, &attr),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let inner = self.inner.lock().unwrap();
        match inner.nodes.get(&ino.0) {
            // Computed files use direct I/O so a stale page cache never masks a
            // freshly rendered result.
            Some(Node::Recall(_)) | Some(Node::Profile) => {
                reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO)
            }
            Some(_) => reply.opened(FileHandle(0), FopenFlags::empty()),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let inner = self.inner.lock().unwrap();
        if inner.nodes.contains_key(&ino.0) {
            reply.opened(FileHandle(0), FopenFlags::empty());
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let mut inner = self.inner.lock().unwrap();
        let node = match inner.nodes.get(&ino.0) {
            Some(n) => n.clone(),
            None => return reply.error(Errno::ENOENT),
        };
        match node {
            Node::Real(p) => {
                if p.is_dir() {
                    return reply.error(Errno::EISDIR);
                }
                match read_at(&p, offset, size) {
                    Ok(buf) => reply.data(&buf),
                    Err(_) => reply.error(Errno::EIO),
                }
            }
            Node::RecallDir => reply.error(Errno::EISDIR),
            Node::Recall(_) | Node::Profile => {
                let bytes = inner.content(ino.0, &self.root);
                reply.data(slice(&bytes, offset, size));
            }
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let mut inner = self.inner.lock().unwrap();
        let node = match inner.nodes.get(&ino.0) {
            Some(n) => n.clone(),
            None => return reply.error(Errno::ENOENT),
        };

        let mut entries: Vec<(u64, FileType, String)> = vec![
            (ino.0, FileType::Directory, ".".to_string()),
            (ino.0, FileType::Directory, "..".to_string()),
        ];

        match &node {
            Node::Real(dir) => {
                if let Ok(rd) = fs::read_dir(dir) {
                    let mut items: Vec<_> = rd.flatten().collect();
                    items.sort_by_key(|e| e.file_name());
                    for e in items {
                        let nm = e.file_name().to_string_lossy().into_owned();
                        if nm.starts_with('.') {
                            continue;
                        }
                        // Resolve + jail: skip anything that escapes the root.
                        let canon = match e.path().canonicalize() {
                            Ok(c) if within_root(&self.root, &c) => c,
                            _ => continue,
                        };
                        let kind = if canon.is_dir() {
                            FileType::Directory
                        } else {
                            FileType::RegularFile
                        };
                        let cino = inner.intern(Node::Real(canon));
                        entries.push((cino, kind, nm));
                    }
                }
                // Inject the virtual surfaces at the root (unless shadowed by a
                // real file of the same name).
                if self.is_root(dir) {
                    if !self.root.join("recall").exists() {
                        let i = inner.intern(Node::RecallDir);
                        entries.push((i, FileType::Directory, "recall".to_string()));
                    }
                    if !self.root.join("profile.md").exists() {
                        let i = inner.intern(Node::Profile);
                        entries.push((i, FileType::RegularFile, "profile.md".to_string()));
                    }
                }
            }
            // recall/ has no enumerable children — queries are open-ended.
            Node::RecallDir => {}
            _ => return reply.error(Errno::ENOTDIR),
        }

        for (i, (eino, kind, nm)) in entries.into_iter().enumerate().skip(offset as usize) {
            // offset is the index of the *next* entry to return.
            if reply.add(INodeNo(eino), i as u64 + 1, kind, &nm) {
                break;
            }
        }
        reply.ok();
    }

    fn access(&self, _req: &Request, ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        let inner = self.inner.lock().unwrap();
        if inner.nodes.contains_key(&ino.0) {
            reply.ok();
        } else {
            reply.error(Errno::ENOENT);
        }
    }
}

/// Read `size` bytes from `path` starting at `offset` without loading the whole
/// file.
fn read_at(path: &Path, offset: u64, size: u32) -> std::io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut buf = vec![0u8; size as usize];
    let n = file.read_at(&mut buf, offset)?;
    buf.truncate(n);
    Ok(buf)
}

/// Slice cached virtual-file bytes for a `read` at (offset, size).
fn slice(bytes: &[u8], offset: u64, size: u32) -> &[u8] {
    let start = offset as usize;
    if start >= bytes.len() {
        return &[];
    }
    let end = (start + size as usize).min(bytes.len());
    &bytes[start..end]
}

fn main() {
    // Mountpoint: first positional arg, else $MEMORYD_MOUNT, else ~/brain.
    let arg = std::env::args().nth(1);
    let mountpoint = match arg {
        Some(a) if a == "-h" || a == "--help" => {
            eprintln!("usage: memoryfs [MOUNTPOINT]   (default: $MEMORYD_MOUNT or ~/brain)");
            eprintln!("  serves the vault at $MEMORYD_ROOT (default ~/.memoryd/vault), read-only");
            exit(0);
        }
        Some(a) => PathBuf::from(a),
        None => match std::env::var_os("MEMORYD_MOUNT") {
            Some(m) => PathBuf::from(m),
            None => match std::env::var_os("HOME") {
                Some(h) => PathBuf::from(h).join("brain"),
                None => {
                    eprintln!("memoryfs: no mountpoint given and $HOME is unset");
                    exit(2);
                }
            },
        },
    };

    let root = match require_root() {
        Ok(r) => r,
        Err(e) => exit(fail("memoryfs", &e)),
    };

    if !mountpoint.exists() {
        if let Err(e) = fs::create_dir_all(&mountpoint) {
            eprintln!("memoryfs: cannot create mountpoint {}: {e}", mountpoint.display());
            exit(1);
        }
    }

    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::RO,
        MountOption::FSName("memoryd".to_string()),
        MountOption::Subtype("memoryd".to_string()),
    ];

    eprintln!(
        "memoryfs: mounting vault {} at {} (read-only) — Ctrl-C to unmount",
        root.display(),
        mountpoint.display()
    );

    let fs = MemoryFs::new(root);
    if let Err(e) = fuser::mount2(fs, &mountpoint, &config) {
        eprintln!("memoryfs: mount failed: {e}");
        eprintln!("  is a FUSE provider installed? (fuse-t recommended; see README)");
        exit(1);
    }
}
