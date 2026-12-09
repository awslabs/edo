use dashmap::DashMap;
use duct::IntoExecutablePath;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::io::Result;
use std::io::Write;
use std::os::fd::IntoRawFd;
use std::path::Path;

use crate::context::{Log, PumpId};

/// How long a finished command waits for its redacted log output.
const LOG_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Environment variables of the edo process that hold secret values.
/// Every child edo starts runs without them.
static SCRUBBED_ENV: std::sync::RwLock<BTreeSet<OsString>> =
    std::sync::RwLock::new(BTreeSet::new());

fn scrubbed() -> std::sync::RwLockReadGuard<'static, BTreeSet<OsString>> {
    SCRUBBED_ENV
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keeps the edo-process variable `name` out of every child process started
/// through these helpers, because its value is a secret. Call it before any
/// child can be started; code that spawns children directly must remove
/// [`scrubbed_env`] itself.
pub fn scrub_env(name: impl Into<OsString>) {
    SCRUBBED_ENV
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(name.into());
}

/// The variables registered with [`scrub_env`].
pub fn scrubbed_env() -> Vec<OsString> {
    scrubbed().iter().cloned().collect()
}

/// Removes the scrubbed variables from `expr`, then sets `env`.
fn with_env(mut expr: duct::Expression, env: &HashMap<String, String>) -> duct::Expression {
    for name in scrubbed().iter() {
        expr = expr.env_remove(name);
    }
    for (key, value) in env {
        expr = expr.env(key, value);
    }
    expr
}

/// Drops `expr`, closing edo's copy of the log pipe, then waits for this
/// command's redaction pump so later records follow its output.
fn settle(expr: duct::Expression, log: &Log, pump: Option<PumpId>) {
    drop(expr);
    log.drain_pump(pump, LOG_DRAIN_TIMEOUT);
}

/// Convert a [`DashMap`] into a standard [`HashMap`] by cloning all entries.
pub fn from_dash<K, V>(input: &DashMap<K, V>) -> HashMap<K, V>
where
    K: std::cmp::Eq + std::hash::Hash + Clone,
    V: Clone,
{
    input
        .iter()
        .map(|x| (x.key().clone(), x.value().clone()))
        .collect()
}

/// Run a command with piped stdin, capturing stdout+stderr to the build log.
///
/// Returns `true` if the process exits successfully.
pub fn cmd<P, S, In, A, I>(
    path: P,
    log: &Log,
    program: S,
    args: I,
    input: &mut In,
    env: &HashMap<String, String>,
) -> Result<bool>
where
    P: AsRef<Path>,
    S: IntoExecutablePath,
    In: std::io::Read,
    I: IntoIterator<Item = A>,
    A: Into<OsString>,
{
    let (pipe_reader, mut pipe_writer) = os_pipe::pipe()?;
    let (out, pump) = log.child_output()?;
    let mut expr = duct::cmd(program, args)
        .dir(path.as_ref())
        .stderr_to_stdout()
        .stdout_file(out)
        .stdin_file(pipe_reader);
    expr = with_env(expr, env);

    let expr = expr.unchecked();
    let handle = expr.start()?;
    let output = (|| {
        std::io::copy(input, &mut pipe_writer)?;
        pipe_writer.flush()?;
        drop(pipe_writer);
        handle.wait().map(|output| output.status.success())
    })();
    drop(handle);
    settle(expr, log, pump);
    output
}

/// Run a command capturing stdout into a byte vector; stderr goes to the log.
///
/// Stdin is `/dev/null`. A nonzero exit status returns an I/O error.
pub fn cmd_collect_out<P, S, A, I>(
    path: P,
    log: &Log,
    program: S,
    args: I,
    env: &HashMap<String, String>,
) -> Result<Vec<u8>>
where
    P: AsRef<Path>,
    S: IntoExecutablePath,
    I: IntoIterator<Item = A>,
    A: Into<OsString>,
{
    let (err, pump) = log.child_output()?;
    let mut expr = duct::cmd(program, args)
        .stdin_null()
        .stdout_capture()
        .stderr_file(err)
        .dir(path.as_ref());
    expr = with_env(expr, env);
    let output = expr.run();
    settle(expr, log, pump);
    Ok(output?.stdout)
}

/// Run a command piping stdout to a raw file descriptor; stderr goes to the log.
///
/// Stdin is `/dev/null`.
///
/// Returns `true` if the process exits successfully.
pub fn cmd_pipeout<P, F, S, A, I>(
    path: P,
    log: &Log,
    out: F,
    program: S,
    args: I,
    env: &HashMap<String, String>,
) -> Result<bool>
where
    P: AsRef<Path>,
    F: IntoRawFd,
    S: IntoExecutablePath,
    I: IntoIterator<Item = A>,
    A: Into<OsString>,
{
    let (err, pump) = log.child_output()?;
    let mut expr = duct::cmd(program, args)
        .stdin_null()
        .stdout_file(out)
        .stderr_file(err)
        .unchecked()
        .dir(path.as_ref());
    expr = with_env(expr, env);
    let output = expr.run();
    settle(expr, log, pump);
    Ok(output?.status.success())
}

/// Run a command with no stdin, merging stdout+stderr to the build log.
///
/// Stdin is `/dev/null`.
///
/// Returns `true` if the process exits successfully.
pub fn cmd_noinput<P, S, A, I>(
    path: P,
    log: &Log,
    program: S,
    args: I,
    env: &HashMap<String, String>,
) -> Result<bool>
where
    P: AsRef<Path>,
    S: IntoExecutablePath,
    I: IntoIterator<Item = A>,
    A: Into<OsString>,
{
    let (out, pump) = log.child_output()?;
    let mut expr = duct::cmd(program, args)
        .stdin_null()
        .stderr_to_stdout()
        .stdout_file(out)
        .unchecked()
        .dir(path.as_ref());
    expr = with_env(expr, env);
    let output = expr.run();
    settle(expr, log, pump);
    Ok(output?.status.success())
}

/// Run a command inheriting the parent process's stdin, stdout and stderr
/// (no log redirection).
///
/// Used for interactive environment shells.
///
/// Returns `true` if the process exits successfully.
pub fn cmd_noredirect<P, S, A, I>(
    path: P,
    program: S,
    args: I,
    env: &HashMap<String, String>,
) -> Result<bool>
where
    P: AsRef<Path>,
    S: IntoExecutablePath,
    I: IntoIterator<Item = A>,
    A: Into<OsString>,
{
    let mut expr = duct::cmd(program, args).dir(path.as_ref());
    expr = with_env(expr, env);
    let output = expr.unchecked().run()?;
    Ok(output.status.success())
}

/// Run a command discarding both stdout and stderr.
///
/// Stdin is `/dev/null`.
///
/// Returns `true` if the process exits successfully.
pub fn cmd_nulled<P, S, A, I>(
    path: P,
    program: S,
    args: I,
    env: &HashMap<String, String>,
) -> Result<bool>
where
    P: AsRef<Path>,
    S: IntoExecutablePath,
    I: IntoIterator<Item = A>,
    A: Into<OsString>,
{
    let mut expr = duct::cmd(program, args)
        .stdin_null()
        .stdout_null()
        .stderr_null()
        .unchecked()
        .dir(path.as_ref());
    expr = with_env(expr, env);
    let output = expr.run()?;
    Ok(output.status.success())
}

#[cfg(test)]
mod tests {
    use super::{cmd_collect_out, cmd_noinput};
    use crate::context::logmgr::test_support::shared_log_manager;
    use std::collections::HashMap;
    use tempfile::TempDir;

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn test_cmd_collect_out_rejects_nonzero_exit_and_logs_stderr() {
        let mgr = shared_log_manager().await;
        let log = mgr.create("cmd-collect-failed").await.expect("log");
        let result = cmd_collect_out(
            ".",
            &log,
            "sh",
            ["-c", "echo misleading-stdout; echo diagnostic >&2; exit 7"],
            &HashMap::new(),
        );
        assert!(
            result.is_err(),
            "nonzero exit must not return output as success"
        );
        let captured = std::fs::read_to_string(log.path()).expect("read log");
        assert!(
            captured.contains("diagnostic"),
            "stderr must be preserved in the log"
        );
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn scrubbed_variables_are_removed_from_children() {
        // Cargo sets this for the test process; nothing here needs it.
        const NAME: &str = "CARGO_PKG_NAME";
        if std::env::var_os(NAME).is_none() {
            eprintln!("skip: {NAME} is not set");
            return;
        }
        let mgr = shared_log_manager().await;
        let log = mgr.create("cmd-scrub").await.expect("log");
        let probe = format!("echo ${{{NAME}-unset}} $KEPT");
        let env = HashMap::from([("KEPT".to_string(), "kept".to_string())]);
        super::scrub_env(NAME);
        let out = cmd_collect_out(".", &log, "sh", ["-c", probe.as_str()], &env).expect("spawn sh");
        assert_eq!(String::from_utf8_lossy(&out).trim(), "unset kept");
    }

    fn rerun_with_piped_stdin(test: &str) -> bool {
        if std::env::var("EDO_STDIN_TEST").as_deref() == Ok(test) {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("EDO_STDIN_TEST", test)
            .stdin(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn cmd_noinput_gives_the_child_null_stdin() {
        if rerun_with_piped_stdin("util::command::tests::cmd_noinput_gives_the_child_null_stdin") {
            return;
        }
        let mgr = shared_log_manager().await;
        let log = mgr.create("cmd-noinput-stdin").await.expect("log");
        let dir = TempDir::new().unwrap();

        let ok = cmd_noinput(
            dir.path(),
            &log,
            "sh",
            ["-c", "readlink /proc/self/fd/0"],
            &HashMap::new(),
        )
        .expect("spawn sh");
        assert!(ok);

        let captured = std::fs::read_to_string(log.path()).expect("read log");
        assert_eq!(
            captured.trim(),
            "/dev/null",
            "child stdin must be /dev/null, got {captured:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn cmd_collect_out_gives_the_child_null_stdin() {
        if rerun_with_piped_stdin(
            "util::command::tests::cmd_collect_out_gives_the_child_null_stdin",
        ) {
            return;
        }
        let mgr = shared_log_manager().await;
        let log = mgr.create("cmd-collect-stdin").await.expect("log");
        let dir = TempDir::new().unwrap();

        let out = cmd_collect_out(
            dir.path(),
            &log,
            "sh",
            ["-c", "readlink /proc/self/fd/0"],
            &HashMap::new(),
        )
        .expect("spawn sh");
        assert_eq!(String::from_utf8_lossy(&out).trim(), "/dev/null");
    }
}
