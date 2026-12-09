use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use handlebars::Handlebars;
use indexmap::IndexMap;
use ocilot::models::Platform;
use snafu::{ResultExt, ensure};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use edo::{
    context::{Addr, Context, Element, FromElement, Handle, Log},
    environment::{Attachment, Environment, Mount, Vfs},
    source::Source,
    storage::{
        Artifact, ArtifactStageOptions, Compression, Config, Digest, DigestBuilder, Id,
        LayerOptions, MediaType,
    },
    transform::{TransformError, TransformImpl, TransformResult, TransformStatus},
};

#[derive(serde::Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ScriptOptions {
    arch: Option<String>,
    #[serde(default)]
    depends: Vec<Addr>,
    commands: Vec<String>,
    #[serde(default = "default_interpreter")]
    interpreter: String,
    artifact: Option<PathBuf>,
    /// Run the script through [`Vfs::command_privileged`] (as root in
    /// container environments that map unprivileged commands to the host
    /// user).
    #[serde(default)]
    privileged: bool,
    /// Host paths mounted read-only into the environment.
    #[serde(default)]
    mounts: Vec<ScriptMount>,
}

/// One `mounts` entry: a host `source` mounted read-only at `target`.
///
/// A relative `source` resolves against the project directory.
#[derive(serde::Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ScriptMount {
    source: PathBuf,
    target: PathBuf,
    /// Hashed into the unique id instead of the content of `source`.
    #[serde(default)]
    fingerprint: Option<String>,
}

const READ_CHUNK: usize = 1024 * 1024;

fn read(path: &Path) -> error::MountReadSnafu<&Path> {
    error::MountReadSnafu { path }
}

fn update_framed(hash: &mut DigestBuilder, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes())
        .update(bytes);
}

/// Digest of `source` as the container sees it; symlinks below the root are hashed, not followed.
async fn mount_digest(source: &Path, cancel: &CancellationToken) -> Result<Vec<u8>, error::Error> {
    let mut hash = Digest::blake3();
    let root = tokio::fs::metadata(source).await.context(read(source))?;
    let mut pending = vec![(PathBuf::new(), root)];
    let mut buf = vec![0; READ_CHUNK];
    while let Some((relative, meta)) = pending.pop() {
        ensure!(!cancel.is_cancelled(), error::MountCancelledSnafu);
        // `join("")` appends a slash, which breaks a file root.
        let path = if relative.as_os_str().is_empty() {
            source.to_path_buf()
        } else {
            source.join(&relative)
        };
        update_framed(&mut hash, relative.as_os_str().as_encoded_bytes());
        let kind = meta.file_type();
        if kind.is_symlink() {
            let target = tokio::fs::read_link(&path).await.context(read(&path))?;
            hash.update(b"l");
            update_framed(&mut hash, target.as_os_str().as_encoded_bytes());
        } else if kind.is_file() {
            let executable = meta.permissions().mode() & 0o111 != 0;
            hash.update(if executable { b"x" } else { b"f" });
            let mut file = tokio::fs::File::open(&path).await.context(read(&path))?;
            let mut content = Digest::blake3();
            loop {
                ensure!(!cancel.is_cancelled(), error::MountCancelledSnafu);
                let n = file.read(&mut buf).await.context(read(&path))?;
                if n == 0 {
                    break;
                }
                content.update(&buf[..n]);
            }
            hash.update(content.build().hash());
        } else if kind.is_dir() {
            hash.update(b"d");
            let mut dir = tokio::fs::read_dir(&path).await.context(read(&path))?;
            let mut children = Vec::new();
            while let Some(entry) = dir.next_entry().await.context(read(&path))? {
                let meta = tokio::fs::symlink_metadata(entry.path())
                    .await
                    .context(read(&entry.path()))?;
                children.push((relative.join(entry.file_name()), meta));
            }
            // Reversed so `pop` visits names in order.
            children.sort_by(|a, b| b.0.cmp(&a.0));
            pending.extend(children);
        } else {
            return error::MountFileTypeSnafu { path }.fail();
        }
    }
    Ok(hash.build().hash().to_vec())
}

fn default_interpreter() -> String {
    "bash".to_string()
}

/// A transform that executes shell commands in a build environment to produce an artifact.
pub struct ScriptTransform {
    pub addr: Addr,
    pub environment: Addr,
    pub sources: IndexMap<String, Vec<Source>>,
    pub options: ScriptOptions,
}

#[async_trait]
impl FromElement for ScriptTransform {
    type Error = error::Error;

    async fn new(element: &Element, ctx: &Context) -> Result<Self, error::Error> {
        let mut options: ScriptOptions = element.get()?;
        options.arch = ctx.args().get("arch").cloned().or(options.arch);
        options.depends = options
            .depends
            .iter()
            .map(|addr| element.namespace.join(addr))
            .collect();
        for mount in options.mounts.iter_mut() {
            if mount.source.is_relative() {
                mount.source = ctx.project_dir().join(&mount.source);
            }
        }
        let environment = element
            .environment
            .clone()
            .unwrap_or(Addr::parse("//default").unwrap());
        let mut sources = IndexMap::new();
        for (scope, source_list) in element
            .source
            .as_ref()
            .and_then(|x| x.get_resolved())
            .cloned()
            .unwrap_or_default()
        {
            let mut entries = Vec::new();
            for source in source_list.iter() {
                entries.push(ctx.add_source(source).await?);
            }
            sources.insert(scope.clone(), entries);
        }
        Ok(Self {
            addr: element.addr.clone(),
            environment,
            sources,
            options,
        })
    }
}

impl ScriptTransform {
    async fn mount_digests(&self, ctx: &Handle) -> TransformResult<Vec<(PathBuf, Vec<u8>)>> {
        let cancel = ctx.cancellation();
        let mut digests = Vec::with_capacity(self.options.mounts.len());
        for mount in &self.options.mounts {
            let mut hash = Digest::blake3();
            match mount.fingerprint.as_deref() {
                Some(fingerprint) => {
                    hash.update(b"fingerprint");
                    update_framed(&mut hash, fingerprint.as_bytes());
                }
                None => {
                    hash.update(b"content");
                    hash.update(mount_digest(&mount.source, &cancel).await?);
                }
            }
            digests.push((mount.target.clone(), hash.build().hash().to_vec()));
        }
        digests.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(digests)
    }

    async fn compute_id(&self, ctx: &Handle, mounts: &[(PathBuf, Vec<u8>)]) -> TransformResult<Id> {
        // Digest will be a merkle hash of:
        // all sources digest + script contents
        let mut hash = Digest::builder();
        let mut depends = self.options.depends.clone();
        depends.sort();
        for depend in depends.iter() {
            let id = ctx.unique_id_of(depend).await?;
            hash.update(id.digest().hash());
        }
        for source_list in self.sources.values() {
            for source in source_list {
                let source_id = source.cached_unique_id(ctx).await?;
                hash.update(source_id.digest().hash());
            }
        }
        let script = self.options.commands.join("\n");
        hash.update(script.as_bytes());
        if self.options.privileged {
            hash.update(b"privileged");
        }
        // Hash mount content rather than host source paths so ids stay portable.
        for (target, digest) in mounts {
            hash.update(b"\0mount:");
            hash.update(target.as_os_str().as_encoded_bytes());
            hash.update(b"\0");
            hash.update(digest);
        }
        let id = Id::builder()
            .name(self.addr.to_id())
            .digest(hash.build())
            .maybe_arch(self.options.arch.clone())
            .build();
        trace!(subsystem = "transform", component = "script", id = %id, "calculated id");
        Ok(id)
    }
}

#[async_trait]
impl TransformImpl for ScriptTransform {
    async fn environment(&self) -> TransformResult<Addr> {
        Ok(self.environment.clone())
    }

    async fn get_unique_id(&self, ctx: &Handle) -> TransformResult<Id> {
        let mounts = self.mount_digests(ctx).await?;
        self.compute_id(ctx, &mounts).await
    }

    async fn depends(&self) -> TransformResult<Vec<Addr>> {
        Ok(self.options.depends.clone())
    }

    async fn attachments(&self, _ctx: &Handle) -> TransformResult<Vec<Attachment>> {
        Ok(self
            .options
            .mounts
            .iter()
            .map(|mount| {
                Attachment::Mount(Mount {
                    source: mount.source.clone(),
                    target: mount.target.clone(),
                })
            })
            .collect())
    }

    /// Short-circuits prepare when every input source is already present
    /// in the local cache. Script transforms only fetch sources during
    /// prepare, so once the bytes are on disk there's nothing to do.
    async fn needs_prepare(&self, ctx: &Handle) -> TransformResult<bool> {
        for source_list in self.sources.values() {
            for source in source_list {
                if !source.is_cached(ctx).await? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    async fn prepare(&self, log: &Log, ctx: &Handle) -> TransformResult<()> {
        // We should fetch all our sources
        for source_list in self.sources.values() {
            for source in source_list {
                source.cache_in(log, ctx).await?;
            }
        }
        Ok(())
    }

    async fn stage(&self, _log: &Log, ctx: &Handle, env: &Environment) -> TransformResult<()> {
        // First we want to create our build-root and install-roots
        let build_root = Path::new("build-root");
        env.create_dir(build_root).await?;
        env.create_dir(Path::new("install-root")).await?;

        // Stage all dependencies into the build-root
        for dep in self.depends().await? {
            let id = ctx.unique_id_of(&dep).await?;
            trace!(
                subsystem = "transform",
                component = "script",
                op = "stage",
                addr = %dep,
                id = %id,
                "staging dependency"
            );
            // Use Environment::stage so decompression, archive vs file
            // dispatch, and path_hint placement are handled uniformly
            // (matching how sources are staged below).
            env.stage(
                ctx,
                ArtifactStageOptions::builder()
                    .id(id)
                    .path(build_root)
                    .build(),
            )
            .await?;
        }

        // Stage all sources in our build-root
        for source_list in self.sources.values() {
            for source in source_list {
                let id = source.cached_unique_id(ctx).await?;
                trace!(
                    subsystem = "transform",
                    component = "script",
                    op = "stage",
                    id = %id,
                    "staging source"
                );
                env.stage(
                    ctx,
                    ArtifactStageOptions::builder()
                        .id(id)
                        .path(build_root)
                        .build(),
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn transform(&self, log: &Log, ctx: &Handle, env: &Environment) -> TransformStatus {
        match async move {
            // Run the script in our environment
            let id = ctx.unique_id_of(&self.addr).await?;
            // Handlebars defaults to HTML-escaping interpolated values
            // (`&` → `&amp;`, `<` → `&lt;`, etc.) which corrupts shell
            // commands — e.g. `--arg url='https://h?a=1&b=2'` would render
            // with the ampersand escaped into the generated script. The
            // script template is producing shell, not HTML, so swap in
            // `no_escape` to render values verbatim.
            let mut handlebars = Handlebars::new();
            handlebars.register_escape_fn(handlebars::no_escape);
            let vfs = Vfs::new(&id, env, log).await?;

            let mut script = vec![format!("#!/usr/bin/env {}", self.options.interpreter)];
            let build_root = vfs.create_dir("build-root").await?;
            let install_root = vfs.create_dir("install-root").await?;
            let mut commands = self.options.commands.clone();

            script.append(&mut commands);

            let arch = if let Some(arch) = self.options.arch.as_ref() {
                arch.as_str()
            } else {
                std::env::consts::ARCH
            };
            let mut args = HashMap::from([
                ("build-root", build_root.path().to_str().unwrap()),
                ("install-root", install_root.path().to_str().unwrap()),
                ("arch", arch),
            ]);

            for (key, value) in ctx.args() {
                if key == "arch" {
                    continue;
                }
                args.insert(key, value);
            }

            let script_string = script.join("\n");
            let resolved_script = handlebars
                .render_template(&script_string, &args)
                .context(error::RenderSnafu)?;

            // Write the script into the vfs
            let script = vfs.entry("script.sh").await;
            vfs.write(script.path(), resolved_script.as_bytes()).await?;
            // Make it executable
            vfs.command("chmod", "chmod", &["+x", AsRef::<str>::as_ref(&script)])
                .await?;
            // Run the script via the configured interpreter so the script
            // path resolves regardless of whether `.` is in PATH.
            let script_args = [AsRef::<str>::as_ref(&script)];
            if self.options.privileged {
                build_root
                    .command_privileged("script", &self.options.interpreter, &script_args)
                    .await?;
            } else {
                build_root
                    .command("script", &self.options.interpreter, &script_args)
                    .await?;
            }

            // Never cache output under an id hashed before a mount edit.
            if !self.options.mounts.is_empty() {
                let after = self
                    .compute_id(ctx, &self.mount_digests(ctx).await?)
                    .await?;
                ensure!(after == id, error::MountChangedSnafu);
            }

            // The result of a script transform is everything put in the install-root
            let mut artifact = Artifact::builder()
                .config(Config::builder().id(id.clone()).build())
                .media_type(MediaType::Manifest)
                .build();

            // Open a layer to store the result in
            let writer = ctx.storage().safe_start_layer().await?;
            let mut apath = PathBuf::from("install-root");
            if let Some(path) = self.options.artifact.as_ref() {
                apath = apath.join(path);
            }
            env.read_stream(apath.as_path(), writer.clone()).await?;
            artifact.layers_mut().push(
                ctx.storage()
                    .safe_finish_layer(
                        &writer,
                        &LayerOptions::builder()
                            .media_type(MediaType::Tar(Compression::None))
                            .platform(
                                Platform::builder()
                                    .os(std::env::consts::OS)
                                    .architecture(
                                        self.options
                                            .arch
                                            .clone()
                                            .unwrap_or(std::env::consts::ARCH.to_string()),
                                    )
                                    .build(),
                            )
                            .build(),
                    )
                    .await?,
            );
            ctx.storage().safe_save(&artifact).await?;
            Ok::<Artifact, TransformError>(artifact)
        }
        .await
        {
            Ok(artifact) => TransformStatus::Success(artifact),
            // We always assume a script transform is retryable. Move the
            // owned `TransformError` into the status so the snafu source
            // chain is preserved (don't stringify via `e.to_string()`).
            Err(e) => TransformStatus::Retryable(Some(log.path()), e),
        }
    }

    fn can_shell(&self) -> bool {
        true
    }

    fn shell(&self, env: &Environment) -> TransformResult<()> {
        env.shell(Path::new("build-root"))?;
        Ok(())
    }
}

pub mod error {
    use snafu::Snafu;

    use edo::{
        context::{Addr, ContextError},
        transform::TransformError,
    };

    #[derive(Snafu, Debug)]
    #[snafu(visibility(pub))]
    pub enum Error {
        #[snafu(transparent)]
        Context {
            #[snafu(source(from(ContextError, Box::new)))]
            source: Box<ContextError>,
        },
        #[snafu(display(
            "a mount source changed while the script ran; rerun to rebuild from the new content"
        ))]
        MountChanged,
        #[snafu(display("mount hashing was cancelled"))]
        MountCancelled,
        #[snafu(display(
            "mount source {} is not a regular file, directory, or symlink",
            path.display()
        ))]
        MountFileType { path: std::path::PathBuf },
        #[snafu(display("failed to read mount source {}: {source}", path.display()))]
        MountRead {
            path: std::path::PathBuf,
            source: std::io::Error,
        },
        #[snafu(display("could not find dependent transform with address {addr}"))]
        NotFound { addr: Addr },
        #[snafu(display("failed to render handlebars template for script: {source}"))]
        Render { source: handlebars::RenderError },
        #[snafu(display("script path is not valid utf-8"))]
        ScriptPath,
    }

    impl From<Error> for TransformError {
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
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    use super::*;

    async fn digest(path: &Path) -> Result<Vec<u8>, error::Error> {
        mount_digest(path, &CancellationToken::new()).await
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[tokio::test]
    async fn symlink_loop_is_hashed_without_following() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("lib")).unwrap();
        symlink("..", dir.path().join("lib/x")).unwrap();
        let first = digest(dir.path()).await.unwrap();
        assert_eq!(first, digest(dir.path()).await.unwrap());

        fs::remove_file(dir.path().join("lib/x")).unwrap();
        symlink(".", dir.path().join("lib/x")).unwrap();
        assert_ne!(
            first,
            digest(dir.path()).await.unwrap(),
            "link target text must feed the digest"
        );
    }

    #[tokio::test]
    async fn dangling_symlink_is_hashed() {
        let dir = tempfile::tempdir().unwrap();
        symlink("/only/inside/the/image", dir.path().join("gone")).unwrap();
        digest(dir.path()).await.unwrap();
    }

    #[tokio::test]
    async fn fifo_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let err = digest(dir.path()).await.unwrap_err();
        assert!(matches!(err, error::Error::MountFileType { path } if path == fifo));
    }

    #[tokio::test]
    async fn executable_bit_feeds_digest() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool.sh");
        fs::write(&tool, "#!/bin/sh\n").unwrap();
        set_mode(&tool, 0o755);
        let executable = digest(dir.path()).await.unwrap();
        set_mode(&tool, 0o644);
        let plain = digest(dir.path()).await.unwrap();
        assert_ne!(executable, plain);
        set_mode(&tool, 0o664);
        assert_eq!(plain, digest(dir.path()).await.unwrap());
    }

    #[tokio::test]
    async fn entry_types_are_distinguished() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        fs::write(a.path().join("e"), "").unwrap();
        fs::create_dir(b.path().join("e")).unwrap();
        assert_ne!(
            digest(a.path()).await.unwrap(),
            digest(b.path()).await.unwrap()
        );

        let c = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        fs::write(c.path().join("data"), "same").unwrap();
        fs::write(c.path().join("f"), "same").unwrap();
        fs::write(d.path().join("data"), "same").unwrap();
        symlink("data", d.path().join("f")).unwrap();
        assert_ne!(
            digest(c.path()).await.unwrap(),
            digest(d.path()).await.unwrap()
        );
    }

    #[tokio::test]
    async fn content_and_names_feed_digest() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "one").unwrap();
        let before = digest(dir.path()).await.unwrap();
        fs::write(dir.path().join("a"), "two").unwrap();
        let edited = digest(dir.path()).await.unwrap();
        assert_ne!(before, edited);
        fs::rename(dir.path().join("a"), dir.path().join("b")).unwrap();
        assert_ne!(edited, digest(dir.path()).await.unwrap());
    }

    #[tokio::test]
    async fn file_root_is_hashed() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool.sh");
        fs::write(&tool, "#!/bin/sh\n").unwrap();
        let file = digest(&tool).await.unwrap();
        fs::write(&tool, "#!/bin/bash\n").unwrap();
        assert_ne!(file, digest(&tool).await.unwrap());
    }

    #[tokio::test]
    async fn cancelled_walk_stops() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "one").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = mount_digest(dir.path(), &cancel).await.unwrap_err();
        assert!(matches!(err, error::Error::MountCancelled));
    }
}
