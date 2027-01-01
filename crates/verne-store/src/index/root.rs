//! The folder that holds every index, and housekeeping over it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::meta::{IndexMeta, Stage};
use super::{IndexError, META_FILE, TryLock, USED_FILE, io_err, try_lock};
use crate::Fingerprint;
use crate::config::Config;

/// Environment variable that sets the index root.
pub const INDEX_DIR_ENV: &str = "VERNE_INDEX_DIR";

/// Prefix of folders being deleted (renamed first, so a half-deleted index is never listed).
const TRASH_PREFIX: &str = ".trash-";

/// Where the index root came from, in order of precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootSource {
    /// Given by the caller (a command-line flag).
    Explicit,
    /// The `VERNE_INDEX_DIR` environment variable.
    Env,
    /// `index_dir` in `config.toml`.
    Config,
    /// `indexes` in the OS cache directory.
    Default,
}

/// The root folder of all indexes: one subfolder per dump, named by its [`Fingerprint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexRoot {
    dir: PathBuf,
    source: RootSource,
}

/// One index folder, as listed by [`IndexRoot::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexInfo {
    /// Folder name (the fingerprint).
    pub name: String,
    pub dir: PathBuf,
    /// Sum of the file lengths in the folder (apparent size; sparse files may use less).
    pub bytes: u64,
    /// Last time the index was opened or written.
    pub last_used: SystemTime,
    pub state: IndexState,
}

/// Whether a listed index can be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexState {
    Complete {
        dump_path: String,
        stage: Stage,
        created_unix_ms: u64,
    },
    /// Complete but unusable by this build (another format version, damaged metadata).
    /// Evicted before any usable index.
    Unreadable { reason: String },
}

/// What [`IndexRoot::evict_to`] did.
#[derive(Debug, Default)]
pub struct Eviction {
    pub removed: Vec<IndexInfo>,
    /// Indexes that should have gone but could not (in use by a writer, or an I/O error).
    pub skipped: Vec<(IndexInfo, IndexError)>,
    /// Bytes left in the root afterwards.
    pub bytes_left: u64,
}

impl IndexRoot {
    /// A root at `dir`, as if given explicitly.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            source: RootSource::Explicit,
        }
    }

    /// Resolves the root: `explicit` if given, else `VERNE_INDEX_DIR`, else `index_dir` from
    /// `config`, else `indexes` in the OS cache directory.
    pub fn resolve(explicit: Option<&Path>, config: &Config) -> Result<Self, IndexError> {
        Self::resolve_with(explicit, |k| std::env::var_os(k), config)
    }

    /// [`resolve`](Self::resolve) reading the environment through `env` (for tests). An empty
    /// variable counts as unset.
    pub fn resolve_with(
        explicit: Option<&Path>,
        env: impl Fn(&str) -> Option<OsString>,
        config: &Config,
    ) -> Result<Self, IndexError> {
        let (dir, source) = if let Some(p) = explicit {
            (p.to_path_buf(), RootSource::Explicit)
        } else if let Some(v) = env(INDEX_DIR_ENV).filter(|v| !v.is_empty()) {
            (PathBuf::from(v), RootSource::Env)
        } else if let Some(p) = &config.index_dir {
            (p.clone(), RootSource::Config)
        } else {
            let cache = crate::config::dirs::cache_dir().ok_or(IndexError::NoDefaultRoot)?;
            (cache.join("indexes"), RootSource::Default)
        };
        Ok(Self { dir, source })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn source(&self) -> RootSource {
        self.source
    }

    /// The folder for a dump (it may not exist).
    pub fn folder(&self, fingerprint: &Fingerprint) -> PathBuf {
        self.dir.join(fingerprint.folder_name())
    }

    /// Lists the indexes, oldest use first. Folders without metadata that no writer holds are
    /// leftovers of an interrupted build: they are removed, not listed. Folders being written
    /// are skipped. A missing root is an empty list.
    pub fn list(&self) -> Result<Vec<IndexInfo>, IndexError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_err(&self.dir)(e)),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(io_err(&self.dir))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let dir = entry.path();
            if !entry.file_type().map_err(io_err(&dir))?.is_dir() {
                continue;
            }
            if name.starts_with(TRASH_PREFIX) {
                // Left by a removal that was interrupted.
                let _ = std::fs::remove_dir_all(&dir);
                continue;
            }
            if !is_folder_name(&name) {
                continue;
            }
            let state = match IndexMeta::read(&dir) {
                Ok(meta) => IndexState::Complete {
                    dump_path: meta.dump.path,
                    stage: meta.stage,
                    created_unix_ms: meta.created_unix_ms,
                },
                Err(IndexError::Missing { .. }) => {
                    if let TryLock::Acquired(lock) = try_lock(&dir)? {
                        // Still no metadata under the lock: nobody will finish this one.
                        if !dir.join(META_FILE).exists() {
                            delete(&self.dir, &name, lock)?;
                        }
                    }
                    continue;
                }
                Err(e) => IndexState::Unreadable {
                    reason: error_chain(&e),
                },
            };
            let (bytes, last_used) = usage(&dir)?;
            out.push(IndexInfo {
                name,
                dir,
                bytes,
                last_used,
                state,
            });
        }
        out.sort_by(|a, b| a.last_used.cmp(&b.last_used).then(a.name.cmp(&b.name)));
        Ok(out)
    }

    /// Removes the index folder `name`. `Ok(false)` if there is none; [`IndexError::Locked`]
    /// if a writer holds it. Readers that have it mapped keep working on Unix; on Windows the
    /// removal fails while it is mapped.
    pub fn remove(&self, name: &str) -> Result<bool, IndexError> {
        if !is_folder_name(name) {
            return Err(IndexError::InvalidName {
                name: name.to_owned(),
            });
        }
        let dir = self.dir.join(name);
        if !dir.is_dir() {
            return Ok(false);
        }
        match try_lock(&dir)? {
            TryLock::Acquired(lock) => delete(&self.dir, name, lock).map(|()| true),
            TryLock::Held(holder) => Err(IndexError::Locked { dir, holder }),
        }
    }

    /// Removes least-recently-used indexes until the root holds at most `limit` bytes.
    /// Unreadable indexes go first. Indexes held by a writer are skipped.
    pub fn evict_to(&self, limit: u64) -> Result<Eviction, IndexError> {
        let mut list = self.list()?;
        // Stable sort: unreadable first, each group still oldest first.
        list.sort_by_key(|i| matches!(i.state, IndexState::Complete { .. }));
        let mut total = list.iter().fold(0u64, |t, i| t.saturating_add(i.bytes));
        let mut out = Eviction::default();
        for info in list {
            if total <= limit {
                break;
            }
            match self.remove(&info.name) {
                Ok(_) => {
                    total = total.saturating_sub(info.bytes);
                    out.removed.push(info);
                }
                Err(e) => out.skipped.push((info, e)),
            }
        }
        out.bytes_left = total;
        Ok(out)
    }
}

/// Whether `name` is a fingerprint folder name (32 lowercase hex digits).
fn is_folder_name(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Deletes `root/name` whose lock is `lock`: renames it aside first so it is never seen half
/// deleted, then deletes it. Unix renames while still holding the lock and releases it after.
/// Windows cannot rename a folder with an open file in it, so it releases the lock first;
/// a writer that takes the folder in that instant has its folder moved away and fails.
pub(super) fn delete(root: &Path, name: &str, lock: std::fs::File) -> Result<(), IndexError> {
    let dir = root.join(name);
    let trash = root.join(format!("{TRASH_PREFIX}{name}-{}", std::process::id()));
    #[cfg(windows)]
    drop(lock);
    std::fs::rename(&dir, &trash).map_err(io_err(&dir))?;
    #[cfg(not(windows))]
    drop(lock);
    std::fs::remove_dir_all(&trash).map_err(io_err(&trash))
}

/// Total file size in `dir` and its last use: the time of `last-used`, else of `meta.json`,
/// else of the folder.
fn usage(dir: &Path) -> Result<(u64, SystemTime), IndexError> {
    let mut bytes = 0u64;
    for entry in std::fs::read_dir(dir).map_err(io_err(dir))? {
        let entry = entry.map_err(io_err(dir))?;
        if let Ok(m) = entry.metadata() {
            bytes = bytes.saturating_add(m.len());
        }
    }
    let modified = |p: PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let last_used = modified(dir.join(USED_FILE))
        .or_else(|| modified(dir.join(META_FILE)))
        .or_else(|| modified(dir.to_path_buf()))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    Ok((bytes, last_used))
}

/// An error and its sources, `: `-separated.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s.push_str(": ");
        s.push_str(&c.to_string());
        src = c.source();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemorySource;
    use crate::index::{DumpInfo, Index, IndexWriter, WriterOptions};
    use std::time::{Duration, UNIX_EPOCH};

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let pairs: Vec<(String, OsString)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        move |k| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    }

    #[test]
    fn root_resolution_order() {
        let config = Config {
            index_dir: Some("/from/config".into()),
            ..Config::default()
        };
        let env = env_of(&[(INDEX_DIR_ENV, "/from/env")]);
        let explicit = Path::new("/from/flag");

        let r = IndexRoot::resolve_with(Some(explicit), &env, &config).unwrap();
        assert_eq!((r.dir(), r.source()), (explicit, RootSource::Explicit));
        let r = IndexRoot::resolve_with(None, &env, &config).unwrap();
        assert_eq!(
            (r.dir(), r.source()),
            (Path::new("/from/env"), RootSource::Env)
        );
        let r = IndexRoot::resolve_with(None, env_of(&[(INDEX_DIR_ENV, "")]), &config).unwrap();
        assert_eq!(
            (r.dir(), r.source()),
            (Path::new("/from/config"), RootSource::Config)
        );
        let r = IndexRoot::resolve_with(None, env_of(&[]), &config).unwrap();
        assert_eq!(r.source(), RootSource::Config);
        // The default needs a home directory; every machine running the tests has one.
        let r = IndexRoot::resolve_with(None, env_of(&[]), &Config::default()).unwrap();
        assert_eq!(r.source(), RootSource::Default);
        assert!(r.dir().ends_with("indexes"), "{}", r.dir().display());
        assert!(r.dir().to_string_lossy().contains("verne"));
    }

    /// Builds an index for a dump made of `seed`, with one array of `bytes` bytes, and sets
    /// its last use to `used_secs` after the epoch.
    fn build(root: &IndexRoot, seed: u8, bytes: u64, used_secs: u64) -> String {
        let fp = Fingerprint::compute(&MemorySource::new(vec![seed; 10]), UNIX_EPOCH).unwrap();
        let dir = root.folder(&fp);
        let w = IndexWriter::create(
            &dir,
            DumpInfo::new(Path::new(&format!("/d/{seed}.hprof")), &fp),
            WriterOptions::default(),
        )
        .unwrap();
        drop(w.array::<u8>("data", bytes).unwrap());
        w.finish(Stage::Graph, &()).unwrap();
        set_used(&dir, used_secs);
        fp.folder_name()
    }

    fn set_used(dir: &Path, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(dir.join(USED_FILE))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    fn names(infos: &[IndexInfo]) -> Vec<&str> {
        infos.iter().map(|i| i.name.as_str()).collect()
    }

    #[test]
    fn listing_reports_indexes_and_cleans_up_leftovers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = IndexRoot::new(tmp.path().join("idx"));
        assert_eq!(root.list().unwrap(), []);
        let a = build(&root, 1, 1000, 200);
        let b = build(&root, 2, 3000, 100);

        // An interrupted build: no metadata, nobody holding it.
        let dead = root.dir().join("00000000000000000000000000000000");
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(dead.join("x.bin"), b"123").unwrap();
        // A build in progress: held by a writer.
        let fp = Fingerprint::compute(&MemorySource::new(vec![9u8; 3]), UNIX_EPOCH).unwrap();
        let busy = IndexWriter::create(
            &root.folder(&fp),
            DumpInfo::new(Path::new("/d/busy"), &fp),
            WriterOptions::default(),
        )
        .unwrap();
        // Unrelated entries are ignored.
        std::fs::write(root.dir().join("README"), b"hi").unwrap();
        std::fs::create_dir(root.dir().join("other")).unwrap();

        let list = root.list().unwrap();
        assert_eq!(names(&list), [b.as_str(), a.as_str()]);
        assert!(!dead.exists());
        assert!(busy.dir().exists());
        let IndexState::Complete {
            dump_path, stage, ..
        } = &list[1].state
        else {
            panic!("{:?}", list[1].state)
        };
        assert_eq!((dump_path.as_str(), *stage), ("/d/1.hprof", Stage::Graph));
        assert!(list[1].bytes >= 1000 && list[1].bytes < 1000 + 4096);
        assert_eq!(list[1].last_used, UNIX_EPOCH + Duration::from_secs(200));

        // Opening counts as a use and moves it to the end.
        Index::open(&list[0].dir).unwrap();
        assert_eq!(names(&root.list().unwrap()), [a.as_str(), b.as_str()]);
        drop(busy);
    }

    #[test]
    fn removal_respects_writers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = IndexRoot::new(tmp.path());
        let a = build(&root, 1, 10, 1);
        assert!(matches!(
            root.remove("../etc"),
            Err(IndexError::InvalidName { .. })
        ));
        assert!(!root.remove("ffffffffffffffffffffffffffffffff").unwrap());

        let w = IndexWriter::extend(&tmp.path().join(&a), WriterOptions::default()).unwrap();
        assert!(matches!(root.remove(&a), Err(IndexError::Locked { .. })));
        drop(w);
        assert!(root.remove(&a).unwrap());
        assert!(!tmp.path().join(&a).exists());
        assert_eq!(root.list().unwrap(), []);
        // Nothing left behind, not even the renamed folder.
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn eviction_removes_least_recently_used_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = IndexRoot::new(tmp.path());
        let old = build(&root, 1, 100_000, 100);
        let mid = build(&root, 2, 100_000, 200);
        let new = build(&root, 3, 100_000, 300);
        let unreadable = build(&root, 4, 10, 400);
        std::fs::write(tmp.path().join(&unreadable).join(META_FILE), "{}").unwrap();

        let total: u64 = root.list().unwrap().iter().map(|i| i.bytes).sum();
        assert!(matches!(
            root.list().unwrap()[3].state,
            IndexState::Unreadable { .. }
        ));
        let e = root.evict_to(total).unwrap();
        assert_eq!(e.removed, []);

        // Hold the oldest with a writer: it is skipped, the next one goes instead.
        let w = IndexWriter::extend(&tmp.path().join(&old), WriterOptions::default()).unwrap();
        let e = root.evict_to(250_000).unwrap();
        assert_eq!(names(&e.removed), [unreadable.as_str(), mid.as_str()]);
        assert_eq!(e.skipped.len(), 1);
        assert!(matches!(e.skipped[0].1, IndexError::Locked { .. }));
        assert!(e.bytes_left <= 250_000);
        drop(w);

        let e = root.evict_to(150_000).unwrap();
        assert_eq!(names(&e.removed), [old.as_str()]);
        assert_eq!(names(&root.list().unwrap()), [new.as_str()]);
        let e = root.evict_to(0).unwrap();
        assert_eq!(names(&e.removed), [new.as_str()]);
        assert_eq!(e.bytes_left, 0);
    }
}
