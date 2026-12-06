use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::PoolSource;
use crate::library::MediaId;

/// Where a clip plays from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ClipSource {
    /// A local file, by its canonical path: absolute, with symlinks
    /// resolved.
    File(PathBuf),
    /// A Jellyfin item, by its id. The player streams the file as stored.
    Jellyfin(MediaId),
}

impl fmt::Display for ClipSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => write!(f, "{}", path.display()),
            Self::Jellyfin(id) => write!(f, "Jellyfin item {id}"),
        }
    }
}

impl From<PathBuf> for ClipSource {
    fn from(path: PathBuf) -> Self {
        Self::File(path)
    }
}

/// One playable clip in a pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    pub source: ClipSource,
    pub duration: Duration,
}

impl Clip {
    /// A local clip at the canonical `path`.
    pub fn file(path: impl Into<PathBuf>, duration: Duration) -> Self {
        Self {
            source: ClipSource::File(path.into()),
            duration,
        }
    }
}

/// Why a file or directory in a pool was left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueKind {
    /// The pool directory is missing or cannot be read. The pool is empty.
    Directory(String),
    /// An entry could not be resolved, for example a broken symlink.
    Unreadable(String),
    /// The entry resolves to a place outside the pool directory, for example
    /// through a symlink.
    OutsidePool,
    /// ffprobe could not read the file or found no positive duration, or
    /// Jellyfin has no length for the item yet.
    Probe(String),
    /// The pool's Jellyfin library or folder was not found, or the pool has
    /// not been synced from Jellyfin yet. The pool is empty.
    Jellyfin(String),
}

impl fmt::Display for IssueKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Directory(why) => write!(f, "cannot read the pool directory: {why}"),
            Self::Unreadable(why) => write!(f, "cannot resolve the path: {why}"),
            Self::OutsidePool => f.write_str("resolves outside the pool directory"),
            Self::Probe(why) | Self::Jellyfin(why) => f.write_str(why),
        }
    }
}

/// A file or directory that a scan skipped, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub pool: String,
    /// The file or directory; for a Jellyfin pool, the item's path in
    /// Jellyfin or the pool's folder.
    pub path: PathBuf,
    pub kind: IssueKind,
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}: {}", self.pool, self.path.display(), self.kind)
    }
}

/// A named directory or Jellyfin folder and the clips found in it by the
/// last scan or sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool {
    name: String,
    source: PoolSource,
    clips: Vec<Clip>,
    issues: Vec<Issue>,
}

impl Pool {
    /// A pool of the local directory `dir`.
    pub fn new(
        name: impl Into<String>,
        dir: impl Into<PathBuf>,
        clips: Vec<Clip>,
        issues: Vec<Issue>,
    ) -> Self {
        Self::with_source(name, PoolSource::Dir(dir.into()), clips, issues)
    }

    pub fn with_source(
        name: impl Into<String>,
        source: PoolSource,
        clips: Vec<Clip>,
        issues: Vec<Issue>,
    ) -> Self {
        Self {
            name: name.into(),
            source,
            clips,
            issues,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Where the clips come from, as configured.
    pub fn source(&self) -> &PoolSource {
        &self.source
    }

    /// The directory as configured; `None` for a Jellyfin pool.
    pub fn dir(&self) -> Option<&Path> {
        self.source.dir()
    }

    /// The clips, sorted by file name, or for a Jellyfin pool in Jellyfin's
    /// name order. The order is the same on every scan of the same files.
    pub fn clips(&self) -> &[Clip] {
        &self.clips
    }

    /// What the last scan skipped.
    pub fn issues(&self) -> &[Issue] {
        &self.issues
    }

    /// The length of all clips together.
    pub fn total_duration(&self) -> Duration {
        self.clips.iter().map(|c| c.duration).sum()
    }
}

/// Why a path was refused.
#[derive(Debug)]
pub enum PathRefused {
    /// The path or the directory does not exist or cannot be resolved.
    Unresolvable(std::io::Error),
    /// The path resolves to a place outside the directory.
    Outside,
}

impl fmt::Display for PathRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unresolvable(e) => write!(f, "cannot resolve the path: {e}"),
            Self::Outside => f.write_str("the path is outside the configured directory"),
        }
    }
}

impl std::error::Error for PathRefused {}

/// Returns the canonical form of `path` if it is inside `dir`, and refuses
/// everything else, including `dir` itself.
///
/// Both are resolved first, so `..` components and symlinks are followed
/// before the check: a link inside `dir` that points elsewhere is refused. A
/// path that does not exist is refused too, because it cannot be resolved.
pub(super) fn confine(dir: &Path, path: &Path) -> Result<PathBuf, PathRefused> {
    let dir = dir.canonicalize().map_err(PathRefused::Unresolvable)?;
    let path = path.canonicalize().map_err(PathRefused::Unresolvable)?;
    if path != dir && path.starts_with(&dir) {
        Ok(path)
    } else {
        Err(PathRefused::Outside)
    }
}
