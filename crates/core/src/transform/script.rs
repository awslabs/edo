use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use handlebars::Handlebars;
use indexmap::IndexMap;
use ocilot::models::Platform;
use snafu::{OptionExt, ResultExt, ensure};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use edo::{
    context::{Addr, Context, Element, FromElement, Handle, Log},
    environment::{
        Attachment, DEFAULT_SECRET_DIR, DEFAULT_SECRET_MODE, Environment, Mount, Secret,
        SecretSource, Vfs,
    },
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
    /// Secrets made available read-only inside the environment.
    #[serde(default)]
    secrets: Vec<ScriptSecret>,
}

/// One `secrets` entry. Exactly one of `file` (a host file, mounted
/// directly) or `env` (an environment variable of the edo process) supplies
/// the value, read only when the transform attaches its environment. The
/// id, fingerprint, target and (`env` only) mode feed the unique id; the
/// value never does.
#[derive(serde::Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ScriptSecret {
    id: String,
    /// Non-secret identity of the value, e.g. a certificate SHA-256.
    fingerprint: String,
    /// Host file; a relative path resolves against the project directory.
    file: Option<PathBuf>,
    /// Name of an environment variable of the edo process.
    env: Option<String>,
    /// Target path; default `/run/secrets/<id>`.
    target: Option<PathBuf>,
    /// File mode for `env` secrets; default `0o400`. Rejected for `file`
    /// secrets, which keep their host mode.
    mode: Option<u32>,
}

impl ScriptSecret {
    /// Checks the entry without reading its value, resolves a relative
    /// `file` against `project_dir`, and keeps an `env` variable out of every
    /// child process edo starts.
    fn prepare(&mut self, project_dir: &Path) -> Result<(), error::Error> {
        let id = self.id.as_str();
        let fail = |reason| error::SecretConfigSnafu { id, reason }.fail();
        match (&mut self.file, &self.env) {
            (Some(file), None) => {
                if self.mode.is_some() {
                    return fail(
                        "`mode` only applies to `env` secrets; a `file` secret keeps its host mode",
                    );
                }
                if file.is_relative() {
                    *file = project_dir.join(&*file);
                }
            }
            (None, Some(var)) => edo::util::scrub_env(var),
            _ => return fail("exactly one of `file` or `env` is required"),
        }
        let shape = Secret::new(id, SecretSource::File(PathBuf::new()), "");
        if shape.validate().is_err() {
            return fail("id must match [A-Za-z0-9._-]+");
        }
        Ok(())
    }

    fn target(&self) -> PathBuf {
        self.target
            .clone()
            .unwrap_or_else(|| Path::new(DEFAULT_SECRET_DIR).join(&self.id))
    }

    /// The mode the secret gets inside the environment, if edo sets it.
    fn mode(&self) -> Option<u32> {
        self.env
            .is_some()
            .then(|| self.mode.unwrap_or(DEFAULT_SECRET_MODE))
    }

    /// Reads the secret value. Errors name the id only.
    fn resolve(&self) -> Result<Secret, error::Error> {
        let id = self.id.as_str();
        let source = match (&self.file, &self.env) {
            (Some(file), _) => {
                ensure!(
                    file.is_file(),
                    error::SecretConfigSnafu {
                        id,
                        reason: "file does not exist",
                    }
                );
                SecretSource::File(file.clone())
            }
            (None, Some(var)) => {
                let value = std::env::var_os(var).context(error::SecretConfigSnafu {
                    id,
                    reason: "environment variable is not set",
                })?;
                SecretSource::Bytes(Zeroizing::new(value.into_vec()))
            }
            (None, None) => unreachable!("checked by ScriptSecret::prepare"),
        };
        Ok(Secret {
            id: self.id.clone(),
            source,
            target: Some(self.target()),
            mode: self.mode().unwrap_or(DEFAULT_SECRET_MODE),
            fingerprint: self.fingerprint.clone(),
        })
    }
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

/// Feeds what a build sees of `secrets` into `hash`: identity, target and
/// mode, never bytes or host paths.
fn update_secrets(hash: &mut DigestBuilder, secrets: &[ScriptSecret]) {
    let mut inputs: Vec<_> = secrets
        .iter()
        .map(|secret| {
            (
                format!("{}:{}", secret.id, secret.fingerprint),
                secret.target(),
                secret.mode(),
            )
        })
        .collect();
    inputs.sort();
    for (identity, target, mode) in inputs {
        hash.update(b"\0secret:");
        update_framed(hash, identity.as_bytes());
        update_framed(hash, target.as_os_str().as_encoded_bytes());
        if let Some(mode) = mode {
            hash.update(mode.to_le_bytes());
        }
    }
}

/// Rejects `{{secrets...}}` references in `commands` that don't name a
/// declared secret. Templates are not strict, so a typo would otherwise
/// render as an empty string and silently drop, say, a signing key
/// argument. Only path expressions are checked; a template that fails to
/// parse is left for rendering to report.
fn check_secret_references(
    commands: &[String],
    secrets: &[ScriptSecret],
) -> Result<(), error::Error> {
    use handlebars::template::{Parameter, TemplateElement};
    use handlebars::{Path as HbPath, PathSeg, Template};

    /// `output` is set for a value that is rendered, where the bare map is
    /// meaningless; helpers such as `each` take the map itself.
    fn check(
        raw: &str,
        names: &[&str],
        output: bool,
        secrets: &[ScriptSecret],
    ) -> Result<(), error::Error> {
        let declared = |id: &str| secrets.iter().any(|secret| secret.id == id);
        let fail = |reason: String| {
            error::SecretReferenceSnafu {
                reference: raw.to_string(),
                reason,
            }
            .fail()
        };
        match names {
            ["secret", _, ..] => fail("did you mean `secrets.<id>`?".into()),
            ["secrets"] if output => fail("name a secret: `{{secrets.<id>}}`".into()),
            ["secrets"] => Ok(()),
            ["secrets", id] if declared(id) => Ok(()),
            ["secrets", rest @ ..] => {
                let joined = rest.join(".");
                if declared(&joined) {
                    return fail(format!(
                        "ids containing `.` need brackets: `{{{{secrets.[{joined}]}}}}`"
                    ));
                }
                if declared(rest[0]) {
                    return fail(format!(
                        "`{{{{secrets.{}}}}}` is a path and has no fields",
                        rest[0]
                    ));
                }
                let mut ids: Vec<&str> = secrets.iter().map(|secret| secret.id.as_str()).collect();
                ids.sort();
                fail(format!(
                    "no secret {:?} is declared; declared: [{}] (write ids containing `.` as `secrets.[<id>]`)",
                    rest[0],
                    ids.join(", ")
                ))
            }
            _ => Ok(()),
        }
    }

    fn param(p: &Parameter, output: bool, secrets: &[ScriptSecret]) -> Result<(), error::Error> {
        match p {
            Parameter::Name(name) => check(name, &[name.as_str()], output, secrets),
            Parameter::Path(HbPath::Relative((segs, raw))) => {
                // `../` and `@root` prefixes still reach the root context.
                let names: Vec<&str> = segs
                    .iter()
                    .filter_map(|seg| match seg {
                        PathSeg::Named(name) => Some(name.as_str()),
                        _ => None,
                    })
                    .collect();
                check(raw, &names, output, secrets)
            }
            Parameter::Subexpression(sub) => element(&sub.element, secrets),
            _ => Ok(()),
        }
    }

    fn template(t: &Template, secrets: &[ScriptSecret]) -> Result<(), error::Error> {
        t.elements.iter().try_for_each(|e| element(e, secrets))
    }

    fn element(e: &TemplateElement, secrets: &[ScriptSecret]) -> Result<(), error::Error> {
        let (name, params, hash, blocks) = match e {
            TemplateElement::Expression(h) | TemplateElement::HtmlExpression(h) => {
                (&h.name, &h.params, &h.hash, [None, None])
            }
            TemplateElement::HelperBlock(h) => (
                &h.name,
                &h.params,
                &h.hash,
                [h.template.as_ref(), h.inverse.as_ref()],
            ),
            TemplateElement::DecoratorExpression(d)
            | TemplateElement::DecoratorBlock(d)
            | TemplateElement::PartialExpression(d)
            | TemplateElement::PartialBlock(d) => {
                (&d.name, &d.params, &d.hash, [d.template.as_ref(), None])
            }
            _ => return Ok(()),
        };
        let output = params.is_empty()
            && hash.is_empty()
            && matches!(
                e,
                TemplateElement::Expression(_) | TemplateElement::HtmlExpression(_)
            );
        param(name, output, secrets)?;
        params.iter().try_for_each(|p| param(p, false, secrets))?;
        hash.values().try_for_each(|p| param(p, false, secrets))?;
        blocks
            .into_iter()
            .flatten()
            .try_for_each(|t| template(t, secrets))
    }

    match Template::compile(&commands.join("\n")) {
        Ok(compiled) => template(&compiled, secrets),
        Err(_) => Ok(()),
    }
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
        for secret in options.secrets.iter_mut() {
            secret.prepare(ctx.project_dir())?;
        }
        check_secret_references(&options.commands, &options.secrets)?;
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
        update_secrets(&mut hash, &self.options.secrets);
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
        let mounts = self.options.mounts.iter().map(|mount| {
            Attachment::Mount(Mount {
                source: mount.source.clone(),
                target: mount.target.clone(),
            })
        });
        let mut attachments: Vec<Attachment> = mounts.collect();
        for secret in &self.options.secrets {
            attachments.push(Attachment::Secret(secret.resolve()?));
        }
        Ok(attachments)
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
            let mut args = serde_json::Map::new();
            for (key, value) in [
                ("build-root", build_root.path().to_str().unwrap()),
                ("install-root", install_root.path().to_str().unwrap()),
                ("arch", arch),
            ] {
                args.insert(key.into(), value.into());
            }

            for (key, value) in ctx.args() {
                if key == "arch" {
                    continue;
                }
                args.insert(key.clone(), value.clone().into());
            }

            // `{{secrets.<id>}}` is where the secret is readable: its target
            // in a container, the host file in a local environment.
            let mut secrets = serde_json::Map::new();
            for secret in &self.options.secrets {
                let path = env.expand(&secret.target()).await?;
                let path = path.to_str().context(error::ScriptPathSnafu)?;
                secrets.insert(secret.id.clone(), path.into());
            }
            args.insert("secrets".into(), secrets.into());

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
        #[snafu(display("invalid secret {id:?}: {reason}"))]
        SecretConfig { id: String, reason: &'static str },
        #[snafu(display("invalid secret reference {reference:?} in commands: {reason}"))]
        SecretReference { reference: String, reason: String },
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

    fn script_secret(toml: &str) -> ScriptSecret {
        toml::from_str(toml).unwrap()
    }

    fn secrets_digest(secrets: &[ScriptSecret]) -> Vec<u8> {
        let mut hash = Digest::blake3();
        update_secrets(&mut hash, secrets);
        hash.build().hash().to_vec()
    }

    #[test]
    fn secret_target_and_mode_feed_the_id() {
        let base = r#"id = "k"
fingerprint = "fp"
env = "EDO_SCRIPT_TEST_SECRET"
"#;
        let digest = |extra: &str| secrets_digest(&[script_secret(&format!("{base}{extra}"))]);
        let default = digest("");
        assert_eq!(
            default,
            digest("target = \"/run/secrets/k\"\nmode = 0o400\n")
        );
        assert_ne!(default, digest("target = \"/etc/pki/k\"\n"));
        assert_ne!(default, digest("mode = 0o444\n"));
        let rotated = secrets_digest(&[script_secret(&base.replace("\"fp\"", "\"fp-2\""))]);
        assert_ne!(default, rotated);
    }

    #[test]
    fn secret_entries_are_checked_without_reading_the_value() {
        let dir = Path::new("/project");
        let mut env =
            script_secret("id = \"k\"\nfingerprint = \"fp\"\nenv = \"EDO_SCRIPT_TEST_UNSET\"\n");
        env.prepare(dir).unwrap();
        assert!(matches!(
            env.resolve(),
            Err(error::Error::SecretConfig { reason, .. }) if reason.contains("not set")
        ));

        let mut file = script_secret("id = \"k\"\nfingerprint = \"fp\"\nfile = \"key.pem\"\n");
        file.prepare(dir).unwrap();
        assert_eq!(file.file.as_deref(), Some(Path::new("/project/key.pem")));
        assert_eq!(file.mode(), None);

        for (toml, reason) in [
            ("file = \"key.pem\"\nmode = 0o444\n", "`mode` only applies"),
            ("file = \"a\"\nenv = \"B\"\n", "exactly one"),
            ("", "exactly one"),
        ] {
            let mut secret = script_secret(&format!("id = \"k\"\nfingerprint = \"fp\"\n{toml}"));
            let err = secret.prepare(dir).unwrap_err();
            assert!(
                matches!(&err, error::Error::SecretConfig { reason: r, .. } if r.contains(reason)),
                "{toml:?}: {err}"
            );
        }
        let mut bad_id = script_secret("id = \"a/b\"\nfingerprint = \"fp\"\nenv = \"X\"\n");
        assert!(bad_id.prepare(dir).is_err());
    }

    #[test]
    fn secret_references_must_name_declared_secrets() {
        let secrets = [
            script_secret("id = \"k\"\nfingerprint = \"fp\"\nenv = \"X\"\n"),
            script_secret("id = \"module-signing-key.pem\"\nfingerprint = \"fp\"\nenv = \"Y\"\n"),
        ];
        let check = |command: &str| check_secret_references(&[command.to_string()], &secrets);
        for ok in [
            "sign --key {{secrets.k}} {{install-root}} {{unset-arg}}",
            "sign --key {{secrets.[module-signing-key.pem]}}",
            "{{#if secrets.k}}cat {{secrets.k}}{{/if}}",
            "{{#each list}}{{../secrets.k}}{{/each}}",
            "{{#each secrets}}{{@key}}={{this}} {{/each}}",
            "unbalanced {{#if",
        ] {
            assert!(check(ok).is_ok(), "{ok}: {:?}", check(ok));
        }
        for (bad, hint) in [
            (
                "sign --key {{secrets.module-signing-key.pem}}",
                "need brackets",
            ),
            ("cat {{secrets.kye}}", "no secret \"kye\""),
            ("cat {{secret.k}}", "did you mean"),
            ("cat {{secrets}}", "name a secret"),
            ("cat {{secrets.k.pem}}", "has no fields"),
            ("{{#if true}}{{secrets.kye}}{{/if}}", "no secret"),
            ("{{#if true}}{{else}}{{secrets.kye}}{{/if}}", "no secret"),
            ("{{concat (lookup secrets.kye) x}}", "no secret"),
        ] {
            let err = check(bad).expect_err(bad);
            assert!(
                matches!(&err, error::Error::SecretReference { reason, .. } if reason.contains(hint)),
                "{bad}: {err}"
            );
        }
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
