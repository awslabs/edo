use async_trait::async_trait;
use merkle_hash::MerkleTree;
use snafu::{ResultExt, ensure};
use std::path::{PathBuf, absolute};
use tokio::{fs::File, io::AsyncWriteExt};

use edo::{
    context::{Context, Element, FromElement, Log},
    record,
    source::{SourceImpl, SourceResult},
    storage::{Artifact, Compression, Config, Digest, Id, LayerOptions, MediaType, Storage},
};

/// A source backed by a local filesystem path.
#[derive(serde::Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct LocalSource {
    path: PathBuf,
    out: Option<PathBuf>,
}

/// Folds an optional `out` value into a hash so two otherwise-identical
/// sources with different `out`s produce different ids. Empty/missing
/// `out` hashes a stable empty marker so old ids stay deterministic.
fn out_bytes(out: Option<&PathBuf>) -> Vec<u8> {
    out.and_then(|p| p.to_str())
        .unwrap_or("")
        .as_bytes()
        .to_vec()
}

#[async_trait]
impl FromElement for LocalSource {
    type Error = error::Error;

    async fn new(element: &Element, ctx: &Context) -> Result<Self, error::Error> {
        let mut source: Self = element.get()?;
        // Relative paths are project-relative, not cwd-relative.
        source.path = ctx.project_dir().join(&source.path);
        Ok(source)
    }
}

#[async_trait]
impl SourceImpl for LocalSource {
    async fn get_unique_id(&self) -> SourceResult<Id> {
        // The digest should be calculated as a merkle hash of the source files
        let apath = absolute(&self.path).context(error::AbsoluteSnafu)?;
        let merkle = MerkleTree::builder(apath.to_string_lossy().as_ref())
            .build()
            .context(error::MerkleSnafu)?;
        let hash = merkle.root.item.hash;
        // Fold `out` into the manifest digest so `out` changes invalidate
        // the cached manifest. The blob itself is still derived purely
        // from the file content; only the *manifest* id changes.
        let mut digest = Digest::builder();
        digest
            .update(hash.as_slice())
            .update(out_bytes(self.out.as_ref()));

        let id = Id::builder()
            .name(
                self.path
                    .file_name()
                    .unwrap_or(self.path.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
            )
            .digest(digest.build())
            .build();
        trace!(subsystem = "source", component = "local", id = %id, "calculated id");
        Ok(id)
    }

    async fn fetch(&self, log: &Log, storage: &Storage) -> SourceResult<Artifact> {
        let id = self.get_unique_id().await?;

        // First create the manifest
        let mut artifact = Artifact::builder()
            .media_type(MediaType::File(Compression::None))
            .config(Config::builder().id(id.clone()).build())
            .build();
        // Start our layer
        let mut writer = storage.safe_start_layer().await?;
        // If the path is a file we do that
        let (media_type, path_hint) = if self.path.is_file() {
            trace!(
                subsystem = "source",
                component = "local",
                op = "read",
                path = %self.path.display(),
                "reading file"
            );
            let mut reader = File::open(&self.path).await.context(error::ReadFileSnafu)?;
            record!(log, "copy", "storing file from {:?}", self.path);
            tokio::io::copy(&mut reader, &mut writer)
                .await
                .context(error::ReadFileSnafu)?;
            // Detect the media type from the filename so local archives
            // (.tar, .tar.gz, .tgz, .zip, ...) are extracted at stage
            // time rather than copied verbatim.
            let filename = self
                .path
                .file_name()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_default();
            let media_type = MediaType::detect(&filename)?;
            let path_hint = self.out.clone().or_else(|| {
                self.path
                    .file_name()
                    .map(|x| x.to_str().unwrap())
                    .map(PathBuf::from)
            });
            (media_type, path_hint)
        } else {
            // We want to archive it if its a directory
            trace!(
                subsystem = "source",
                component = "local",
                op = "archive",
                path = %self.path.display(),
                "archiving directory"
            );
            record!(
                log,
                "archive",
                "archiving contents of directory at {:?}",
                self.path
            );
            edo::util::archive::pack_dir(writer.clone(), &self.path)
                .await
                .context(error::ArchiveSnafu)?;
            (MediaType::Tar(Compression::None), self.out.clone())
        };
        writer.flush().await.context(error::ReadFileSnafu)?;
        // The id was hashed before the bytes were read; re-hash so an edit
        // made while reading is never saved under the pre-edit id.
        let after = self.get_unique_id().await?;
        ensure!(
            after == id,
            error::ChangedSnafu {
                path: self.path.clone()
            }
        );
        // Save the layer
        let layer = storage
            .safe_finish_layer(
                &writer,
                &LayerOptions::builder().media_type(media_type).build(),
            )
            .await?;
        // Record the staging hint at the artifact level keyed by the layer
        // digest (matches `Catalog::blob_counts` and `LayerDigest::digest()`).
        if let Some(hint) = path_hint {
            artifact
                .config_mut()
                .path_hints_mut()
                .insert(layer.digest().clone(), hint);
        }
        artifact.layers_mut().push(layer);
        // Save the artifact
        storage.safe_save(&artifact).await?;
        Ok(artifact)
    }
}

pub mod error {
    use edo::{context::error::ContextError, source::SourceError};
    use snafu::Snafu;

    #[derive(Snafu, Debug)]
    #[snafu(visibility(pub))]
    pub enum Error {
        #[snafu(display("failed to resolve path into absolute path: {source}"))]
        Absolute { source: std::io::Error },
        #[snafu(display("failed to archive git repository: {source}"))]
        Archive { source: std::io::Error },
        #[snafu(display("local source at {} changed while it was being read", path.display()))]
        Changed { path: std::path::PathBuf },
        #[snafu(display("failed to calculate merkle hash of directory: {source}"))]
        Merkle {
            source: merkle_hash::error::IndexingError,
        },
        #[snafu(transparent)]
        Project {
            #[snafu(source(from(edo::context::ContextError, Box::new)))]
            source: Box<edo::context::ContextError>,
        },
        #[snafu(display("failed to read a file: {source}"))]
        ReadFile { source: std::io::Error },
    }

    impl From<Error> for SourceError {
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
