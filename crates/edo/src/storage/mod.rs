//! Storage subsystem.
//!
//! Provides a layered, content-addressable artifact store modelled after OCI
//! image layouts. [`Storage`] orchestrates multiple [`Backend`] caches (local,
//! source, build, output) while [`Artifact`], [`Layer`], and [`Id`] describe
//! the data model. The default [`LocalBackend`] persists blobs on the
//! filesystem using SHA256 digests.
//!
//! All fallible operations return [`StorageResult`], with failures modelled by
//! [`StorageError`].

mod artifact;
mod backend;
mod catalog;
mod digest;
pub mod error;
mod id;
mod local;

pub use artifact::{
    Artifact, ArtifactStageOptions, Compression, Config, Layer, LayerOptions, MediaType, Metadata,
    Requires,
};
pub use backend::{Backend, BackendImpl};
pub use catalog::Catalog;
pub use digest::{Algorithm, Digest, DigestBuilder};
pub use error::{StorageError, StorageResult};
pub use id::{Id, Name};
pub use local::LocalBackend;

use crate::util::{Reader, Writer};
use futures::future::try_join_all;
use indexmap::IndexMap;
use snafu::ResultExt;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::RwLock;
use tokio::task::JoinError;
use tracing::Instrument;

/// Handle over multiple layered artifact caches.
///
/// Orchestrates a local cache, zero-or-more source caches (priority-ordered),
/// an optional build cache, and an optional output cache. All layer data is
/// content-addressed by SHA256 digest.
#[derive(Clone)]
pub struct Storage {
    // Serialize cache configuration changes across tasks.
    inner: Arc<RwLock<Inner>>,
    // `storage.allow-secret-built-artifacts`: upload artifacts built with
    // secrets to the build and output caches.
    allow_secret_built: Arc<AtomicBool>,
    // Ids whose artifacts are built with secrets; marked whenever saved.
    secret_built: Arc<dashmap::DashSet<Id>>,
}

/// Config key that allows uploading artifacts built with secrets.
pub const ALLOW_SECRET_BUILT_KEY: &str = "allow-secret-built-artifacts";

struct Inner {
    // Local artifact and blob cache: //edo-local-cache.
    local: Backend,
    // Ordered source caches: //edo-source-cache/<name>.
    source: IndexMap<String, Backend>,
    // Optional build cache: //edo-build-cache.
    build: Option<Backend>,
    // Optional publication destination: //edo-output-cache.
    output: Option<Backend>,
}

impl Inner {
    // Initialize the local cache.
    async fn init(backend: Backend) -> StorageResult<Self> {
        Ok(Self {
            local: backend,
            source: IndexMap::new(),
            build: None,
            output: None,
        })
    }

    // Add a source cache
    fn add_source_cache(&mut self, name: &str, cache: &Backend) {
        debug!(
            subsystem = "storage",
            op = "register",
            name = %name,
            "registering source cache"
        );
        self.source.insert(name.to_string(), cache.clone());
    }

    fn add_source_cache_front(&mut self, name: &str, cache: &Backend) {
        debug!(
            subsystem = "storage",
            op = "register",
            name = %name,
            "registering source cache at front of priority list"
        );
        self.source
            .insert_before(0, name.to_string(), cache.clone());
    }

    fn remove_source_cache(&mut self, name: &str) -> Option<Backend> {
        debug!(
            subsystem = "storage",
            op = "deregister",
            name = %name,
            "deregistering source cache"
        );
        self.source.shift_remove(name)
    }

    // Set a build cache
    fn set_build_cache(&mut self, cache: &Backend) {
        debug!(
            subsystem = "storage",
            op = "register",
            "registering a build cache"
        );
        self.build = Some(cache.clone());
    }

    // Set the output cache
    fn set_output_cache(&mut self, cache: &Backend) {
        debug!(
            subsystem = "storage",
            op = "register",
            "registering an output cache"
        );
        self.output = Some(cache.clone());
    }

    // List the ids in the local cache
    async fn safe_list(&self) -> StorageResult<BTreeSet<Id>> {
        self.local.list().await
    }

    // Open an artifact in the local cache
    async fn safe_open(&self, id: &Id) -> StorageResult<Artifact> {
        debug!(subsystem = "storage", id = %id, "opening local artifact");
        self.local.open(id).await
    }

    // Open a layer in the local cache
    async fn safe_read(&self, layer: &Layer) -> StorageResult<Reader> {
        debug!(
            subsystem = "storage",
            digest = %layer.digest(),
            "opening local layer"
        );
        self.local.read(layer).await
    }

    // Create an artifact in the local cache
    async fn safe_start_layer(&self) -> StorageResult<Writer> {
        debug!(subsystem = "storage", "creating a new local layer");
        self.local.start_layer().await
    }

    // Finish writing a new layer
    async fn safe_finish_layer(
        &self,
        writer: &Writer,
        options: &LayerOptions,
    ) -> StorageResult<Layer> {
        self.local.finish_layer(writer, options).await
    }

    // Save the artifact in the local cache
    async fn safe_save(&self, artifact: &Artifact) -> StorageResult<()> {
        debug!(
            subsystem = "storage",
            id = %artifact.config().id(),
            "saving artifact to local cache"
        );
        self.local.save(artifact).await
    }

    async fn download(&self, artifact: &Artifact, backend: &Backend) -> StorageResult<()> {
        // Copy layers concurrently.
        let mut handles = Vec::new();
        for layer in artifact.layers() {
            let backend = backend.clone();
            let local = self.local.clone();
            let layer = layer.clone();
            let digest = layer.digest().clone();
            handles.push(tokio::spawn(async move {
                copy_layer(&backend, &local, &layer).await
            }.instrument(info_span!("cache-download", subsystem = "storage", op = "download", id = %artifact.config().id(), digest = %digest))));
        }
        wait(handles).await?;
        self.local.save(artifact).await?;
        Ok(())
    }

    async fn upload(&self, artifact: &Artifact, backend: &Backend) -> StorageResult<()> {
        // Copy layers concurrently.
        let mut handles = Vec::new();
        for layer in artifact.layers() {
            let backend = backend.clone();
            let local = self.local.clone();
            let layer = layer.clone();
            let digest = layer.digest().clone();
            handles.push(tokio::spawn(async move {
                copy_layer(&local, &backend, &layer).await
            }.instrument(info_span!("cache-upload", subsystem = "storage", op = "upload", id = %artifact.config().id(), digest = %digest))));
        }
        wait(handles).await?;
        backend.save(artifact).await?;
        Ok(())
    }

    // Fetch a source artifact to the local cache if it doesn't exist,
    // otherwise open it
    async fn fetch_source(&self, id: &Id) -> StorageResult<Option<Artifact>> {
        debug!(
            subsystem = "storage",
            op = "fetch",
            id = %id,
            "fetching artifact from source caches"
        );
        if self.local.has(id).await? {
            trace!(
                subsystem = "storage",
                op = "cache-hit",
                id = %id,
                "loading from the local cache as artifact exists already"
            );
            return Ok(Some(self.local.open(id).await?));
        }
        if let Some((artifact, backend)) = self.find_source(id).await? {
            self.download(&artifact, &backend).await?;
            Ok(Some(artifact))
        } else {
            Ok(None)
        }
    }

    // Find a source artifact in the source caches by the priority of the order of the
    // source caches
    async fn find_source(&self, id: &Id) -> StorageResult<Option<(Artifact, Backend)>> {
        for (_, cache) in self.source.iter() {
            if cache.has(id).await? {
                return Ok(Some((cache.open(id).await?, cache.clone())));
            }
        }
        Ok(None)
    }

    // Check for a build artifact, if found we will synchronize it to the local cache if
    // asked to
    async fn find_build(&self, id: &Id, sync: bool) -> StorageResult<Option<Artifact>> {
        debug!(
            subsystem = "storage",
            op = "fetch",
            target = "build-cache",
            id = %id,
            "fetching artifact from build cache"
        );
        // Check if we already have this artifact locally
        if self.local.has(id).await? {
            trace!(
                subsystem = "storage",
                op = "cache-hit",
                id = %id,
                "loading from the local cache as artifact exists already"
            );
            return Ok(Some(self.local.open(id).await?));
        }

        // Check if we have registered a build cache and it has this artifact
        if let Some(build) = self.build.as_ref()
            && build.has(id).await?
        {
            let artifact = build.open(id).await?;
            if sync {
                self.download(&artifact, build).await?;
            }
            return Ok(Some(artifact));
        }
        Ok(None)
    }

    // upload a build artifact if it exists
    async fn upload_build(&self, id: &Id, allow_secret_built: bool) -> StorageResult<()> {
        if let Some(build) = self.build.as_ref() {
            let artifact = self.local.open(id).await?;
            if !may_upload(&artifact, allow_secret_built, "build-cache") {
                return Ok(());
            }
            crate::ui_info!(
                subsystem = "storage",
                component = "build-cache",
                op = "upload",
                id = id;
                "build cache detected, uploading"
            );
            self.upload(&artifact, build).await?;
        }
        Ok(())
    }

    // upload an output artifact if registered to
    async fn upload_output(&self, id: &Id, allow_secret_built: bool) -> StorageResult<()> {
        if let Some(output) = self.output.as_ref() {
            let artifact = self.local.open(id).await?;
            if !may_upload(&artifact, allow_secret_built, "output-cache") {
                return Ok(());
            }
            crate::ui_info!(
                subsystem = "storage",
                component = "output-cache",
                op = "upload",
                id = id;
                "output cache detected, uploading"
            );
            self.upload(&artifact, output).await?;
        }
        Ok(())
    }

    pub async fn prune_local(&self, id: &Id) -> StorageResult<()> {
        self.local.prune(id).await
    }

    pub async fn prune_local_all(&self) -> StorageResult<()> {
        self.local.prune_all().await
    }

    pub async fn drop_local(&self, id: &Id) -> StorageResult<()> {
        self.local.del(id).await
    }

    pub async fn drop_local_matching(&self, id: &Id) -> StorageResult<()> {
        // Release the listing lock before deleting entries.
        let matching = self.local.list().await?;
        let prefix = id.prefix();
        for entry in matching {
            if entry.prefix() == prefix {
                self.local.del(&entry).await?;
            }
        }
        Ok(())
    }
}

impl Storage {
    /// Initialize storage with the given backend as the local cache.
    pub async fn init(backend: &Backend) -> StorageResult<Self> {
        Ok(Self {
            inner: Arc::new(RwLock::new(Inner::init(backend.clone()).await?)),
            allow_secret_built: Arc::new(AtomicBool::new(false)),
            secret_built: Arc::new(dashmap::DashSet::new()),
        })
    }

    /// Allow uploading artifacts built with secrets to the build and output
    /// caches (`[storage] allow-secret-built-artifacts`).
    pub fn set_allow_secret_built_artifacts(&self, allow: bool) {
        self.allow_secret_built.store(allow, Ordering::SeqCst);
    }

    fn allow_secret_built(&self) -> bool {
        self.allow_secret_built.load(Ordering::SeqCst)
    }

    /// Add a new source cache to the end of the priority list
    pub async fn add_source_cache(&self, name: &str, cache: &Backend) {
        self.inner.write().await.add_source_cache(name, cache);
    }

    /// Add a new source cache to the front of the priority list
    pub async fn add_source_cache_front(&self, name: &str, cache: &Backend) {
        self.inner.write().await.add_source_cache_front(name, cache);
    }

    /// Remove a source cache
    pub async fn remove_source_cache(&self, name: &str) -> Option<Backend> {
        self.inner.write().await.remove_source_cache(name)
    }

    /// Set the build cache
    pub async fn set_build(&self, cache: &Backend) {
        self.inner.write().await.set_build_cache(cache);
    }

    /// Set the output cache
    pub async fn set_output(&self, cache: &Backend) {
        self.inner.write().await.set_output_cache(cache);
    }

    /// Checks whether `id` is cached locally without network access.
    pub async fn has_local(&self, id: &Id) -> StorageResult<bool> {
        self.inner.read().await.local.has(id).await
    }

    /// Checks for a local blob by digest without network access.
    pub async fn has_local_blob(&self, digest: &Digest) -> StorageResult<bool> {
        self.inner.read().await.local.has_blob(digest).await
    }

    /// Returns a local blob's size, if present, without network access.
    pub async fn local_blob_size(&self, digest: &Digest) -> StorageResult<Option<u64>> {
        self.inner.read().await.local.blob_size(digest).await
    }

    /// Lists local artifacts without network access.
    pub async fn safe_list(&self) -> StorageResult<BTreeSet<Id>> {
        self.inner.read().await.safe_list().await
    }

    /// Opens a local artifact without network access.
    pub async fn safe_open(&self, id: &Id) -> StorageResult<Artifact> {
        self.inner.read().await.safe_open(id).await
    }

    /// Opens a local layer without network access.
    pub async fn safe_read(&self, layer: &Layer) -> StorageResult<Reader> {
        self.inner.read().await.safe_read(layer).await
    }

    /// All new artifacts should be created first in the local cache with safe_create
    pub async fn safe_start_layer(&self) -> StorageResult<Writer> {
        self.inner.read().await.safe_start_layer().await
    }

    /// Finish writing of a local layer
    pub async fn safe_finish_layer(
        &self,
        writer: &Writer,
        options: &LayerOptions,
    ) -> StorageResult<Layer> {
        self.inner
            .write()
            .await
            .safe_finish_layer(writer, options)
            .await
    }

    /// Finish creation of a new local artifact. Ids registered with
    /// [`Storage::mark_built_with_secrets`] are saved marked.
    pub async fn safe_save(&self, artifact: &Artifact) -> StorageResult<()> {
        let id = artifact.config().id();
        if !artifact.config().built_with_secrets() && self.secret_built.contains(id) {
            let mut marked = artifact.clone();
            marked.config_mut().set_built_with_secrets(true);
            return self.inner.read().await.safe_save(&marked).await;
        }
        self.inner.read().await.safe_save(artifact).await
    }

    /// Saves the artifact for `id` marked `built-with-secrets` from now on,
    /// so no unmarked copy ever exists, even if the build is interrupted.
    pub fn mark_built_with_secrets(&self, id: &Id) {
        self.secret_built.insert(id.clone());
    }

    /// Fetches and opens a source locally; may access networked caches.
    pub async fn fetch_source(&self, id: &Id) -> StorageResult<Option<Artifact>> {
        self.inner.read().await.fetch_source(id).await
    }

    /// Finds a source in priority order; may access networked caches.
    pub async fn find_source(&self, id: &Id) -> StorageResult<Option<(Artifact, Backend)>> {
        self.inner.read().await.find_source(id).await
    }

    /// Finds a build artifact; may access the networked build cache.
    pub async fn find_build(&self, id: &Id, sync: bool) -> StorageResult<Option<Artifact>> {
        self.inner.read().await.find_build(id, sync).await
    }

    /// Upload a build artifact if we have a build cache
    /// Artifacts built with secrets are skipped with a warning unless allowed
    /// by [`Storage::set_allow_secret_built_artifacts`].
    pub async fn upload_build(&self, id: &Id) -> StorageResult<()> {
        let allow = self.allow_secret_built();
        self.inner.read().await.upload_build(id, allow).await
    }

    /// Upload an artifact to the output cache if one is registered. Artifacts
    /// built with secrets are skipped with a warning unless allowed.
    pub async fn upload_output(&self, id: &Id) -> StorageResult<()> {
        let allow = self.allow_secret_built();
        self.inner.read().await.upload_output(id, allow).await
    }

    /// Prune the local cache of all artifacts sharing a prefix with `id` except `id` itself.
    pub async fn prune_local(&self, id: &Id) -> StorageResult<()> {
        self.inner.read().await.prune_local(id).await
    }

    /// Remove all artifacts and blobs from the local cache.
    pub async fn prune_local_all(&self) -> StorageResult<()> {
        self.inner.read().await.prune_local_all().await
    }

    /// Removes `id` from the local cache, retaining shared blobs; missing ids are a no-op.
    pub async fn drop_local(&self, id: &Id) -> StorageResult<()> {
        self.inner.read().await.drop_local(id).await
    }

    /// Removes all local artifacts sharing `id`'s prefix, retaining shared blobs.
    pub async fn drop_local_matching(&self, id: &Id) -> StorageResult<()> {
        self.inner.read().await.drop_local_matching(id).await
    }
}

/// Whether `artifact` may go to the remote `cache`; warns when it may not.
fn may_upload(artifact: &Artifact, allow_secret_built: bool, cache: &str) -> bool {
    if !artifact.config().built_with_secrets() || allow_secret_built {
        return true;
    }
    crate::ui_warn!(
        subsystem = "storage",
        component = cache,
        op = "upload",
        id = artifact.config().id();
        "not uploading an artifact built with secrets to the {cache}; set `[storage] {ALLOW_SECRET_BUILT_KEY} = true` to allow it"
    );
    false
}

/// Copies `layer` between backends, hashing with the layer's own algorithm so
/// the blob lands where the manifest points, and verifies the result.
async fn copy_layer(from: &Backend, to: &Backend, layer: &Layer) -> StorageResult<()> {
    let mut reader = from.read(layer).await?;
    let mut writer = to.start_layer().await?;
    writer.set_algorithm(layer.digest().algorithm());
    tokio::io::copy(&mut reader, &mut writer)
        .await
        .context(error::IoSnafu)?;
    let copied = to
        .finish_layer(
            &writer,
            &LayerOptions::builder()
                .media_type(layer.media_type().clone())
                .maybe_platform(layer.platform().clone())
                .build(),
        )
        .await?;
    snafu::ensure!(
        copied.digest() == layer.digest(),
        error::DigestMismatchSnafu {
            expected: layer.digest().clone(),
            actual: copied.digest().clone(),
        }
    );
    Ok(())
}

async fn wait<I, R>(handles: I) -> StorageResult<Vec<R>>
where
    R: Clone,
    I: IntoIterator,
    I::Item: Future<Output = std::result::Result<StorageResult<R>, JoinError>>,
{
    let result = try_join_all(handles).await;
    let mut success = Vec::new();
    let mut failures = Vec::new();
    for entry in result.context(error::JoinSnafu)? {
        match entry {
            Ok(result) => success.push(result),
            Err(e) => failures.push(e),
        }
    }
    if !failures.is_empty() {
        error::ChildSnafu { children: failures }.fail()
    } else {
        Ok(success)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{Addr, Config as EdoConfig, Element, FromElementNoContext};
    use std::collections::BTreeMap;
    use std::path::Path;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PAYLOAD: &[u8] = b"layer payload";

    async fn backend(root: &Path) -> Backend {
        let mut config = BTreeMap::new();
        config.insert(
            "path".to_string(),
            serde_json::Value::String(root.to_string_lossy().to_string()),
        );
        let element = Element::builder()
            .addr(Addr::parse("//edo-test-cache").unwrap())
            .kind("local")
            .config(config)
            .build();
        let config = EdoConfig::load::<&Path>(None).await.unwrap();
        Backend::new(LocalBackend::new(&element, &config).await.unwrap())
    }

    /// Saves a single-layer artifact hashed with `algorithm` into `backend`.
    async fn seed(backend: &Backend, algorithm: &Algorithm) -> Artifact {
        let mut writer = backend.start_layer().await.unwrap();
        writer.set_algorithm(algorithm);
        writer.write_all(PAYLOAD).await.unwrap();
        writer.shutdown().await.unwrap();
        let layer = backend
            .finish_layer(
                &writer,
                &LayerOptions::builder()
                    .media_type(MediaType::File(Compression::None))
                    .build(),
            )
            .await
            .unwrap();
        assert_eq!(layer.digest().algorithm(), algorithm);
        let id = Id::builder()
            .name("thing")
            .digest(layer.digest().clone())
            .build();
        let artifact = Artifact::builder()
            .media_type(MediaType::Manifest)
            .config(Config::builder().id(id).build())
            .layers(vec![layer])
            .build();
        backend.save(&artifact).await.unwrap();
        artifact
    }

    async fn read_all(backend: &Backend, layer: &Layer) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut reader = backend.read(layer).await.unwrap();
        reader.read_to_end(&mut buf).await.unwrap();
        buf
    }

    #[tokio::test]
    async fn download_keeps_layer_digest_algorithm() {
        for algorithm in [Algorithm::Sha256, Algorithm::Sha512, Algorithm::Blake3] {
            let (local_dir, remote_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let local = backend(local_dir.path()).await;
            let remote = backend(remote_dir.path()).await;
            let storage = Storage::init(&local).await.unwrap();
            storage.add_source_cache("remote", &remote).await;
            let artifact = seed(&remote, &algorithm).await;

            let fetched = storage
                .fetch_source(artifact.config().id())
                .await
                .unwrap()
                .expect("artifact in source cache");
            let layer = &fetched.layers()[0];
            assert_eq!(read_all(&local, layer).await, PAYLOAD, "{algorithm}");
        }
    }

    #[tokio::test]
    async fn upload_keeps_layer_digest_algorithm() {
        for algorithm in [Algorithm::Sha256, Algorithm::Sha512, Algorithm::Blake3] {
            let (local_dir, remote_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let local = backend(local_dir.path()).await;
            let remote = backend(remote_dir.path()).await;
            let storage = Storage::init(&local).await.unwrap();
            storage.set_build(&remote).await;
            let artifact = seed(&local, &algorithm).await;

            storage.upload_build(artifact.config().id()).await.unwrap();
            let layer = &artifact.layers()[0];
            assert_eq!(read_all(&remote, layer).await, PAYLOAD, "{algorithm}");
        }
    }

    #[tokio::test]
    async fn upload_gate_skips_secret_built_artifacts_unless_allowed() {
        let dirs = [(); 3].map(|_| TempDir::new().unwrap());
        let local = backend(dirs[0].path()).await;
        let build = backend(dirs[1].path()).await;
        let output = backend(dirs[2].path()).await;
        let storage = Storage::init(&local).await.unwrap();
        storage.set_build(&build).await;
        storage.set_output(&output).await;
        let mut artifact = seed(&local, &Algorithm::Blake3).await;
        artifact.config_mut().set_built_with_secrets(true);
        storage.safe_save(&artifact).await.unwrap();
        let id = artifact.config().id();

        storage.upload_build(id).await.unwrap();
        storage.upload_output(id).await.unwrap();
        assert!(storage.has_local(id).await.unwrap(), "local save is kept");
        assert!(
            storage
                .safe_open(id)
                .await
                .unwrap()
                .config()
                .built_with_secrets()
        );
        assert!(
            !build.has(id).await.unwrap(),
            "build upload must be skipped"
        );
        assert!(
            !output.has(id).await.unwrap(),
            "output upload must be skipped"
        );

        storage.set_allow_secret_built_artifacts(true);
        storage.upload_build(id).await.unwrap();
        storage.upload_output(id).await.unwrap();
        assert!(build.open(id).await.unwrap().config().built_with_secrets());
        assert!(output.has(id).await.unwrap());
    }

    /// A marked id is never saved unmarked, so an interrupted build can't
    /// leave an unmarked artifact behind.
    #[tokio::test]
    async fn marked_ids_are_saved_built_with_secrets() {
        let (local_dir, remote_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let local = backend(local_dir.path()).await;
        let remote = backend(remote_dir.path()).await;
        let storage = Storage::init(&local).await.unwrap();
        storage.set_build(&remote).await;
        let artifact = seed(&local, &Algorithm::Blake3).await;
        let id = artifact.config().id();
        storage.mark_built_with_secrets(id);
        storage.safe_save(&artifact).await.unwrap();
        assert!(
            storage
                .safe_open(id)
                .await
                .unwrap()
                .config()
                .built_with_secrets()
        );
        storage.upload_build(id).await.unwrap();
        assert!(
            !remote.has(id).await.unwrap(),
            "build upload must be skipped"
        );
    }

    #[tokio::test]
    async fn unflagged_artifacts_upload_and_serialize_without_the_key() {
        let (local_dir, remote_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let local = backend(local_dir.path()).await;
        let remote = backend(remote_dir.path()).await;
        let storage = Storage::init(&local).await.unwrap();
        storage.set_build(&remote).await;
        let artifact = seed(&local, &Algorithm::Blake3).await;
        storage.upload_build(artifact.config().id()).await.unwrap();
        assert!(remote.has(artifact.config().id()).await.unwrap());

        let json = serde_json::to_value(artifact.config()).unwrap();
        assert!(json.get("built-with-secrets").is_none(), "{json}");
        let round: Config = serde_json::from_value(json).unwrap();
        assert!(!round.built_with_secrets());

        let mut flagged = artifact.config().clone();
        flagged.set_built_with_secrets(true);
        let json = serde_json::to_value(&flagged).unwrap();
        assert_eq!(json["built-with-secrets"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn download_rejects_corrupted_layer() {
        let (local_dir, remote_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let local = backend(local_dir.path()).await;
        let remote = backend(remote_dir.path()).await;
        let storage = Storage::init(&local).await.unwrap();
        storage.add_source_cache("remote", &remote).await;
        let artifact = seed(&remote, &Algorithm::Blake3).await;
        let id = artifact.config().id();
        let blob = remote_dir
            .path()
            .join("blobs")
            .join(artifact.layers()[0].digest().as_path());
        std::fs::write(&blob, b"tampered").unwrap();

        let err = storage.fetch_source(id).await.unwrap_err();
        let StorageError::Child { children } = &err else {
            panic!("unexpected error: {err}");
        };
        assert!(
            matches!(children.as_slice(), [StorageError::DigestMismatch { .. }]),
            "unexpected error: {err}"
        );
        assert!(!storage.has_local(id).await.unwrap());
    }
}
