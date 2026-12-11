//! Dependency lock file representation.
//!
//! A [`Lock`] captures the resolved dependency graph (digest + content map)
//! so that subsequent builds can skip resolution when the project
//! configuration has not changed. It is serialized as `edo.lock.json`.
//!
//! Persistence goes through a [`LockStore`] ([`FileLockStore`] by default),
//! and a [`LockMode`] decides whether a loaded lock is reused, re-resolved,
//! or rejected.

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use snafu::ResultExt;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::AsyncWriteExt;

use super::{Addr, ContextResult as Result, Requirement, error};
use crate::context::Element;

/// A serializable lock file that records the digest of the project
/// configuration and the resolved dependency nodes.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Lock {
    digest: String,
    #[serde(rename = "refs")]
    content: BTreeMap<Addr, Element>,
}

impl Lock {
    /// Creates a new `Lock` with the given digest and empty content.
    pub fn new(digest: String) -> Self {
        Self {
            digest,
            content: BTreeMap::new(),
        }
    }

    /// Returns the digest string.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Returns a reference to the content map.
    pub fn content(&self) -> &BTreeMap<Addr, Element> {
        &self.content
    }

    /// Returns a mutable reference to the content map.
    pub fn content_mut(&mut self) -> &mut BTreeMap<Addr, Element> {
        &mut self.content
    }
}

/// Persistence backend for a [`Lock`].
#[async_trait]
pub trait LockStore: Send + Sync {
    /// Load a previously stored lock. `Ok(None)` means none exists.
    async fn load(&self) -> Result<Option<Lock>>;
    /// Persist a freshly resolved lock.
    async fn store(&self, lock: &Lock) -> Result<()>;
    /// Human-readable location for messages, e.g. a path.
    fn describe(&self) -> String;
}

/// Stores the lock as pretty-printed JSON at a file path (`edo.lock.json` by default).
#[derive(Clone, Debug)]
pub struct FileLockStore {
    path: PathBuf,
}

impl FileLockStore {
    /// Creates a store backed by the file at `path`.
    pub fn new<P: AsRef<Path>>(path: P) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    /// Returns the backing file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn store_err(&self) -> error::LockStoreSnafu<String> {
        error::LockStoreSnafu {
            location: self.describe(),
        }
    }

    /// Writes `bytes` to a sibling temp file, syncs it, then renames it over
    /// the lock so readers never observe a truncated or partial lock.
    async fn write_atomic(&self, bytes: &[u8]) -> std::io::Result<()> {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        tokio::fs::create_dir_all(parent).await?;
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "edo.lock.json".into());
        let tmp = parent.join(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let result = async {
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .await?;
            file.write_all(bytes).await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&tmp, &self.path).await
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        result
    }
}

#[async_trait]
impl LockStore for FileLockStore {
    async fn load(&self) -> Result<Option<Lock>> {
        let bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).boxed().context(self.store_err()),
        };
        let lock = serde_json::from_slice(&bytes)
            .boxed()
            .context(self.store_err())?;
        Ok(Some(lock))
    }

    async fn store(&self, lock: &Lock) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(lock)
            .boxed()
            .context(self.store_err())?;
        self.write_atomic(&bytes)
            .await
            .boxed()
            .context(self.store_err())
    }

    fn describe(&self) -> String {
        self.path.display().to_string()
    }
}

/// Keeps the lock in memory; for tests and callers that translate formats themselves.
#[derive(Clone, Debug, Default)]
pub struct MemoryLockStore {
    inner: Arc<Mutex<Option<Lock>>>,
    stores: Arc<AtomicUsize>,
}

impl MemoryLockStore {
    /// Creates an empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a store pre-seeded with `lock`.
    pub fn with_lock(lock: Lock) -> Self {
        let store = Self::default();
        *store.inner.lock() = Some(lock);
        store
    }

    /// Returns a clone of the currently held lock.
    pub fn get(&self) -> Option<Lock> {
        self.inner.lock().clone()
    }

    /// Returns how many times [`LockStore::store`] has been called.
    pub fn stores(&self) -> usize {
        self.stores.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl LockStore for MemoryLockStore {
    async fn load(&self) -> Result<Option<Lock>> {
        Ok(self.get())
    }

    async fn store(&self, lock: &Lock) -> Result<()> {
        *self.inner.lock() = Some(lock.clone());
        self.stores.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn describe(&self) -> String {
        "memory".into()
    }
}

/// How a project build treats an existing lock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LockMode {
    /// Reuse if fresh, otherwise resolve and store.
    #[default]
    Auto,
    /// Reuse if fresh; error if stale; resolve and store if missing.
    Locked,
    /// Reuse if fresh; error if stale or missing. Never resolves.
    Frozen,
    /// Always resolve and store, ignoring any existing lock.
    Update,
    /// Reuse if fresh; otherwise resolve in memory and never store.
    ReadOnly,
}

impl LockMode {
    const ALL: [(LockMode, &'static str); 5] = [
        (LockMode::Auto, "auto"),
        (LockMode::Locked, "locked"),
        (LockMode::Frozen, "frozen"),
        (LockMode::Update, "update"),
        (LockMode::ReadOnly, "read-only"),
    ];
}

impl fmt::Display for LockMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = Self::ALL
            .iter()
            .find(|(mode, _)| mode == self)
            .map(|(_, name)| *name)
            .unwrap_or("unknown");
        f.write_str(name)
    }
}

impl FromStr for LockMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .find(|(_, name)| *name == s)
            .map(|(mode, _)| *mode)
            .ok_or_else(|| {
                format!("invalid lock mode '{s}', expected one of: auto, locked, frozen, update, read-only")
            })
    }
}

impl From<bool> for LockMode {
    /// Maps the legacy `error_on_lock` flag: `true` is `Locked`, `false` is `Auto`.
    fn from(error_on_lock: bool) -> Self {
        if error_on_lock {
            Self::Locked
        } else {
            Self::Auto
        }
    }
}

/// Options controlling how a project's lock is loaded, checked, and stored.
#[derive(Clone, Default)]
pub struct ProjectOptions {
    /// Lock behavior.
    pub mode: LockMode,
    /// Lock persistence; `None` uses `FileLockStore(<project>/edo.lock.json)`.
    pub store: Option<Arc<dyn LockStore>>,
}

/// Freshness of a loaded lock relative to the current requirements.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LockState {
    Missing,
    Fresh,
    /// Stale; carries the required addresses absent from the lock.
    Stale(Vec<Addr>),
}

/// What the builder does for a given mode and lock state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Reuse,
    Resolve { store: bool },
    Error,
}

/// Encodes the (mode, lock state) decision table.
pub(crate) fn decide(mode: LockMode, state: &LockState) -> Action {
    use Action::*;
    use LockMode::*;
    match (mode, state) {
        (Update, _) => Resolve { store: true },
        (_, LockState::Fresh) => Reuse,
        (Auto, _) | (Locked, LockState::Missing) => Resolve { store: true },
        (Locked, LockState::Stale(_)) | (Frozen, _) => Error,
        (ReadOnly, _) => Resolve { store: false },
    }
}

/// A lock is fresh iff its digest matches and it covers every requirement.
pub(crate) fn classify(
    lock: Option<&Lock>,
    digest: &str,
    requires: &BTreeMap<Addr, Requirement>,
) -> LockState {
    let Some(lock) = lock else {
        return LockState::Missing;
    };
    let missing: Vec<Addr> = requires
        .keys()
        .filter(|addr| !lock.content().contains_key(*addr))
        .cloned()
        .collect();
    if lock.digest() == digest && missing.is_empty() {
        LockState::Fresh
    } else {
        LockState::Stale(missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn addr(s: &str) -> Addr {
        Addr::parse(s).unwrap()
    }

    fn dummy_element(kind: &str) -> Element {
        Element::builder()
            .addr(Addr::parse("//dummy").unwrap())
            .kind(kind)
            .config(BTreeMap::default())
            .build()
    }

    #[test]
    fn new_has_correct_digest_and_empty_content() {
        let lock = Lock::new("digest".to_string());
        assert_eq!(lock.digest(), "digest");
        assert!(lock.content().is_empty());
    }

    #[test]
    fn content_mut_insert_is_reflected_in_content() {
        let mut lock = Lock::new("abc".to_string());
        let a = addr("//proj/node");
        lock.content_mut().insert(a.clone(), dummy_element("local"));
        assert_eq!(lock.content().len(), 1);
        assert!(lock.content().contains_key(&a));
    }

    #[test]
    fn serde_json_round_trip() {
        let mut lock = Lock::new("round-trip".to_string());
        let a = addr("//proj/item");
        lock.content_mut().insert(a.clone(), dummy_element("local"));

        let json = serde_json::to_string(&lock).unwrap();
        let restored: Lock = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.digest(), "round-trip");
        assert!(restored.content().contains_key(&a));
        assert_eq!(restored.content()[&a].kind, "local");
    }

    #[test]
    fn serde_rename_refs_not_content() {
        let mut lock = Lock::new("x".to_string());
        lock.content_mut()
            .insert(addr("//p/q"), dummy_element("local"));

        let json = serde_json::to_string(&lock).unwrap();
        assert!(json.contains("\"refs\":"), "expected \"refs:\" in {json}");
        assert!(
            !json.contains("\"content\":"),
            "unexpected \"content:\" in {json}"
        );
    }

    #[test]
    fn source_maps_round_trip_through_lock() {
        use crate::context::SourceMap;
        for source in [
            serde_json::json!("//code"),
            serde_json::json!(["//code", "//other"]),
            serde_json::json!({"build": ["//code"], "runtime": ["//other", "//code"]}),
        ] {
            let map: SourceMap = serde_json::from_value(source).unwrap();
            let mut elements = BTreeMap::new();
            for name in ["//code", "//other"] {
                let mut element = dummy_element("local");
                element.addr = addr(name);
                elements.insert(addr(name), element);
            }
            let expected = serde_json::to_value(&map).unwrap();
            let mut resolved = map.clone();
            resolved.resolve(&elements).unwrap();
            for map in [map, resolved] {
                let mut lock = Lock::new("sources".into());
                let mut element = dummy_element("local");
                element.source = Some(map);
                lock.content_mut().insert(addr("//package"), element);
                let json = serde_json::to_string(&lock).unwrap();
                let mut restored: Lock = serde_json::from_str(&json).unwrap();
                let map = restored
                    .content_mut()
                    .get_mut(&addr("//package"))
                    .unwrap()
                    .source
                    .as_mut()
                    .unwrap();
                assert_eq!(serde_json::to_value(&*map).unwrap(), expected);
                assert!(matches!(map, SourceMap::Unresolved(_)));
                map.resolve(&elements).unwrap();
                assert!(map.get_resolved().is_some());
            }
        }
    }

    #[test]
    fn decide_table() {
        use Action::*;
        use LockMode::*;
        let stale = LockState::Stale(vec![]);
        let store = Resolve { store: true };
        let memory = Resolve { store: false };
        let table = [
            (Auto, [store, Reuse, store]),
            (Locked, [store, Reuse, Error]),
            (Frozen, [Error, Reuse, Error]),
            (Update, [store, store, store]),
            (ReadOnly, [memory, Reuse, memory]),
        ];
        for (mode, expected) in table {
            let states = [LockState::Missing, LockState::Fresh, stale.clone()];
            for (state, action) in states.iter().zip(expected) {
                assert_eq!(decide(mode, state), action, "{mode} / {state:?}");
            }
        }
    }

    fn requires(names: &[&str]) -> BTreeMap<Addr, Requirement> {
        let mut toml = String::from("schema-version = \"1\"\n");
        for name in names {
            toml.push_str(&format!(
                "[requires.\"{name}\"]\nkind = \"local\"\nat = \"*\"\n"
            ));
        }
        let schema: crate::context::Schema = toml::from_str(&toml).unwrap();
        schema.requires().clone()
    }

    #[test]
    fn classify_states() {
        let requires = requires(&["//a", "//b"]);
        assert_eq!(classify(None, "d", &requires), LockState::Missing);

        let mut lock = Lock::new("d".into());
        lock.content_mut()
            .insert(addr("//a"), dummy_element("local"));
        assert_eq!(
            classify(Some(&lock), "d", &requires),
            LockState::Stale(vec![addr("//b")])
        );

        lock.content_mut()
            .insert(addr("//b"), dummy_element("local"));
        assert_eq!(classify(Some(&lock), "d", &requires), LockState::Fresh);
        assert_eq!(
            classify(Some(&lock), "other", &requires),
            LockState::Stale(vec![])
        );
    }

    #[tokio::test]
    async fn file_lock_store_round_trip() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = FileLockStore::new(dir.path().join("nested/dir/edo.lock.json"));
        assert!(store.load().await.unwrap().is_none());

        let mut lock = Lock::new("digest".into());
        lock.content_mut()
            .insert(addr("//p/q"), dummy_element("local"));
        store.store(&lock).await.unwrap();

        let bytes = std::fs::read(store.path()).unwrap();
        assert_eq!(bytes, serde_json::to_vec_pretty(&lock).unwrap());
        let restored = store.load().await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(&lock).unwrap()
        );
        assert_eq!(store.describe(), store.path().display().to_string());
    }

    #[tokio::test]
    async fn file_lock_store_replaces_atomically() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = FileLockStore::new(dir.path().join("edo.lock.json"));
        store.store(&Lock::new("one".into())).await.unwrap();
        store.store(&Lock::new("two".into())).await.unwrap();
        assert_eq!(store.load().await.unwrap().unwrap().digest(), "two");
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("edo.lock.json")]);
    }

    #[tokio::test]
    async fn file_lock_store_errors_name_the_lock() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("custom.json");
        std::fs::write(&path, b"{").unwrap();
        let store = FileLockStore::new(&path);
        let err = store.load().await.unwrap_err();
        assert!(matches!(err, error::ContextError::LockStore { .. }));
        assert!(
            err.to_string().contains(&path.display().to_string()),
            "{err}"
        );

        // A directory in place of the lock makes the final rename fail.
        let blocked = FileLockStore::new(dir.path());
        let err = blocked.store(&Lock::new("x".into())).await.unwrap_err();
        assert!(matches!(err, error::ContextError::LockStore { .. }));
    }

    #[tokio::test]
    async fn memory_lock_store_counts_stores() {
        let store = MemoryLockStore::new();
        assert!(store.load().await.unwrap().is_none());
        store.store(&Lock::new("x".into())).await.unwrap();
        assert_eq!(store.stores(), 1);
        assert_eq!(store.get().unwrap().digest(), "x");
        assert_eq!(store.describe(), "memory");
    }

    #[test]
    fn lock_mode_conversions() {
        assert_eq!(LockMode::from(true), LockMode::Locked);
        assert_eq!(LockMode::from(false), LockMode::Auto);
        assert_eq!(LockMode::default(), LockMode::Auto);
        for (mode, name) in LockMode::ALL {
            assert_eq!(mode.to_string(), name);
            assert_eq!(name.parse::<LockMode>().unwrap(), mode);
        }
        assert!("bogus".parse::<LockMode>().is_err());
    }
}
