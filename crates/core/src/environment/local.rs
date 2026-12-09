use async_trait::async_trait;
use dashmap::DashMap;
use parking_lot::Mutex;
use snafu::{ResultExt, ensure};
use std::path::absolute;
use std::path::{Path, PathBuf};
use tokio::fs::File;
use tokio::fs::create_dir_all;

use edo::{
    context::{Context, Element, FromElement, Log},
    environment::{
        Attachment, EnvResult, Environment, EnvironmentImpl, FarmImpl, MaterializedSecret, Mount,
        SecretPolicy, SecretSource, SecretStore,
        error::{AttachmentsUnsupportedSnafu, SecretsUnsupportedSnafu},
        validate_mounts,
    },
    record,
    storage::{Id, MediaType, Storage},
    util::{Reader, Writer, cmd_noinput, cmd_noredirect, from_dash},
};

/// A farm that creates local (host-native) build environments.
#[derive(Default)]
pub struct LocalFarm {
    /// Accept secrets even though a local environment cannot isolate them.
    allow_secrets: bool,
    secret_policy: SecretPolicy,
}

/// Options of a `local` environment element.
#[derive(serde::Deserialize, Debug, Default)]
struct LocalOptions {
    #[serde(default, rename = "allow-secrets")]
    allow_secrets: bool,
}

unsafe impl Send for LocalFarm {}
unsafe impl Sync for LocalFarm {}

#[async_trait]
impl FarmImpl for LocalFarm {
    async fn setup(&self, _log: &Log, _storage: &Storage) -> EnvResult<()> {
        Ok(())
    }

    async fn create(&self, _log: &Log, path: &Path) -> EnvResult<Environment> {
        trace!(
            subsystem = "environment",
            component = "local",
            path = %path.display(),
            "creating new local environment"
        );
        Ok(Environment::new(LocalEnv::new(
            path,
            self.allow_secrets,
            self.secret_policy,
        )))
    }
}

#[async_trait]
impl FromElement for LocalFarm {
    type Error = error::Error;

    async fn new(element: &Element, ctx: &Context) -> Result<Self, Self::Error> {
        let options: LocalOptions = element.get()?;
        Ok(Self {
            allow_secrets: options.allow_secrets,
            secret_policy: SecretPolicy::from_config(ctx.config()),
        })
    }
}

/// A local build environment rooted at a filesystem path.
///
/// Mounts are unsupported: the host cannot enforce read-only mounts at
/// arbitrary paths. Secrets are rejected unless the farm sets
/// `allow-secrets = true`; then [`EnvironmentImpl::expand`] resolves a
/// secret target to its host file, without any isolation.
pub struct LocalEnv {
    path: PathBuf,
    env: DashMap<String, String>,
    allow_secrets: bool,
    secret_policy: SecretPolicy,
    secret_store: SecretStore,
    /// Secret target -> host path.
    secrets: DashMap<PathBuf, PathBuf>,
    materialized: Mutex<Vec<MaterializedSecret>>,
}

impl LocalEnv {
    fn new(path: &Path, allow_secrets: bool, secret_policy: SecretPolicy) -> Self {
        Self {
            path: path.to_path_buf(),
            env: DashMap::new(),
            allow_secrets,
            secret_policy,
            secret_store: SecretStore::new(),
            secrets: DashMap::new(),
            materialized: Mutex::new(Vec::new()),
        }
    }

    /// Removes materialized secret files.
    fn remove_secrets(&self) {
        for mut secret in self.materialized.lock().drain(..) {
            let _ = secret.remove();
        }
    }
}

unsafe impl Send for LocalEnv {}
unsafe impl Sync for LocalEnv {}

#[async_trait]
impl EnvironmentImpl for LocalEnv {
    async fn expand(&self, path: &Path) -> EnvResult<PathBuf> {
        if let Some(host) = self.secrets.get(path) {
            return Ok(host.value().clone());
        }
        ensure!(
            !path.starts_with("/") || path.starts_with(&self.path),
            error::MutateSnafu {
                path: path.to_path_buf()
            }
        );
        if path.starts_with(&self.path) {
            return Ok(path.to_path_buf());
        }
        absolute(self.path.join(path))
            .context(error::AbsoluteSnafu)
            .map_err(|e| e.into())
    }

    async fn set_env(&self, key: &str, value: &str) -> EnvResult<()> {
        trace!(
            subsystem = "environment",
            component = "local",
            op = "set-env",
            key = %key,
            "setting environment variable"
        );
        self.env.insert(key.to_string(), value.to_string());
        Ok(())
    }

    async fn get_env(&self, key: &str) -> Option<String> {
        self.env.get(key).map(|x| x.value().clone())
    }

    async fn setup(&self, log: &Log, _storage: &Storage) -> EnvResult<()> {
        // make sure the directory we want exists
        if !self.path.exists() {
            trace!(
                subsystem = "environment",
                component = "local",
                op = "create-dir",
                path = %self.path.display(),
                "creating environment directory"
            );
            record!(
                log,
                "create_dir",
                "creating environment directory at {:?}",
                self.path
            );
            tokio::fs::create_dir_all(&self.path)
                .await
                .context(error::CreateDirectorySnafu)?;
        }

        Ok(())
    }

    async fn attach(&self, log: &Log, attachments: &[Attachment]) -> EnvResult<()> {
        let mut secrets = Vec::new();
        for attachment in attachments {
            match attachment {
                Attachment::Secret(secret) => {
                    ensure!(self.allow_secrets, SecretsUnsupportedSnafu);
                    secret.validate()?;
                    secrets.push(secret);
                }
                _ => return AttachmentsUnsupportedSnafu.fail(),
            }
        }
        if secrets.is_empty() {
            return Ok(());
        }
        let mut materialized = Vec::new();
        let mut new = Vec::new();
        for secret in &secrets {
            let source = match &secret.source {
                SecretSource::File(path) => path.clone(),
                SecretSource::Bytes(_) => {
                    let file = self.secret_store.materialize(secret, &self.secret_policy)?;
                    let path = file.path().to_path_buf();
                    materialized.push(file);
                    path
                }
            };
            new.push(Mount {
                source,
                target: secret.target(),
            });
        }
        let existing: Vec<Mount> = self
            .secrets
            .iter()
            .map(|entry| Mount {
                source: entry.value().clone(),
                target: entry.key().clone(),
            })
            .collect();
        validate_mounts(&existing, &new, &[])?;
        for (secret, mount) in secrets.iter().zip(&new) {
            match &secret.source {
                SecretSource::File(path) => {
                    record!(
                        log,
                        "attach-secret",
                        "{} -> {:?} (from {path:?}, not isolated)",
                        secret.id,
                        mount.target
                    );
                }
                SecretSource::Bytes(_) => {
                    record!(
                        log,
                        "attach-secret",
                        "{} -> {:?} (not isolated)",
                        secret.id,
                        mount.target
                    );
                }
            }
        }
        for mount in new {
            self.secrets.insert(mount.target, mount.source);
        }
        self.materialized.lock().extend(materialized);
        Ok(())
    }

    async fn up(&self, _log: &Log) -> EnvResult<()> {
        // No spinup needed for a local environment
        Ok(())
    }

    async fn down(&self, _log: &Log) -> EnvResult<()> {
        // No spindown needed for a local environment
        self.remove_secrets();
        Ok(())
    }

    async fn clean(&self, log: &Log) -> EnvResult<()> {
        self.remove_secrets();
        // Delete the directory
        if self.path.exists() {
            trace!(
                subsystem = "environment",
                component = "local",
                op = "remove-dir",
                path = %self.path.display(),
                "removing environment directory"
            );
            record!(
                log,
                "remove_dir",
                "removing environment directory at {:?}",
                self.path
            );
            tokio::fs::remove_dir_all(&self.path)
                .await
                .context(error::RemoveDirectorySnafu)?;
        }
        Ok(())
    }

    async fn create_dir(&self, path: &Path) -> EnvResult<()> {
        let path = self.path.join(path);
        trace!(
            subsystem = "environment",
            component = "local",
            op = "create-dir",
            path = %path.display(),
            "creating directory"
        );
        create_dir_all(path)
            .await
            .context(error::CreateDirectorySnafu)?;
        Ok(())
    }

    async fn write_bytes(&self, path: &Path, buffer: &[u8]) -> EnvResult<()> {
        let file_path = self.path.join(path);
        if let Some(parent) = file_path.parent()
            && !parent.exists()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .context(error::CreateDirectorySnafu)?;
        }
        trace!(
            subsystem = "environment",
            component = "local",
            op = "write-file",
            path = %file_path.display(),
            "writing contents to file"
        );
        tokio::fs::write(&file_path, buffer)
            .await
            .context(error::CreateFileSnafu)?;
        Ok(())
    }

    async fn write_stream(&self, path: &Path, mut reader: Reader) -> EnvResult<()> {
        let file_path = self.path.join(path);
        if let Some(parent) = file_path.parent()
            && !parent.exists()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .context(error::CreateDirectorySnafu)?;
        }
        trace!(
            subsystem = "environment",
            component = "local",
            op = "write-file",
            path = %file_path.display(),
            "writing contents to file"
        );
        let mut file = File::create(&file_path)
            .await
            .context(error::CreateFileSnafu)?;
        tokio::io::copy(&mut reader, &mut file)
            .await
            .context(error::WriteFileSnafu)?;
        Ok(())
    }

    async fn unpack_stream(
        &self,
        path: &Path,
        media_type: &MediaType,
        reader: Reader,
    ) -> EnvResult<()> {
        let file_path = self.path.join(path);
        if !file_path.exists() {
            tokio::fs::create_dir_all(&file_path)
                .await
                .context(error::CreateDirectorySnafu)?;
        }
        match media_type {
            MediaType::Zip(..) => {
                trace!(
                    subsystem = "environment",
                    component = "local",
                    op = "unpack-zip",
                    path = %file_path.display(),
                    "unpacking zip"
                );
                super::extract_zip_stream(&file_path, reader).await?;
            }
            _ => {
                trace!(
                    subsystem = "environment",
                    component = "local",
                    op = "unpack",
                    path = %file_path.display(),
                    "unpacking archive"
                );
                edo::util::archive::unpack(reader, &file_path, true)
                    .await
                    .context(error::ExtractSnafu)?;
            }
        }
        Ok(())
    }

    async fn read_bytes(&self, path: &Path) -> EnvResult<Vec<u8>> {
        let file_path = self.path.join(path);
        ensure!(
            file_path.exists(),
            error::NotFoundSnafu {
                path: path.to_path_buf()
            }
        );
        Ok(tokio::fs::read(&file_path)
            .await
            .context(error::ReadFileSnafu)?)
    }

    async fn read_stream(&self, path: &Path, mut writer: Writer) -> EnvResult<()> {
        let file_path = self.path.join(path);
        ensure!(
            file_path.exists(),
            error::NotFoundSnafu {
                path: path.to_path_buf()
            }
        );
        if file_path.is_file() {
            trace!(
                subsystem = "environment",
                component = "local",
                op = "read-file",
                path = %file_path.display(),
                "reading file"
            );
            let mut file = File::open(&file_path).await.context(error::ReadFileSnafu)?;
            tokio::io::copy(&mut file, &mut writer)
                .await
                .context(error::ReadFileSnafu)?;
        } else {
            trace!(
                subsystem = "environment",
                component = "local",
                op = "archive",
                path = %file_path.display(),
                "archiving directory"
            );
            edo::util::archive::pack_dir(writer, &file_path)
                .await
                .context(error::ArchiveSnafu)?;
        }
        Ok(())
    }

    #[tracing::instrument(name = "local-exec", skip_all, fields(id = %id))]
    async fn execute(&self, log: &Log, id: &Id, path: &Path, cmd: &str) -> EnvResult<bool> {
        let work_dir = self.path.join(path);
        trace!(
            subsystem = "environment",
            component = "local",
            op = "exec",
            path = %work_dir.display(),
            "running command"
        );
        record!(log, "exec", "sh -c {cmd}");
        let status = cmd_noinput(&work_dir, log, "sh", ["-c", cmd], &from_dash(&self.env))
            .context(error::FailedSnafu)?;
        Ok(status)
    }

    fn shell(&self, path: &Path) -> EnvResult<()> {
        let work_dir = self.path.join(path);
        cmd_noredirect(&work_dir, "sh", Vec::<String>::new(), &from_dash(&self.env))
            .context(error::FailedSnafu)?;
        Ok(())
    }
}

pub mod error {
    use snafu::Snafu;
    use std::path::PathBuf;

    use edo::{context::error::ContextError, environment::error::EnvironmentError};

    #[derive(Snafu, Debug)]
    #[snafu(visibility(pub))]
    pub enum Error {
        #[snafu(display("failed to expand path into an absoluyte path: {source}"))]
        Absolute { source: std::io::Error },
        #[snafu(display("failed to archive directory: {source}"))]
        Archive { source: std::io::Error },
        #[snafu(transparent)]
        Context { source: ContextError },
        #[snafu(display("failed to create a file: {source}"))]
        CreateFile { source: std::io::Error },
        #[snafu(display("failed to create a directory: {source}"))]
        CreateDirectory { source: std::io::Error },
        #[snafu(display("failed to extract archive: {source}"))]
        Extract { source: std::io::Error },
        #[snafu(display("command failed to execute: {source}"))]
        Failed { source: std::io::Error },
        #[snafu(display("cannot mutate things in a root path: {}", path.display()))]
        Mutate { path: PathBuf },
        #[snafu(display("file at path {} does not exist", path.display()))]
        NotFound { path: PathBuf },
        #[snafu(display("no path provided to create local environments inside"))]
        PathRequired,
        #[snafu(display("failed to read file: {source}"))]
        ReadFile { source: std::io::Error },
        #[snafu(display("failed to remove a directory: {source}"))]
        RemoveDirectory { source: std::io::Error },
        #[snafu(display("failed to write to file: {source}"))]
        WriteFile { source: std::io::Error },
    }

    impl From<Error> for EnvironmentError {
        fn from(value: Error) -> Self {
            Self::Implementation {
                source: Box::new(value),
            }
        }
    }

    impl From<Error> for ContextError {
        fn from(value: Error) -> Self {
            Self::Component {
                source: Box::new(value),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edo::environment::{EnvironmentError, Secret};
    use zeroize::Zeroizing;

    async fn test_log(dir: &Path) -> Log {
        let mgr = edo::context::LogManager::init(
            std::env::temp_dir().join("edo-core-test-logs"),
            edo::context::LogVerbosity::Info,
            edo::context::EventLog::Disabled,
        )
        .await
        .unwrap();
        Log::new(&mgr, dir.join("local.log")).unwrap()
    }

    /// A local environment whose secret store is on tmpfs; the returned
    /// directory holds the store.
    fn local(dir: &Path, allow_secrets: bool) -> (tempfile::TempDir, LocalEnv) {
        let mut env = LocalEnv::new(&dir.join("env"), allow_secrets, SecretPolicy::default());
        let shm = tempfile::Builder::new()
            .prefix("edo-local-test")
            .tempdir_in("/dev/shm")
            .unwrap();
        env.secret_store = SecretStore::with_root(shm.path().join("secrets"));
        (shm, env)
    }

    fn bytes_secret(id: &str, value: &[u8]) -> Attachment {
        Attachment::Secret(Secret::new(
            id,
            SecretSource::Bytes(Zeroizing::new(value.to_vec())),
            "fp",
        ))
    }

    #[tokio::test]
    async fn mounts_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let log = test_log(dir.path()).await;
        let (_shm, env) = local(dir.path(), true);
        env.attach(&log, &[]).await.unwrap();
        let err = env
            .attach(
                &log,
                &[Attachment::Mount(Mount {
                    source: dir.path().to_path_buf(),
                    target: PathBuf::from("/opt/test"),
                })],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, EnvironmentError::AttachmentsUnsupported));
    }

    #[tokio::test]
    async fn secrets_are_rejected_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let log = test_log(dir.path()).await;
        let (_shm, env) = local(dir.path(), false);
        let err = env
            .attach(&log, &[bytes_secret("k", b"value")])
            .await
            .unwrap_err();
        assert!(matches!(err, EnvironmentError::SecretsUnsupported));
        assert!(env.materialized.lock().is_empty());
    }

    #[tokio::test]
    async fn allowed_secrets_expand_to_their_host_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = test_log(dir.path()).await;
        let (_shm, env) = local(dir.path(), true);
        let host = dir.path().join("key.pem");
        std::fs::write(&host, b"file-secret").unwrap();
        let mut file = Secret::new("key.pem", SecretSource::File(host.clone()), "fp");
        file.target = Some(PathBuf::from("/etc/pki/key.pem"));
        env.attach(
            &log,
            &[bytes_secret("k", b"bytes-secret"), Attachment::Secret(file)],
        )
        .await
        .unwrap();

        let bytes = env.expand(Path::new("/run/secrets/k")).await.unwrap();
        assert_eq!(std::fs::read(&bytes).unwrap(), b"bytes-secret");
        assert!(bytes.starts_with(env.secret_store.root()));
        assert_eq!(
            env.expand(Path::new("/etc/pki/key.pem")).await.unwrap(),
            host
        );
        let logged = std::fs::read_to_string(log.path()).unwrap();
        assert!(logged.contains("attach-secret"), "{logged}");
        assert!(!logged.contains("bytes-secret"), "{logged}");

        // A second secret at the same target conflicts.
        assert!(matches!(
            env.attach(&log, &[bytes_secret("k", b"again")]).await,
            Err(EnvironmentError::MountTargetConflict { .. })
        ));

        env.clean(&log).await.unwrap();
        assert!(!bytes.exists(), "clean must remove materialized secrets");
        assert!(host.exists(), "file secrets are never removed");
    }
}
