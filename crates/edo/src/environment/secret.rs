//! Secrets attached to an environment and the private store that holds
//! in-memory secret values while an environment uses them.

use super::EnvResult;
use super::error;
use crate::context::Config;
use snafu::ensure;
use std::fmt;
use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// Default file mode of a materialized secret.
pub const DEFAULT_SECRET_MODE: u32 = 0o400;
/// Directory secrets are mounted under when no target is given.
pub const DEFAULT_SECRET_DIR: &str = "/run/secrets";

const TMPFS_MAGIC: u32 = 0x0102_1994;
const RAMFS_MAGIC: u32 = 0x8584_58f6;

/// Where the value of a [`Secret`] comes from.
#[derive(Clone)]
pub enum SecretSource {
    /// An existing host file. It is mounted directly and never copied, so it
    /// keeps its host mode.
    File(PathBuf),
    /// An in-memory value, written to the private [`SecretStore`] while an
    /// environment uses it.
    Bytes(Zeroizing<Vec<u8>>),
}

impl fmt::Debug for SecretSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => f.debug_tuple("File").field(path).finish(),
            Self::Bytes(bytes) => write!(f, "Bytes(<redacted {} bytes>)", bytes.len()),
        }
    }
}

/// A named secret made available read-only at [`Secret::target`] for the
/// lifetime of one environment.
#[derive(Clone)]
pub struct Secret {
    /// Stable logical name, e.g. `module-signing-key.pem`. `[A-Za-z0-9._-]+`.
    pub id: String,
    pub source: SecretSource,
    /// Absolute target path in the environment. Default: `/run/secrets/<id>`.
    pub target: Option<PathBuf>,
    /// File mode inside the environment. Only applied to
    /// [`SecretSource::Bytes`]; a [`SecretSource::File`] keeps its host mode.
    pub mode: u32,
    /// Caller-supplied, non-secret identity (e.g. key ARN, cert SHA-256).
    pub fingerprint: String,
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Secret")
            .field("id", &self.id)
            .field("source", &self.source)
            .field("target", &self.target)
            .field("mode", &format_args!("{:#o}", self.mode))
            .field("fingerprint", &self.fingerprint)
            .finish()
    }
}

impl Secret {
    /// A secret with the default target and mode.
    pub fn new(
        id: impl Into<String>,
        source: SecretSource,
        fingerprint: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            source,
            target: None,
            mode: DEFAULT_SECRET_MODE,
            fingerprint: fingerprint.into(),
        }
    }

    /// The path the secret appears at inside the environment.
    pub fn target(&self) -> PathBuf {
        self.target
            .clone()
            .unwrap_or_else(|| Path::new(DEFAULT_SECRET_DIR).join(&self.id))
    }

    /// The non-secret identity `"{id}:{fingerprint}"`.
    ///
    /// A transform that declares secrets **must** feed this into
    /// `get_unique_id`, so rotating to a different key changes the artifact
    /// id while the secret bytes are never hashed.
    pub fn identity(&self) -> String {
        let identity = format!("{}:{}", self.id, self.fingerprint);
        if let SecretSource::Bytes(bytes) = &self.source {
            debug_assert!(
                identity.as_bytes() != bytes.as_slice(),
                "secret identity must not equal the secret value"
            );
        }
        identity
    }

    /// Checks that the id is safe to use as a file name.
    pub fn validate(&self) -> EnvResult<()> {
        let id = self.id.as_str();
        ensure!(
            !id.is_empty()
                && id != "."
                && id != ".."
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
            error::SecretInvalidIdSnafu { id }
        );
        Ok(())
    }
}

/// User/project policy for secrets, read from `environment.secrets`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SecretPolicy {
    /// Allow the secret store on a filesystem that is not tmpfs or ramfs.
    pub allow_disk_backed: bool,
}

impl SecretPolicy {
    /// Reads `environment.secrets.allow-disk-backed` (default `false`).
    pub fn from_config(config: &Config) -> Self {
        let allow_disk_backed = config
            .get("environment")
            .and_then(|env| {
                env.get("secrets")
                    .and_then(|secrets| secrets.get("allow-disk-backed"))
                    .and_then(serde_json::Value::as_bool)
            })
            .unwrap_or(false);
        Self { allow_disk_backed }
    }
}

/// A private, preferably memory-backed directory holding secret values for
/// the environments of this process.
///
/// Each materialized secret lives in its own `<root>/<pid>.<random>/`
/// directory so a later process can sweep the leftovers of one that died.
#[derive(Debug, Clone)]
pub struct SecretStore {
    root: PathBuf,
}

impl Default for SecretStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretStore {
    /// A store at [`SecretStore::default_root`].
    pub fn new() -> Self {
        Self::with_root(Self::default_root())
    }

    /// A store at an explicit root directory.
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `$XDG_RUNTIME_DIR/edo/secrets` when set, else `/dev/shm/edo-<uid>/secrets`.
    pub fn default_root() -> PathBuf {
        match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("edo").join("secrets"),
            _ => PathBuf::from(format!(
                "/dev/shm/edo-{}",
                rustix::process::getuid().as_raw()
            ))
            .join("secrets"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Writes a [`SecretSource::Bytes`] secret to a fresh private directory.
    /// A [`SecretSource::File`] secret needs no materialization; passing one
    /// is an error.
    pub fn materialize(
        &self,
        secret: &Secret,
        policy: &SecretPolicy,
    ) -> EnvResult<MaterializedSecret> {
        secret.validate()?;
        let target = secret.target();
        let fail = |source: std::io::Error| error::EnvironmentError::SecretMaterialize {
            id: secret.id.clone(),
            target: target.clone(),
            source,
        };
        let SecretSource::Bytes(bytes) = &secret.source else {
            return Err(fail(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "only in-memory secrets are materialized",
            )));
        };

        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.root)
            .map_err(fail)?;
        self.check_private().map_err(fail)?;
        if !policy.allow_disk_backed && !is_memory_backed(&self.root).map_err(fail)? {
            return error::SecretStoreDiskBackedSnafu {
                path: self.root.clone(),
            }
            .fail();
        }

        let dir = self.root.join(format!(
            "{}.{}",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        DirBuilder::new().mode(0o700).create(&dir).map_err(fail)?;
        // Dropping `materialized` on an error below removes the directory.
        let materialized = MaterializedSecret {
            path: dir.join(&secret.id),
            dir,
            removed: false,
        };
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(secret.mode)
            .open(&materialized.path)
            .map_err(fail)?;
        // `mode` is reduced by the umask on creation; apply it exactly.
        file.set_permissions(std::fs::Permissions::from_mode(secret.mode))
            .map_err(fail)?;
        file.write_all(bytes).map_err(fail)?;
        file.sync_all().map_err(fail)?;
        Ok(materialized)
    }

    /// The directories edo owns: the root and its parent (`edo` or
    /// `edo-<uid>`). Other users may be able to plant either one, so both
    /// must be real directories owned by the current user that only it can
    /// write; then nobody else can swap anything below them.
    fn check_private(&self) -> std::io::Result<()> {
        let uid = rustix::process::getuid().as_raw();
        for dir in self.root.parent().into_iter().chain([self.root.as_path()]) {
            let meta = std::fs::symlink_metadata(dir)?;
            if !meta.file_type().is_dir() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "secret store directory {} must be a directory (not a symlink) \
                         owned by the current user and not writable by group or others",
                        dir.display()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Removes `<root>/<pid>.*` directories whose owning process is gone.
    /// Best-effort: failures are logged at debug level.
    pub fn sweep(&self) {
        if !Path::new("/proc/self").exists() {
            return;
        }
        let own = std::process::id();
        self.remove_where("sweep", |pid| {
            pid != own && !Path::new(&format!("/proc/{pid}")).exists()
        });
    }

    /// Removes this process's `<root>/<pid>.*` directories, for exits that
    /// skip destructors. Best-effort, like [`SecretStore::sweep`].
    pub fn remove_own(&self) {
        let own = std::process::id();
        self.remove_where("remove-own", |pid| pid == own);
    }

    /// Removes the `<pid>.*` directories for which `remove(pid)` holds, but
    /// only below a root that passes [`SecretStore::check_private`].
    fn remove_where(&self, op: &str, remove: impl Fn(u32) -> bool) {
        let skip = |e: std::io::Error| {
            if e.kind() != std::io::ErrorKind::NotFound {
                debug!(
                    subsystem = "environment",
                    component = "secrets",
                    op = op,
                    "not cleaning secret store {:?}: {e}",
                    self.root
                );
            }
        };
        if let Err(e) = self.check_private() {
            return skip(e);
        }
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) => return skip(e),
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            let Some(pid) = name
                .to_str()
                .and_then(|name| name.split_once('.'))
                .and_then(|(pid, _)| pid.parse::<u32>().ok())
            else {
                continue;
            };
            if !remove(pid) {
                continue;
            }
            let path = entry.path();
            match std::fs::remove_dir_all(&path) {
                Ok(()) => debug!(
                    subsystem = "environment",
                    component = "secrets",
                    op = op,
                    "removed secret directory {path:?}"
                ),
                Err(e) => debug!(
                    subsystem = "environment",
                    component = "secrets",
                    op = op,
                    "failed to remove secret directory {path:?}: {e}"
                ),
            }
        }
    }
}

fn is_memory_backed(path: &Path) -> std::io::Result<bool> {
    let stat = rustix::fs::statfs(path)?;
    #[allow(clippy::unnecessary_cast)]
    let magic = stat.f_type as u32;
    Ok(magic == TMPFS_MAGIC || magic == RAMFS_MAGIC)
}

/// A secret value written to the [`SecretStore`]. Its directory is removed
/// by [`MaterializedSecret::remove`] or on drop.
#[derive(Debug)]
pub struct MaterializedSecret {
    dir: PathBuf,
    path: PathBuf,
    removed: bool,
}

impl MaterializedSecret {
    /// The host path of the materialized file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes the materialized file and its directory.
    pub fn remove(&mut self) -> std::io::Result<()> {
        if self.removed {
            return Ok(());
        }
        match std::fs::remove_dir_all(&self.dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.removed = true;
        Ok(())
    }
}

impl Drop for MaterializedSecret {
    fn drop(&mut self) {
        if let Err(e) = self.remove() {
            warn!(
                subsystem = "environment",
                component = "secrets",
                "failed to remove secret directory {:?}: {e}",
                self.dir
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::EnvironmentError;

    const VALUE: &[u8] = b"super-secret-value-0123456789";

    fn bytes_secret(id: &str) -> Secret {
        Secret::new(
            id,
            SecretSource::Bytes(Zeroizing::new(VALUE.to_vec())),
            "sha256:abc",
        )
    }

    /// A store rooted on tmpfs (`/dev/shm`) so the memory-backed check passes.
    fn shm_store() -> (tempfile::TempDir, SecretStore) {
        let dir = tempfile::Builder::new()
            .prefix("edo-secret-test")
            .tempdir_in("/dev/shm")
            .unwrap();
        let store = SecretStore::with_root(dir.path().join("secrets"));
        (dir, store)
    }

    #[test]
    fn debug_does_not_contain_bytes() {
        let secret = bytes_secret("k");
        let debug = format!("{secret:?}");
        assert!(!debug.contains("super-secret"), "{debug}");
        assert!(debug.contains(&format!("<redacted {} bytes>", VALUE.len())));
        assert!(!format!("{:?}", secret.source).contains("super-secret"));
    }

    #[test]
    fn id_validation() {
        for id in ["k", "module-signing-key.pem", "A_b.9-z", "..."] {
            bytes_secret(id).validate().unwrap();
        }
        for id in ["", ".", "..", "a/b", "../x", "a b", "a,b", "ключ", "a\nb"] {
            assert!(
                matches!(
                    bytes_secret(id).validate(),
                    Err(EnvironmentError::SecretInvalidId { .. })
                ),
                "{id:?} should be rejected"
            );
        }
    }

    #[test]
    fn target_defaults_under_run_secrets() {
        let mut secret = bytes_secret("key.pem");
        assert_eq!(secret.target(), PathBuf::from("/run/secrets/key.pem"));
        secret.target = Some(PathBuf::from("/etc/pki/key.pem"));
        assert_eq!(secret.target(), PathBuf::from("/etc/pki/key.pem"));
        assert_eq!(secret.identity(), "key.pem:sha256:abc");
    }

    #[test]
    fn policy_reads_config() {
        let config = Config::default();
        assert!(!SecretPolicy::from_config(&config).allow_disk_backed);
        config.merge(&std::collections::BTreeMap::from([(
            "environment".to_string(),
            serde_json::json!({"secrets": {"allow-disk-backed": true}}),
        )]));
        assert!(SecretPolicy::from_config(&config).allow_disk_backed);
    }

    #[test]
    fn disk_backed_store_is_refused_unless_allowed() {
        let target = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target");
        let Some(dir) = ["/var/tmp", target]
            .into_iter()
            .filter_map(|base| tempfile::tempdir_in(base).ok())
            .find(|dir| !is_memory_backed(dir.path()).unwrap())
        else {
            eprintln!("skip: no writable disk-backed directory on this host");
            return;
        };
        let store = SecretStore::with_root(dir.path().join("secrets"));
        let secret = bytes_secret("k");
        assert!(matches!(
            store.materialize(&secret, &SecretPolicy::default()),
            Err(EnvironmentError::SecretStoreDiskBacked { .. })
        ));
        let materialized = store
            .materialize(
                &secret,
                &SecretPolicy {
                    allow_disk_backed: true,
                },
            )
            .unwrap();
        assert_eq!(std::fs::read(materialized.path()).unwrap(), VALUE);
    }

    #[test]
    fn materialize_uses_private_modes_and_drop_removes() {
        let (_tmp, store) = shm_store();
        let mut secret = bytes_secret("k");
        secret.mode = 0o440;
        let materialized = store
            .materialize(&secret, &SecretPolicy::default())
            .unwrap();
        let path = materialized.path().to_path_buf();
        let dir = path.parent().unwrap().to_path_buf();
        assert!(dir.starts_with(store.root()));
        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o440);
        assert_eq!(std::fs::read(&path).unwrap(), VALUE);
        drop(materialized);
        assert!(!dir.exists(), "drop must remove the secret directory");
    }

    #[test]
    fn explicit_remove_is_idempotent() {
        let (_tmp, store) = shm_store();
        let mut materialized = store
            .materialize(&bytes_secret("k"), &SecretPolicy::default())
            .unwrap();
        let dir = materialized.path().parent().unwrap().to_path_buf();
        materialized.remove().unwrap();
        assert!(!dir.exists());
        materialized.remove().unwrap();
    }

    #[test]
    fn file_sources_are_not_materialized() {
        let (_tmp, store) = shm_store();
        let secret = Secret::new("k", SecretSource::File("/etc/hostname".into()), "f");
        assert!(matches!(
            store.materialize(&secret, &SecretPolicy::default()),
            Err(EnvironmentError::SecretMaterialize { .. })
        ));
    }

    fn create_private(path: &Path) {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .unwrap();
    }

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        dead
    }

    #[test]
    fn sweep_removes_dead_and_keeps_live_directories() {
        let (_tmp, store) = shm_store();
        create_private(store.root());
        let dead = dead_pid();
        let live = std::os::unix::process::parent_id();
        let own = std::process::id();
        let dead_dir = store.root().join(format!("{dead}.x"));
        let live_dir = store.root().join(format!("{live}.x"));
        let own_dir = store.root().join(format!("{own}.x"));
        let other = store.root().join("not-a-pid");
        for dir in [&dead_dir, &live_dir, &own_dir, &other] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("k"), b"v").unwrap();
        }
        store.sweep();
        assert!(!dead_dir.exists(), "dead pid directory must be swept");
        assert!(live_dir.exists());
        assert!(own_dir.exists());
        assert!(other.exists());
    }

    #[test]
    fn sweep_of_missing_root_is_a_no_op() {
        SecretStore::with_root("/nonexistent/edo/secrets").sweep();
    }

    #[test]
    fn remove_own_removes_only_this_process() {
        let (_tmp, store) = shm_store();
        create_private(store.root());
        let own = store.root().join(format!("{}.x", std::process::id()));
        let dead = store.root().join(format!("{}.x", dead_pid()));
        for dir in [&own, &dead] {
            std::fs::create_dir(dir).unwrap();
        }
        store.remove_own();
        assert!(!own.exists());
        assert!(
            dead.exists(),
            "only sweep removes other processes' directories"
        );
    }

    #[test]
    fn symlinked_store_is_neither_swept_nor_used() {
        let (tmp, _) = shm_store();
        let victim = tmp.path().join("victim");
        let stale = victim.join(format!("{}.important", dead_pid()));
        std::fs::create_dir_all(&stale).unwrap();
        create_private(&tmp.path().join("edo"));
        std::os::unix::fs::symlink(&victim, tmp.path().join("edo/secrets")).unwrap();
        let store = SecretStore::with_root(tmp.path().join("edo/secrets"));
        store.sweep();
        assert!(stale.exists(), "sweep must not follow a symlinked root");
        assert!(matches!(
            store.materialize(&bytes_secret("k"), &SecretPolicy::default()),
            Err(EnvironmentError::SecretMaterialize { .. })
        ));
    }

    #[test]
    fn shared_store_parent_is_neither_swept_nor_used() {
        let (tmp, _) = shm_store();
        let parent = tmp.path().join("edo");
        let store = SecretStore::with_root(parent.join("secrets"));
        create_private(store.root());
        let stale = store.root().join(format!("{}.x", dead_pid()));
        std::fs::create_dir(&stale).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        store.sweep();
        assert!(
            stale.exists(),
            "a group/world-writable parent must block the sweep"
        );
        assert!(
            store
                .materialize(&bytes_secret("k"), &SecretPolicy::default())
                .is_err()
        );
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        store.sweep();
        assert!(!stale.exists());
    }
}
