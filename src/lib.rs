//! Shared core for the memoryd filesystem commands (`mls`, `mcat`, `mgrep`).
//!
//! These commands are deliberately *not* general-purpose `ls`/`cat`/`grep`.
//! They are jailed to a single memory-layer root so an agent can navigate and
//! read its memory with reflexes it already has (`ls`, `cat`, `grep`) while
//! being structurally unable to touch anything outside that root.
//!
//! The root is resolved from `$MEMORYD_ROOT`, falling back to
//! `~/.memoryd/vault`. Every user-supplied path is reinterpreted as
//! *root-relative* and normalized so that `..` can never climb above the root,
//! and symlinks that point outside the root are rejected.

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::path::{Component, Path, PathBuf};

pub mod recall;

/// Default location of the memory-layer vault when `$MEMORYD_ROOT` is unset.
pub const DEFAULT_ROOT: &str = "~/.memoryd/vault";

/// Environment variable that overrides the memory root.
pub const ROOT_ENV: &str = "MEMORYD_ROOT";

/// Errors that can occur while resolving or jailing a path.
#[derive(Debug)]
pub enum MemError {
    /// The path tried to escape the memory root (via `..` or a symlink).
    Escape(String),
    /// The memory root itself does not exist.
    MissingRoot(PathBuf),
    /// Could not determine the home directory while expanding `~`.
    NoHome,
    /// An underlying I/O error, paired with the path it concerns.
    Io(PathBuf, std::io::Error),
}

impl fmt::Display for MemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MemError::Escape(p) => {
                write!(f, "path '{p}' escapes the memory root (denied)")
            }
            MemError::MissingRoot(p) => write!(
                f,
                "memory root '{}' does not exist (set ${ROOT_ENV} or create it)",
                p.display()
            ),
            MemError::NoHome => write!(f, "cannot expand '~': $HOME is not set"),
            MemError::Io(p, e) => write!(f, "{}: {e}", p.display()),
        }
    }
}

impl std::error::Error for MemError {}

/// Expand a leading `~` to the user's home directory.
fn expand_tilde(raw: &str) -> Result<PathBuf, MemError> {
    if raw == "~" {
        return home_dir().ok_or(MemError::NoHome);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = home_dir().ok_or(MemError::NoHome)?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(raw))
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty())
}

/// Resolve the memory root from `$MEMORYD_ROOT` or the default.
///
/// The returned path is normalized but not required to exist; use
/// [`require_root`] when the command needs the root to be present.
pub fn resolve_root() -> Result<PathBuf, MemError> {
    let raw = env::var(ROOT_ENV).ok().filter(|s| !s.is_empty());
    match raw {
        Some(s) => expand_tilde(&s),
        None => expand_tilde(DEFAULT_ROOT),
    }
}

/// Resolve the memory root and verify it exists.
pub fn require_root() -> Result<PathBuf, MemError> {
    let root = resolve_root()?;
    if !root.exists() {
        return Err(MemError::MissingRoot(root));
    }
    // Canonicalize so symlink checks downstream compare like-for-like.
    root.canonicalize().map_err(|e| MemError::Io(root.clone(), e))
}

/// Lexically normalize `user_path` as a root-relative path, rejecting any
/// component sequence that would climb above `root`.
///
/// Absolute inputs (`/foo`) and Windows prefixes are reinterpreted as
/// root-relative rather than rejected, so an agent can paste a path like
/// `/personal/health` and still land inside the jail.
fn normalize_within(root: &Path, user_path: &str) -> Result<PathBuf, MemError> {
    let mut stack: Vec<OsString> = Vec::new();
    for comp in Path::new(user_path).components() {
        match comp {
            // Force everything to be root-relative.
            Component::Prefix(_) | Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(MemError::Escape(user_path.to_string()));
                }
            }
            Component::Normal(part) => stack.push(part.to_os_string()),
        }
    }
    let mut path = root.to_path_buf();
    for part in stack {
        path.push(part);
    }
    Ok(path)
}

/// Translate a user-supplied path into a concrete path guaranteed to live
/// inside `root`.
///
/// Two layers of protection:
/// 1. Lexical `..` normalization (above) blocks textual escapes even for paths
///    that don't exist yet.
/// 2. If the resolved path exists, it is canonicalized and re-checked against
///    the canonical root so a symlink can't tunnel out.
pub fn jail(root: &Path, user_path: &str) -> Result<PathBuf, MemError> {
    let candidate = normalize_within(root, user_path)?;

    match candidate.canonicalize() {
        Ok(canon) => {
            // `root` is expected to already be canonical (see `require_root`),
            // but canonicalize again defensively in case a raw root was passed.
            let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
            if canon.starts_with(&canon_root) {
                Ok(canon)
            } else {
                Err(MemError::Escape(user_path.to_string()))
            }
        }
        // Path doesn't exist yet — the lexical check already guarantees it is
        // within root, so hand back the normalized (non-canonical) path.
        Err(_) => Ok(candidate),
    }
}

/// Return true only if `path` resolves (following symlinks) to a location
/// inside `root`. Used during recursive traversal so a symlink planted inside
/// the vault that points outside it cannot leak external content. A path that
/// cannot be canonicalized (e.g. a broken symlink) is treated as *not* within.
///
/// `root` is assumed canonical (as returned by [`require_root`]).
pub fn within_root(root: &Path, path: &Path) -> bool {
    match path.canonicalize() {
        Ok(canon) => canon.starts_with(root),
        Err(_) => false,
    }
}

/// Render `path` for display as a clean root-relative string (e.g.
/// `personal/health/medications.md`), so command output never leaks the
/// absolute on-disk location of the vault.
pub fn display_rel(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> &'static Path {
        Path::new("/srv/brain")
    }

    #[test]
    fn plain_relative_paths_stay_inside() {
        let p = normalize_within(root(), "personal/health/medications.md").unwrap();
        assert_eq!(p, Path::new("/srv/brain/personal/health/medications.md"));
    }

    #[test]
    fn absolute_input_is_reinterpreted_as_root_relative() {
        let p = normalize_within(root(), "/personal/health").unwrap();
        assert_eq!(p, Path::new("/srv/brain/personal/health"));
    }

    #[test]
    fn interior_parent_dir_is_resolved_not_escaped() {
        let p = normalize_within(root(), "personal/../projects/auth").unwrap();
        assert_eq!(p, Path::new("/srv/brain/projects/auth"));
    }

    #[test]
    fn parent_dir_above_root_is_rejected() {
        assert!(matches!(
            normalize_within(root(), "../secret.txt"),
            Err(MemError::Escape(_))
        ));
        assert!(matches!(
            normalize_within(root(), "personal/../../etc/passwd"),
            Err(MemError::Escape(_))
        ));
    }

    #[test]
    fn current_dir_components_are_ignored() {
        let p = normalize_within(root(), "./personal/./health").unwrap();
        assert_eq!(p, Path::new("/srv/brain/personal/health"));
    }
}

/// Print an error in the conventional `prog: message` form and return the exit
/// code a command should use.
pub fn fail(prog: &str, err: &MemError) -> i32 {
    eprintln!("{prog}: {err}");
    match err {
        MemError::Escape(_) => 2,
        _ => 1,
    }
}
