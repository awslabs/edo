//! Environment subsystem.
//!
//! Defines where transforms execute. An [`Environment`] provides sandboxing,
//! filesystem operations, and command execution; a [`Farm`] creates fresh
//! environments on demand for the scheduler. [`Command`] captures a deferred
//! script (interpreter + handlebars-templated commands + variables) that is
//! later dispatched to an [`Environment`] via [`Environment::run`].
//!
//! All fallible operations return [`EnvResult`], with failures modelled by
//! [`EnvironmentError`] in [`error`].

use arc_handle::arc_handle;
use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use std::path::{Component, Path, PathBuf};

use crate::{
    context::{Handle, Log},
    storage::{ArtifactStageOptions, Id, MediaType, Storage},
    util::{Reader, Writer},
};

/// Archive suffixes recognized by [`resolved_stage_subpath`], ordered
/// longest-first so compound suffixes like `.tar.gz` win over their base
/// `.tar` form.
const ARCHIVE_SUFFIXES: &[&str] = &[
    ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz", ".tar", ".tgz", ".tbz2", ".txz",
    ".tzst", ".zip",
];

/// Returns the path the staging hint should resolve to at extract time.
///
/// For archive layers being extracted, strips a single trailing archive
/// suffix (`.tar`, `.tar.gz`, `.tar.bz2`, `.tar.xz`, `.tar.zst`,
/// `.tar.lz`, `.tgz`, `.tbz2`, `.txz`, `.tzst`, `.zip`) from the hint's
/// file-name component so the contents land in a directory named after
/// the logical artifact rather than after the archive file. Any parent
/// directories encoded in the hint are preserved.
///
/// Non-archive media types and degenerate inputs (e.g. a file name that
/// is itself just an archive suffix) are passed through unchanged.
///
/// This function does not mutate persisted artifact state — it is only
/// consulted at staging time, so the on-disk artifact catalog and any
/// existing caches are unaffected.
pub fn resolved_stage_subpath(hint: &Path, media_type: &MediaType) -> PathBuf {
    if !media_type.is_archive() {
        return hint.to_path_buf();
    }
    let Some(file_name) = hint.file_name().and_then(|n| n.to_str()) else {
        return hint.to_path_buf();
    };
    for suffix in ARCHIVE_SUFFIXES {
        if let Some(stripped) = file_name.strip_suffix(suffix) {
            if stripped.is_empty() {
                warn!(
                    subsystem = "environment",
                    component = "stage",
                    hint = %hint.display(),
                    "archive path hint is just a suffix; staging to original hint"
                );
                return hint.to_path_buf();
            }
            return hint.with_file_name(stripped);
        }
    }
    hint.to_path_buf()
}

/// Validate a staging `path_hint` and return it as a relative path safe to
/// join beneath a destination root.
///
/// A hint is untrusted input — it is deserialized from an artifact's config
/// (see [`crate::storage::Config::path_hints`]) which is produced by
/// arbitrary sources and transforms. Naively joining it onto a destination
/// path with [`Path::join`] would let an absolute hint replace the base
/// and `..` components escape it. Both would allow a staged artifact to
/// write outside of `options.path()`, clobbering unrelated files.
///
/// This helper rejects any [`Component::RootDir`], [`Component::Prefix`],
/// or [`Component::ParentDir`] and strips [`Component::CurDir`]. It
/// mirrors the existing `sanitize_zip_path` policy used when extracting
/// archives (`crates/core/src/environment/mod.rs`) so hint-driven writes
/// obey the same containment rule as zip entries.
///
/// A hint of `"."` (or one that reduces to empty after stripping curdir
/// components) is the canonical way to say "stage at the artifact root
/// with no subdirectory" and is returned as an empty [`PathBuf`]. Joining
/// an empty path with [`Path::join`] leaves the base unchanged, which is
/// exactly the desired behaviour.
pub fn sanitize_path_hint(hint: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in hint.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

mod attachment;
pub mod error;
mod farm;
mod helpers;
mod secret;
mod vfs;

pub use attachment::{Attachment, Mount, validate_mounts};
pub use error::EnvironmentError;
pub use farm::*;
pub use helpers::{shell_quote, shell_quote_path};
pub use secret::{
    DEFAULT_SECRET_DIR, DEFAULT_SECRET_MODE, MaterializedSecret, Secret, SecretPolicy,
    SecretSource, SecretStore,
};
pub use vfs::*;

/// Convenience result alias for fallible environment operations.
pub type EnvResult<T> = std::result::Result<T, error::EnvironmentError>;

/// An Environment represents where a transform is executed and generally outside of local environments provide some level of sandboxing
/// and isolation.
#[arc_handle]
#[cfg_attr(test, automock)]
#[async_trait]
pub trait Environment {
    /// Expand the provided path to a canonicalized absolute path inside of an environment
    async fn expand(&self, path: &Path) -> EnvResult<PathBuf>;
    /// Create a directory inside of the environment
    async fn create_dir(&self, path: &Path) -> EnvResult<()>;
    /// Set an environment variable
    async fn set_env(&self, key: &str, value: &str) -> EnvResult<()>;
    /// Get an environment variable
    async fn get_env(&self, key: &str) -> Option<String>;
    /// Setup the environment for execution
    async fn setup(&self, log: &Log, storage: &Storage) -> EnvResult<()>;
    /// Attach host resources before `up()`. The default rejects any non-empty
    /// input with [`EnvironmentError::AttachmentsUnsupported`].
    async fn attach(&self, _log: &Log, attachments: &[Attachment]) -> EnvResult<()> {
        if attachments.is_empty() {
            Ok(())
        } else {
            error::AttachmentsUnsupportedSnafu.fail()
        }
    }
    /// Spin the environment up
    async fn up(&self, log: &Log) -> EnvResult<()>;
    /// Spin the environment down
    async fn down(&self, log: &Log) -> EnvResult<()>;
    /// Cleanup the environment
    async fn clean(&self, log: &Log) -> EnvResult<()>;

    // -- IO Operations --

    async fn write_bytes(&self, path: &Path, buffer: &[u8]) -> EnvResult<()>;
    async fn write_stream(&self, path: &Path, reader: Reader) -> EnvResult<()>;
    async fn unpack_stream(
        &self,
        path: &Path,
        media_type: &MediaType,
        reader: Reader,
    ) -> EnvResult<()>;
    async fn read_bytes(&self, path: &Path) -> EnvResult<Vec<u8>>;
    async fn read_stream(&self, path: &Path, writer: Writer) -> EnvResult<()>;
    async fn execute(&self, log: &Log, id: &Id, path: &Path, command: &str) -> EnvResult<bool>;
    async fn execute_privileged(
        &self,
        log: &Log,
        id: &Id,
        path: &Path,
        command: &str,
    ) -> EnvResult<bool> {
        self.execute(log, id, path, command).await
    }
    /// Open a shell in the environment
    fn shell(&self, path: &Path) -> EnvResult<()>;
}

impl Environment {
    /// Helper that stages an artifact from storage into an environment
    /// using the media_type to determine how
    pub async fn stage(&self, ctx: &Handle, options: ArtifactStageOptions) -> EnvResult<()> {
        let artifact = ctx.storage().safe_open(options.id()).await?;
        for layer in artifact.layers() {
            let mut reader = ctx.storage().safe_read(layer).await?;
            if layer.media_type().is_compressed() && options.decompress() {
                reader = Reader::with_decompression(reader, &layer.media_type().compression());
            }
            let hint = artifact.config().path_hint_for(layer.digest()).cloned();
            // A hint is untrusted input drawn from the artifact config;
            // reject anything that would escape `options.path()` before
            // handing it to the environment. See `sanitize_path_hint`.
            let safe_hint = if !options.ignore_artifact_path()
                && let Some(hint) = hint.as_ref()
            {
                match sanitize_path_hint(hint) {
                    Some(safe) => Some(safe),
                    None => {
                        return error::UnsafePathHintSnafu { hint: hint.clone() }.fail();
                    }
                }
            } else {
                None
            };
            if layer.media_type().is_archive() && options.extract() {
                let path = if let Some(safe) = safe_hint {
                    let resolved = resolved_stage_subpath(&safe, layer.media_type());
                    options.path().join(resolved)
                } else {
                    options.path().to_path_buf()
                };
                self.unpack_stream(&path, layer.media_type(), reader)
                    .await?;
            } else {
                // We assume path is a directory if we are writing a file we need to pick a filename
                // we do this by seeing if a filename has been set
                let mut filepath = options.path().to_path_buf();
                if !options.ignore_artifact_path() {
                    let filename = safe_hint.unwrap_or_else(|| PathBuf::from(layer.digest().hex()));
                    filepath = filepath.join(filename);
                }

                self.write_stream(&filepath, reader).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Compression;

    fn check(hint: &str, media_type: MediaType, expected: &str) {
        let actual = resolved_stage_subpath(Path::new(hint), &media_type);
        assert_eq!(
            actual,
            PathBuf::from(expected),
            "resolved_stage_subpath({hint:?}, {media_type:?}) = {actual:?}, expected {expected:?}"
        );
    }

    #[test]
    fn strips_tar_gz_suffix() {
        check("foo.tar.gz", MediaType::Tar(Compression::Gzip), "foo");
    }

    #[test]
    fn strips_tgz_suffix() {
        check("foo.tgz", MediaType::Tar(Compression::Gzip), "foo");
    }

    #[test]
    fn strips_zip_suffix() {
        check("foo.zip", MediaType::Zip(Compression::None), "foo");
    }

    #[test]
    fn passes_through_non_archive() {
        check("foo.txt", MediaType::File(Compression::None), "foo.txt");
    }

    #[test]
    fn preserves_parent_directories() {
        check(
            "vendor/foo.tar.gz",
            MediaType::Tar(Compression::Gzip),
            "vendor/foo",
        );
    }

    #[test]
    fn strips_only_one_suffix() {
        check(
            "foo.tar.tar.gz",
            MediaType::Tar(Compression::Gzip),
            "foo.tar",
        );
    }

    #[test]
    fn passes_through_degenerate_suffix_only_filename() {
        check(".tar.gz", MediaType::Tar(Compression::Gzip), ".tar.gz");
    }

    #[test]
    fn strips_tar_bz2_suffix() {
        check("foo.tar.bz2", MediaType::Tar(Compression::Bzip2), "foo");
    }

    #[test]
    fn strips_tar_xz_suffix() {
        check("foo.tar.xz", MediaType::Tar(Compression::Xz), "foo");
    }

    #[test]
    fn strips_tar_zst_suffix() {
        check("foo.tar.zst", MediaType::Tar(Compression::Zstd), "foo");
    }

    #[test]
    fn strips_plain_tar_suffix() {
        check("foo.tar", MediaType::Tar(Compression::None), "foo");
    }

    #[test]
    fn passes_through_unknown_suffix_on_archive() {
        // .rar isn't in the table — pass through.
        check("foo.rar", MediaType::Tar(Compression::None), "foo.rar");
    }

    // ── sanitize_path_hint ──────────────────────────────────────────────

    #[test]
    fn sanitize_accepts_plain_relative_path() {
        assert_eq!(
            sanitize_path_hint(Path::new("vendor/foo.tar.gz")),
            Some(PathBuf::from("vendor/foo.tar.gz"))
        );
    }

    #[test]
    fn sanitize_strips_leading_curdir() {
        assert_eq!(
            sanitize_path_hint(Path::new("./vendor/foo")),
            Some(PathBuf::from("vendor/foo"))
        );
    }

    #[test]
    fn sanitize_rejects_absolute_path() {
        assert!(sanitize_path_hint(Path::new("/etc/passwd")).is_none());
    }

    #[test]
    fn sanitize_rejects_parent_dir() {
        assert!(sanitize_path_hint(Path::new("../escape")).is_none());
    }

    #[test]
    fn sanitize_rejects_embedded_parent_dir() {
        // `foo/../../bar` normalises to `../bar` — reject.
        assert!(sanitize_path_hint(Path::new("foo/../../bar")).is_none());
    }

    #[test]
    fn sanitize_treats_dot_as_root_hint() {
        // `"."` is the canonical "stage at artifact root" hint and must
        // be accepted; it collapses to an empty path that joins as a no-op.
        assert_eq!(sanitize_path_hint(Path::new(".")), Some(PathBuf::new()));
        assert_eq!(sanitize_path_hint(Path::new("")), Some(PathBuf::new()));
    }

    /// A file layer without a path hint is staged as `<hex>`, the same name
    /// `edo checkout` gives it.
    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn stage_names_unhinted_file_by_hex_digest() {
        use crate::context::logmgr::test_support::shared_log_manager;
        use crate::context::{Addr, Config, Element, FromElementNoContext};
        use crate::storage::{
            Artifact, Backend, Config as ArtifactConfig, LayerOptions, LocalBackend,
        };
        use std::collections::{BTreeMap, HashMap};
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::TempDir::new().unwrap();
        let mut config = BTreeMap::new();
        config.insert(
            "path".to_string(),
            serde_json::Value::String(dir.path().to_string_lossy().to_string()),
        );
        let element = Element::builder()
            .addr(Addr::parse("//edo-test-cache").unwrap())
            .kind("local")
            .config(config)
            .build();
        let local = LocalBackend::new(&element, &Config::default())
            .await
            .unwrap();
        let storage = Storage::init(&Backend::new(local)).await.unwrap();

        let mut writer = storage.safe_start_layer().await.unwrap();
        writer.write_all(b"payload").await.unwrap();
        writer.shutdown().await.unwrap();
        let layer = storage
            .safe_finish_layer(
                &writer,
                &LayerOptions::builder()
                    .media_type(MediaType::File(Compression::None))
                    .build(),
            )
            .await
            .unwrap();
        let id = Id::builder()
            .name("thing")
            .digest(layer.digest().clone())
            .build();
        let expected = Path::new("/stage").join(layer.digest().hex());
        let artifact = Artifact::builder()
            .media_type(MediaType::Manifest)
            .config(ArtifactConfig::builder().id(id.clone()).build())
            .layers(vec![layer])
            .build();
        storage.safe_save(&artifact).await.unwrap();

        let handle = Handle::new(
            shared_log_manager().await,
            Config::default(),
            storage,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            tokio_util::sync::CancellationToken::new(),
        );
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = written.clone();
        let mut mock = MockEnvironmentImpl::new();
        mock.expect_write_stream().returning(move |path, _| {
            sink.lock().unwrap().push(path.to_path_buf());
            Ok(())
        });
        Environment::new(mock)
            .stage(
                &handle,
                ArtifactStageOptions::builder()
                    .id(id)
                    .path("/stage")
                    .build(),
            )
            .await
            .unwrap();

        assert_eq!(*written.lock().unwrap(), vec![expected]);
    }

    // ── Environment::attach default ─────────────────────────────────────

    /// Minimal environment that relies on every defaulted trait method.
    struct Bare;

    #[async_trait]
    impl EnvironmentImpl for Bare {
        async fn expand(&self, _: &Path) -> EnvResult<PathBuf> {
            unimplemented!()
        }
        async fn create_dir(&self, _: &Path) -> EnvResult<()> {
            unimplemented!()
        }
        async fn set_env(&self, _: &str, _: &str) -> EnvResult<()> {
            unimplemented!()
        }
        async fn get_env(&self, _: &str) -> Option<String> {
            unimplemented!()
        }
        async fn setup(&self, _: &Log, _: &Storage) -> EnvResult<()> {
            unimplemented!()
        }
        async fn up(&self, _: &Log) -> EnvResult<()> {
            unimplemented!()
        }
        async fn down(&self, _: &Log) -> EnvResult<()> {
            unimplemented!()
        }
        async fn clean(&self, _: &Log) -> EnvResult<()> {
            unimplemented!()
        }
        async fn write_bytes(&self, _: &Path, _: &[u8]) -> EnvResult<()> {
            unimplemented!()
        }
        async fn write_stream(&self, _: &Path, _: Reader) -> EnvResult<()> {
            unimplemented!()
        }
        async fn unpack_stream(&self, _: &Path, _: &MediaType, _: Reader) -> EnvResult<()> {
            unimplemented!()
        }
        async fn read_bytes(&self, _: &Path) -> EnvResult<Vec<u8>> {
            unimplemented!()
        }
        async fn read_stream(&self, _: &Path, _: Writer) -> EnvResult<()> {
            unimplemented!()
        }
        async fn execute(&self, _: &Log, _: &Id, _: &Path, _: &str) -> EnvResult<bool> {
            unimplemented!()
        }
        fn shell(&self, _: &Path) -> EnvResult<()> {
            unimplemented!()
        }
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn default_attach_rejects_non_empty_input() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = crate::context::logmgr::test_support::shared_log_manager().await;
        let log = Log::new(&mgr, dir.path().join("attach.log")).unwrap();
        let env = Environment::new(Bare);
        env.attach(&log, &[]).await.unwrap();
        let mount = Attachment::Mount(Mount {
            source: dir.path().to_path_buf(),
            target: PathBuf::from("/opt/x"),
        });
        assert!(matches!(
            env.attach(&log, &[mount]).await,
            Err(EnvironmentError::AttachmentsUnsupported)
        ));
    }
}
