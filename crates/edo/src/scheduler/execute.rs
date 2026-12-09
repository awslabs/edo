//! Interactive transform executor with error recovery.
//!
//! Handles running a single transform, catching failures, and prompting
//! the user with options to view logs, retry, open a shell, or abort.
use dialoguer::{Editor, Select};
use snafu::ResultExt;
use std::fs::read_to_string;

use super::{Result, error};
use crate::{
    context::{Handle, Log},
    environment::Environment,
    storage::{Artifact, Id},
    transform::{Transform, TransformStatus},
};

/// Runs a blocking prompt without pinning a multi-thread runtime worker.
fn run_blocking<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// Executes a transform with interactive error recovery.
///
/// Runs the given transform within the provided environment. On failure,
/// prompts the user with `view log` / `retry` / `shell` / `quit` options
/// via the `dialoguer` crate. The prompt runs under
/// [`LogManager::prompt`](crate::context::LogManager::prompt), which
/// gives it exclusive ownership of the terminal while the remaining
/// transforms keep running.
/// On success, uploads the resulting artifact to the build cache. When the
/// transform declared secrets (`secret_ids`) or a dependency's artifact is
/// marked `built-with-secrets`, the artifact is marked too, so the mark
/// follows secret-derived output through the graph. The taint is decided
/// before the transform runs and registered for `id` with storage, so the
/// artifact is marked when first saved; a taint that cannot be decided
/// counts as tainted. A failure shell announces the mounted secrets.
pub async fn execute(
    log: &Log,
    ctx: &Handle,
    addr: &crate::context::Addr,
    id: &Id,
    transform: &Transform,
    env: &Environment,
    secret_ids: &[String],
) -> Result<Artifact> {
    let tainted = !secret_ids.is_empty() || depends_on_secrets(ctx, transform).await;
    if tainted {
        ctx.storage().mark_built_with_secrets(id);
    }
    #[allow(unused_assignments)]
    let mut result: Result<Artifact> = error::NoRunSnafu {}.fail();
    'transform: loop {
        // Make an attempt
        let attempt_result = transform.transform(log, ctx, env).await;
        match &attempt_result {
            TransformStatus::Success(artifact) => {
                result = Ok(artifact.clone());
                break 'transform;
            }
            TransformStatus::Retryable(log_file, e) | TransformStatus::Failed(log_file, e) => {
                crate::ui_error!(
                    subsystem = "transform",
                    component = "scheduler",
                    op = "execution",
                    id = addr;
                    "transformation failed: {}",
                    e.to_string()
                );

                let mut options: Vec<&'static str> = Vec::new();
                if log_file.is_some() {
                    options.push("view log");
                }
                if matches!(attempt_result, TransformStatus::Retryable(..)) {
                    options.push("retry");
                }
                if transform.can_shell() {
                    options.push("shell");
                }
                options.push("quit");

                // Hand the terminal to the prompt: bar rows are cleared,
                // bar redraws stop and sibling log lines are buffered
                // until `Select` is done, so nothing interleaves onto
                // stderr and nothing else reads the keyboard. Sibling
                // transforms keep running throughout — `block_in_place`
                // releases this tokio worker so their tasks are not
                // starved while we wait on the user.
                let should_quit = run_blocking(|| {
                    ctx.log().prompt(|| {
                        // Only a user stop (quit or Ctrl-C) cancels the session token.
                        if ctx.cancellation().is_cancelled() {
                            return Ok(true);
                        }
                        'prompt: loop {
                            let index = Select::new()
                                .items(options.as_slice())
                                .default(0)
                                .interact()
                                .context(error::InquireSnafu)?;
                            match options[index] {
                                "view log" => {
                                    log.drain_pumps(super::LOG_DRAIN_TIMEOUT);
                                    let log_text = read_to_string(log_file.as_ref().expect(
                                        "log_file is Some when 'view log' option is present",
                                    ))
                                    .context(error::IoSnafu)?;
                                    Editor::new().edit(&log_text).context(error::InquireSnafu)?;
                                    continue 'prompt;
                                }
                                "shell" => {
                                    if !secret_ids.is_empty() {
                                        eprintln!(
                                            "edo: secrets mounted in this shell: {}",
                                            secret_ids.join(", ")
                                        );
                                    }
                                    transform.shell(env)?;
                                    continue 'prompt;
                                }
                                "retry" => {
                                    break 'prompt Ok::<bool, error::SchedulerError>(false);
                                }
                                "quit" => {
                                    ctx.cancellation().cancel();
                                    break 'prompt Ok(true);
                                }
                                _ => break 'prompt Ok(true),
                            }
                        }
                    })
                })?;
                if should_quit {
                    result = error::PassthroughSnafu {
                        message: e.to_string(),
                    }
                    .fail();
                    break 'transform;
                }
                continue 'transform;
            }
        }
    }
    // Upload the result if we have a build cache setup
    match result {
        Ok(mut artifact) => {
            if tainted {
                artifact.config_mut().set_built_with_secrets(true);
                // Saved under `id` it is marked already; mark it otherwise.
                let stored = ctx.storage().safe_open(artifact.config().id()).await;
                if !stored.is_ok_and(|stored| stored.config().built_with_secrets()) {
                    ctx.storage()
                        .mark_built_with_secrets(artifact.config().id());
                    ctx.storage().safe_save(&artifact).await?;
                }
            }
            ctx.storage().upload_build(artifact.config().id()).await?;
            Ok(artifact)
        }
        Err(e) => Err(e),
    }
}

/// Whether any direct dependency's artifact is marked `built-with-secrets`.
/// Dependencies are marked transitively, so direct ones suffice. A
/// dependency without a local artifact was not staged, so it contributed
/// nothing. Fails closed: when a dependency can't be checked, the result
/// counts as built with secrets.
async fn depends_on_secrets(ctx: &Handle, transform: &Transform) -> bool {
    let check = async {
        let storage = ctx.storage();
        for dep in transform.depends().await? {
            let id = ctx.unique_id_of(&dep).await?;
            if storage.has_local(&id).await?
                && storage.safe_open(&id).await?.config().built_with_secrets()
            {
                return Ok(true);
            }
        }
        Result::Ok(false)
    };
    check.await.unwrap_or_else(|e| {
        crate::ui_warn!(
            subsystem = "transform",
            component = "scheduler",
            op = "execution";
            "could not tell whether a dependency was built with secrets, so the result is treated as built with secrets: {e}"
        );
        true
    })
}

#[cfg(test)]
mod tests {
    //! Tests for `execute`.
    //!
    //! Scope: paths that never prompt; `dialoguer` needs a TTY.

    use super::*;
    use crate::context::{Addr, Context, LogVerbosity};
    use crate::environment::{Environment, Farm, MockEnvironmentImpl, MockFarmImpl};
    use crate::storage::{
        Artifact as StorageArtifact, Compression, Config as ArtifactConfig, Digest, Id, MediaType,
    };
    use crate::transform::{MockTransformImpl, Transform, TransformStatus};
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio::sync::OnceCell;

    // ── process-wide context bootstrap (mirrors graph::tests pattern) ───────

    type SharedCtx = (Context, Arc<TempDir>);
    static SHARED: OnceCell<SharedCtx> = OnceCell::const_new();

    async fn try_shared_context() -> Option<Context> {
        if let Some((ctx, _)) = SHARED.get() {
            return Some(ctx.clone());
        }
        let dir = TempDir::new().expect("tempdir");
        match Context::init::<&Path, &Path>(
            Some(dir.path()),
            None,
            HashMap::new(),
            LogVerbosity::Info,
            crate::context::EventLog::Disabled,
        )
        .await
        {
            Ok(ctx) => {
                let _ = SHARED.set((ctx.clone(), Arc::new(dir)));
                Some(SHARED.get().map(|(c, _)| c.clone()).unwrap_or(ctx))
            }
            Err(crate::context::ContextError::Log { .. }) => None,
            Err(e) => panic!("unexpected Context::init error: {e}"),
        }
    }

    fn mini_env() -> Environment {
        let mut m = MockEnvironmentImpl::new();
        m.expect_expand().returning(|p| Ok(p.to_path_buf()));
        m.expect_create_dir().returning(|_| Ok(()));
        m.expect_set_env().returning(|_, _| Ok(()));
        m.expect_get_env().returning(|_| None);
        m.expect_setup().returning(|_, _| Ok(()));
        m.expect_up().returning(|_| Ok(()));
        m.expect_down().returning(|_| Ok(()));
        m.expect_clean().returning(|_| Ok(()));
        m.expect_write_bytes().returning(|_, _| Ok(()));
        m.expect_write_stream().returning(|_, _| Ok(()));
        m.expect_unpack_stream().returning(|_, _, _| Ok(()));
        m.expect_read_bytes().returning(|_| Ok(Vec::new()));
        m.expect_read_stream().returning(|_, _| Ok(()));
        m.expect_execute().returning(|_, _, _, _| Ok(true));
        m.expect_shell().returning(|_| Ok(()));
        Environment::new(m)
    }

    fn mini_farm() -> Farm {
        let mut f = MockFarmImpl::new();
        f.expect_setup().returning(|_, _| Ok(()));
        f.expect_create().returning(|_, _| Ok(mini_env()));
        Farm::new(f)
    }

    fn success_transform(digest: &Digest) -> Transform {
        success_transform_with(digest, Vec::new())
    }

    fn success_transform_with(digest: &Digest, deps: Vec<Addr>) -> Transform {
        let mut t = MockTransformImpl::new();
        t.expect_environment()
            .returning(|| Ok(Addr::parse("//default").unwrap()));
        {
            let d = digest.clone();
            t.expect_get_unique_id().returning(move |_ctx| {
                Ok(Id::builder()
                    .name("exec_mock".to_string())
                    .digest(d.clone())
                    .build())
            });
        }
        t.expect_depends().returning(move || Ok(deps.clone()));
        t.expect_prepare().returning(|_, _| Ok(()));
        t.expect_stage().returning(|_, _, _| Ok(()));
        {
            let d = digest.clone();
            t.expect_transform().returning(move |_, _, _| {
                let id = Id::builder()
                    .name("exec_mock".to_string())
                    .digest(d.clone())
                    .build();
                TransformStatus::Success(
                    StorageArtifact::builder()
                        .media_type(MediaType::File(Compression::None))
                        .config(ArtifactConfig::builder().id(id).build())
                        .build(),
                )
            });
        }
        t.expect_can_shell().return_const(false);
        t.expect_shell().returning(|_| Ok(()));
        Transform::new(t)
    }

    // ── actual test ─────────────────────────────────────────────────────────

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn execute_success_returns_artifact_and_uploads_build() {
        let Some(ctx) = try_shared_context().await else {
            eprintln!("skip: subscriber already initialized");
            return;
        };
        let digest = Digest::builder().update("deadbeef".as_bytes()).build();
        // No build cache is registered → `upload_build` is a silent no-op,
        // so a Success path must still return the artifact cleanly.
        let handle = ctx.get_handle();
        let log = handle.log().create("execute-test").await.expect("log");
        let farm = mini_farm();
        let env = farm.create(&log, Path::new("/")).await.expect("env");
        let transform = success_transform(&digest);

        let artifact = execute(
            &log,
            &handle,
            &Addr::parse("//exec/test").unwrap(),
            &mock_id(&digest),
            &transform,
            &env,
            &[],
        )
        .await
        .expect("execute success");
        assert_eq!(artifact.config().id().digest(), &digest);
        assert_eq!(artifact.config().id().name(), "exec_mock");
        assert!(!artifact.config().built_with_secrets());
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn execute_marks_artifacts_built_with_secrets() {
        let Some(ctx) = try_shared_context().await else {
            eprintln!("skip: subscriber already initialized");
            return;
        };
        let digest = Digest::builder().update("with-secrets".as_bytes()).build();
        let handle = ctx.get_handle();
        let log = handle.log().create("execute-secrets").await.expect("log");
        let env = mini_farm().create(&log, Path::new("/")).await.expect("env");
        let transform = success_transform(&digest);
        let id = Id::builder()
            .name("exec_mock".to_string())
            .digest(digest.clone())
            .build();
        handle
            .storage()
            .safe_save(
                &StorageArtifact::builder()
                    .media_type(MediaType::File(Compression::None))
                    .config(ArtifactConfig::builder().id(id.clone()).build())
                    .build(),
            )
            .await
            .unwrap();

        let artifact = execute(
            &log,
            &handle,
            &Addr::parse("//exec/secrets").unwrap(),
            &id,
            &transform,
            &env,
            &["k".to_string()],
        )
        .await
        .expect("execute success");
        assert!(artifact.config().built_with_secrets());
        let stored = handle.storage().safe_open(&id).await.unwrap();
        assert!(stored.config().built_with_secrets());
    }

    fn mock_id(digest: &Digest) -> Id {
        Id::builder()
            .name("exec_mock".to_string())
            .digest(digest.clone())
            .build()
    }

    /// A dependency whose taint can't be checked counts as tainted.
    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn execute_fails_closed_when_dependency_taint_is_unknown() {
        let Some(ctx) = try_shared_context().await else {
            eprintln!("skip: subscriber already initialized");
            return;
        };
        let handle = ctx.get_handle();
        let log = handle.log().create("execute-unknown").await.expect("log");
        let env = mini_farm().create(&log, Path::new("/")).await.expect("env");
        let digest = Digest::builder().update("unknown-dep".as_bytes()).build();
        let unknown = Addr::parse("//exec/not-registered").unwrap();
        let artifact = execute(
            &log,
            &handle,
            &Addr::parse("//exec/unknown").unwrap(),
            &mock_id(&digest),
            &success_transform_with(&digest, vec![unknown]),
            &env,
            &[],
        )
        .await
        .expect("execute success");
        assert!(artifact.config().built_with_secrets());
        let stored = handle.storage().safe_open(&mock_id(&digest)).await.unwrap();
        assert!(stored.config().built_with_secrets());
    }

    fn saved(digest: &Digest, flagged: bool) -> StorageArtifact {
        let mut config = ArtifactConfig::builder()
            .id(Id::builder()
                .name("exec_mock".to_string())
                .digest(digest.clone())
                .build())
            .build();
        config.set_built_with_secrets(flagged);
        StorageArtifact::builder()
            .media_type(MediaType::File(Compression::None))
            .config(config)
            .build()
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn execute_propagates_built_with_secrets_from_dependencies() {
        let Some(ctx) = try_shared_context().await else {
            eprintln!("skip: subscriber already initialized");
            return;
        };
        let mut deps = Vec::new();
        for (name, flagged) in [("signed", true), ("plain", false)] {
            let digest = Digest::builder().update(name.as_bytes()).build();
            let addr = Addr::parse(&format!("//exec/{name}")).unwrap();
            ctx.insert_transform_for_test(&addr, success_transform(&digest));
            ctx.storage()
                .safe_save(&saved(&digest, flagged))
                .await
                .unwrap();
            deps.push(addr);
        }
        let handle = ctx.get_handle();
        let log = handle.log().create("execute-taint").await.expect("log");
        let env = mini_farm().create(&log, Path::new("/")).await.expect("env");
        let storage = handle.storage();

        for (name, deps, expected) in [
            ("bundle", deps.clone(), true),
            ("unrelated", deps[1..].to_vec(), false),
        ] {
            let digest = Digest::builder().update(name.as_bytes()).build();
            storage.safe_save(&saved(&digest, false)).await.unwrap();
            let artifact = execute(
                &log,
                &handle,
                &Addr::parse(&format!("//exec/{name}")).unwrap(),
                &mock_id(&digest),
                &success_transform_with(&digest, deps),
                &env,
                &[],
            )
            .await
            .expect("execute success");
            assert_eq!(artifact.config().built_with_secrets(), expected, "{name}");
            let stored = storage.safe_open(artifact.config().id()).await.unwrap();
            assert_eq!(stored.config().built_with_secrets(), expected, "{name}");
        }
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn execute_failure_after_user_stop_skips_prompt() {
        let Some(ctx) = try_shared_context().await else {
            eprintln!("skip: subscriber already initialized");
            return;
        };
        let session = tokio_util::sync::CancellationToken::new();
        session.cancel();
        let handle = ctx.get_handle().with_cancellation(session);
        let log = handle.log().create("execute-stop-test").await.expect("log");
        let env = mini_farm().create(&log, Path::new("/")).await.expect("env");
        let mut t = MockTransformImpl::new();
        t.expect_transform().times(1).returning(|_, _, _| {
            TransformStatus::Retryable(
                None,
                crate::transform::TransformError::Implementation {
                    source: Box::new(std::io::Error::other("mock failure")),
                },
            )
        });
        t.expect_can_shell().return_const(true);
        t.expect_depends().returning(|| Ok(Vec::new()));
        let transform = Transform::new(t);

        let err = execute(
            &log,
            &handle,
            &Addr::parse("//exec/stopped").unwrap(),
            &mock_id(&Digest::builder().update("stopped".as_bytes()).build()),
            &transform,
            &env,
            &[],
        )
        .await
        .expect_err("failure must surface without a prompt");
        assert!(
            matches!(err, error::SchedulerError::Passthrough { .. }),
            "expected the transform failure, got {err:?}"
        );
    }
}
