//! Per-task log file writer.
//!
//! [`Log`] wraps a file handle that captures output for a single build task.
//! It implements [`std::io::Write`] and [`IntoRawFd`](std::os::fd::IntoRawFd)
//! so it can be used as both a Rust writer and a raw file descriptor for
//! child processes.

use aho_corasick::{AhoCorasick, MatchKind};
use parking_lot::Mutex;
use snafu::ResultExt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::IntoRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

use super::LogManager;
use super::{ContextResult as Result, error};
use crate::environment::{Secret, SecretSource};

/// Secrets larger than this are not redacted.
const MAX_REDACTED_SECRET: usize = 64 * 1024;
/// Secrets shorter than this (after trimming) are not redacted: a short value
/// matches unrelated output all over the log, and the pattern of
/// replacements would reveal it.
const MIN_REDACTED_SECRET: usize = 8;
/// Lines of a multi-line secret are redacted on their own when longer than this.
const MIN_REDACTED_LINE: usize = 16;

/// A cloneable, thread-safe log file for a single build task.
///
/// With [`Log::set_redactions`] the log replaces known secret values with
/// `[REDACTED:<id>]` on every write path, including child process output
/// written through [`IntoRawFd`]. Redaction is defense in depth and
/// best-effort: it only catches exact occurrences of the value or its lines.
#[derive(Clone)]
pub struct Log {
    manager: LogManager,
    inner: Arc<Mutex<Inner>>,
    /// Threads copying child output from a pipe through the redactor.
    pumps: Arc<Mutex<Vec<Pump>>>,
}

/// Identifies the redaction pump behind one [`Log::child_output`] descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PumpId(u64);

static NEXT_PUMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A thread copying one pipe into the log.
struct Pump {
    id: PumpId,
    thread: JoinHandle<()>,
    /// Bumped before and after every read: odd while the pump waits for
    /// input, even while it writes to the log.
    reads: Arc<std::sync::atomic::AtomicU64>,
}

/// How long a pump of an exited command may wait for input before
/// [`Log::drain_pump`] assumes a background process holds the pipe open.
const PUMP_IDLE: Duration = Duration::from_millis(100);

/// Internal state holding the file path and open file handle for a [`Log`].
pub struct Inner {
    path: PathBuf,
    subject: String,
    file: File,
    redactor: Option<Arc<Redactor>>,
    /// Redaction state of the [`Write`] path.
    stream: Option<RedactStream>,
}

impl Inner {
    /// Writes out bytes the [`Write`] path is holding back.
    fn flush_stream(&mut self) -> std::io::Result<()> {
        if let Some(stream) = self.stream.as_mut() {
            let out = stream.finish();
            self.file.write_all(&out)?;
        }
        Ok(())
    }

    /// Writes a complete piece of text, redacted.
    fn write_text(&mut self, text: &[u8]) -> std::io::Result<()> {
        self.flush_stream()?;
        match self.redactor.as_ref() {
            Some(redactor) => {
                let out = redactor.redact(text);
                self.file.write_all(&out)
            }
            None => self.file.write_all(text),
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.flush_stream();
    }
}

/// Replaces secret values with `[REDACTED:<id>]`.
///
/// The pattern list handed to the matcher is zeroized, but `AhoCorasick`
/// and its prefilters keep their own plain copies of the patterns, which
/// stay in freed heap memory after the redactor is dropped. Zeroizing here
/// is hygiene only; process memory is outside the secrets threat model.
pub(crate) struct Redactor {
    matcher: AhoCorasick,
    replacements: Vec<Vec<u8>>,
    max_len: usize,
}

impl Redactor {
    /// Builds a redactor for the [`SecretSource::Bytes`] secrets of 8 bytes
    /// to 64 KiB, or `None` when there is nothing to redact. Secrets outside
    /// that range are skipped with a warning.
    fn new(secrets: &[Secret]) -> Option<Self> {
        let mut patterns: Vec<Zeroizing<Vec<u8>>> = Vec::new();
        let mut replacements = Vec::new();
        for secret in secrets {
            let SecretSource::Bytes(bytes) = &secret.source else {
                continue;
            };
            if bytes.len() > MAX_REDACTED_SECRET {
                crate::ui_warn!(
                    subsystem = "context",
                    component = "log",
                    op = "redact";
                    "secret {} is larger than {MAX_REDACTED_SECRET} bytes and will not be redacted from logs",
                    secret.id
                );
                continue;
            }
            if bytes.trim_ascii().len() < MIN_REDACTED_SECRET {
                crate::ui_warn!(
                    subsystem = "context",
                    component = "log",
                    op = "redact";
                    "secret {} is shorter than {MIN_REDACTED_SECRET} bytes and will not be redacted from logs",
                    secret.id
                );
                continue;
            }
            let replacement = format!("[REDACTED:{}]", secret.id).into_bytes();
            let lines = bytes
                .split(|b| *b == b'\n')
                .map(<[u8]>::trim_ascii)
                .filter(|line| line.len() > MIN_REDACTED_LINE);
            for pattern in [bytes.as_slice(), bytes.trim_ascii()]
                .into_iter()
                .chain(lines)
            {
                if !patterns.iter().any(|p| p.as_slice() == pattern) {
                    patterns.push(Zeroizing::new(pattern.to_vec()));
                    replacements.push(replacement.clone());
                }
            }
        }
        let max_len = patterns.iter().map(|p| p.len()).max()?;
        let matcher = AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostLongest)
            .build(patterns.iter().map(|p| p.as_slice()))
            .ok()?;
        Some(Self {
            matcher,
            replacements,
            max_len,
        })
    }

    /// Redacts a complete buffer.
    fn redact(&self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        let mut cursor = 0;
        for found in self.matcher.find_iter(input) {
            out.extend_from_slice(&input[cursor..found.start()]);
            out.extend_from_slice(&self.replacements[found.pattern().as_usize()]);
            cursor = found.end();
        }
        out.extend_from_slice(&input[cursor..]);
        out
    }
}

/// Streaming redaction that holds back `max_len - 1` bytes so a value split
/// across writes is still caught.
struct RedactStream {
    redactor: Arc<Redactor>,
    pending: Zeroizing<Vec<u8>>,
}

impl RedactStream {
    fn new(redactor: Arc<Redactor>) -> Self {
        Self {
            redactor,
            pending: Zeroizing::new(Vec::new()),
        }
    }

    /// Appends `input` and returns the bytes that are safe to emit.
    fn push(&mut self, input: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(input);
        // A match starting before `safe` is complete: no pattern can extend
        // past the buffered bytes.
        let safe = self.pending.len().saturating_sub(self.redactor.max_len - 1);
        let mut out = Vec::with_capacity(safe);
        let mut cursor = 0;
        for found in self.redactor.matcher.find_iter(self.pending.as_slice()) {
            if found.start() >= safe {
                break;
            }
            out.extend_from_slice(&self.pending[cursor..found.start()]);
            out.extend_from_slice(&self.redactor.replacements[found.pattern().as_usize()]);
            cursor = found.end();
        }
        let emit = cursor.max(safe);
        out.extend_from_slice(&self.pending[cursor..emit]);
        self.pending.drain(..emit);
        out
    }

    /// Returns everything still held back, redacted.
    fn finish(&mut self) -> Vec<u8> {
        let out = self.redactor.redact(&self.pending);
        self.pending.clear();
        out
    }
}

impl Log {
    /// Creates a new log file at `path`, opening it in append mode.
    pub fn new<P: AsRef<Path>>(manager: &LogManager, path: P) -> Result<Self> {
        Ok(Self {
            manager: manager.clone(),
            inner: Arc::new(Mutex::new(Inner {
                path: path.as_ref().to_path_buf(),
                subject: "general".to_string(),
                file: OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path.as_ref())
                    .context(error::IoSnafu)?,
                redactor: None,
                stream: None,
            })),
            pumps: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Returns a reference to the parent [`LogManager`].
    pub fn root(&self) -> &LogManager {
        &self.manager
    }

    /// Returns the full file path of this log.
    pub fn path(&self) -> PathBuf {
        self.inner.lock().path.clone()
    }

    /// Returns the file name component of the log path.
    pub fn log_name(&self) -> String {
        self.inner
            .lock()
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }

    /// Redacts the values of `secrets` from everything written from now on.
    /// Only [`SecretSource::Bytes`] values of 8 bytes to 64 KiB (trimmed) are
    /// redacted: the whole value, and each trimmed line longer than 16 bytes.
    /// Shorter or larger values are skipped with a warning.
    pub fn set_redactions(&self, secrets: &[Secret]) {
        let mut lock = self.inner.lock();
        let _ = lock.flush_stream();
        lock.redactor = Redactor::new(secrets).map(Arc::new);
        lock.stream = lock.redactor.clone().map(RedactStream::new);
    }

    /// Waits up to `timeout` for the redaction pumps of exited child
    /// processes to write out their output. Pumps still running after the
    /// timeout are detached; they keep redacting until their pipe closes.
    /// Returns `true` when every pump finished.
    pub fn drain_pumps(&self, timeout: Duration) -> bool {
        let mut pumps = std::mem::take(&mut *self.pumps.lock());
        let deadline = Instant::now() + timeout;
        loop {
            let (done, running): (Vec<_>, Vec<_>) = pumps
                .into_iter()
                .partition(|pump| pump.thread.is_finished());
            for pump in done {
                let _ = pump.thread.join();
            }
            if running.is_empty() {
                break true;
            }
            if Instant::now() >= deadline {
                debug!(
                    subsystem = "context",
                    component = "log",
                    "{} log redaction pumps still running; detaching",
                    running.len()
                );
                break false;
            }
            pumps = running;
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits for the pump of one exited command, as returned by
    /// [`Log::child_output`], leaving other commands' pumps alone. Gives up
    /// after `timeout`, or once the pump has waited [`PUMP_IDLE`] for input
    /// that only a background process still holding the pipe could send. A
    /// pump given up on is detached and keeps redacting until its pipe
    /// closes. Returns `true` when the pump finished.
    pub fn drain_pump(&self, id: Option<PumpId>, timeout: Duration) -> bool {
        let Some(id) = id else {
            return true;
        };
        let pump = {
            let mut pumps = self.pumps.lock();
            match pumps.iter().position(|pump| pump.id == id) {
                Some(index) => pumps.swap_remove(index),
                None => return true,
            }
        };
        let deadline = Instant::now() + timeout;
        let mut seen = pump.reads.load(std::sync::atomic::Ordering::SeqCst);
        let mut idle_since = Instant::now();
        while !pump.thread.is_finished() {
            let now = Instant::now();
            let reads = pump.reads.load(std::sync::atomic::Ordering::SeqCst);
            if reads != seen {
                seen = reads;
                idle_since = now;
            }
            let waiting = reads % 2 == 1;
            if now >= deadline || (waiting && now.duration_since(idle_since) >= PUMP_IDLE) {
                debug!(
                    subsystem = "context",
                    component = "log",
                    "command output pipe still open after the command exited; detaching its redaction pump"
                );
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = pump.thread.join();
        true
    }

    /// A descriptor for child output into this log, and the pump to pass to
    /// [`Log::drain_pump`] once the child has exited. Without redactions it
    /// is a duplicate of the log file and there is no pump.
    pub fn child_output(&self) -> std::io::Result<(std::os::fd::OwnedFd, Option<PumpId>)> {
        let lock = self.inner.lock();
        if let Some(redactor) = lock.redactor.clone() {
            drop(lock);
            let (fd, id) = self.redacting_pipe(redactor)?;
            return Ok((fd, Some(id)));
        }
        let file = lock.file.try_clone()?;
        Ok((file.into(), None))
    }

    /// Writes a section header line to the log file.
    pub fn set_subject(&self, subject: &str) {
        let mut lock = self.inner.lock();
        let _ = lock.write_text(format!("\n=== [{subject}] ===\n").as_bytes());
        lock.subject = subject.to_string();
    }

    /// Writes a dedicated action to the log file.
    pub fn record(&self, action: &str, message: &str) -> Result<()> {
        let mut lock = self.inner.lock();
        let line = format!("\n> [{}]({action}): {message}\n", lock.subject);
        lock.write_text(line.as_bytes()).context(error::IoSnafu)?;
        Ok(())
    }

    /// The write end of a pipe whose output is redacted into this log.
    fn redacting_pipe(
        &self,
        redactor: Arc<Redactor>,
    ) -> std::io::Result<(std::os::fd::OwnedFd, PumpId)> {
        let (mut reader, writer) = os_pipe::pipe()?;
        let inner = self.inner.clone();
        let reads = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let pump_reads = reads.clone();
        let thread = std::thread::Builder::new()
            .name("edo-log-redact".into())
            .spawn(move || {
                let mut stream = RedactStream::new(redactor);
                let mut buf = Zeroizing::new(vec![0u8; 8192]);
                // Keep draining after a failed write so the child never
                // blocks or gets SIGPIPE; report the first failure only.
                let mut failed = false;
                let mut write = |out: &[u8]| {
                    let mut lock = inner.lock();
                    if let Err(e) = lock.file.write_all(out)
                        && !std::mem::replace(&mut failed, true)
                    {
                        warn!(
                            subsystem = "context",
                            component = "log",
                            "failed to write command output to log {:?}; further output is lost: {e}",
                            lock.path
                        );
                    }
                };
                loop {
                    pump_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let read = reader.read(buf.as_mut_slice());
                    pump_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    match read {
                        Ok(0) => break,
                        Ok(n) => write(&stream.push(&buf[..n])),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            warn!(
                                subsystem = "context",
                                component = "log",
                                "failed to read command output for the log: {e}"
                            );
                            break;
                        }
                    }
                }
                write(&stream.finish());
            })
            ?;
        let id = PumpId(NEXT_PUMP.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
        self.pumps.lock().push(Pump { id, thread, reads });
        Ok((writer.into(), id))
    }
}

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut lock = self.inner.lock();
        let lock = &mut *lock;
        match lock.stream.as_mut() {
            Some(stream) => {
                let out = stream.push(buf);
                lock.file.write_all(&out)?;
                Ok(buf.len())
            }
            None => lock.file.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut lock = self.inner.lock();
        lock.flush_stream()?;
        lock.file.flush()
    }
}

/// Without redactions, a duplicate of the log file descriptor. With
/// redactions, the write end of a pipe pumped through the redactor; call
/// [`Log::drain_pumps`] once every holder of it has closed it.
impl IntoRawFd for &Log {
    fn into_raw_fd(self) -> std::os::unix::prelude::RawFd {
        let (fd, _) = self
            .child_output()
            .expect("failed to create a log output descriptor");
        fd.into_raw_fd()
    }
}

#[macro_export]
macro_rules! record {
    ($log: ident, $action: literal, $($arg: tt)*) => {
        $log.record($action, &format!($($arg)*))?;
    };
}

#[cfg(test)]
mod tests {
    use super::Log;
    use crate::context::logmgr::test_support::shared_log_manager;
    use std::io::Write;
    use std::os::fd::{FromRawFd, IntoRawFd};
    use tempfile::TempDir;

    /// Helper: create a `Log` at `<dir>/<name>.log` using the shared manager.
    async fn make_log(dir: &TempDir, name: &str) -> Log {
        let mgr = shared_log_manager().await;
        let path = dir.path().join(format!("{name}.log"));
        Log::new(&mgr, &path).expect("Log::new")
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn log_path_returns_passed_path() {
        let dir = TempDir::new().unwrap();
        let expected = dir.path().join("x.log");
        let log = make_log(&dir, "x").await;
        assert_eq!(log.path(), expected);
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn log_name_returns_file_name() {
        let dir = TempDir::new().unwrap();
        let log = make_log(&dir, "x").await;
        assert_eq!(log.log_name(), "x.log");
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn set_subject_writes_header() {
        let dir = TempDir::new().unwrap();
        let log = make_log(&dir, "subj").await;
        log.set_subject("build");
        // Flush via the Write impl to ensure bytes are on disk.
        let mut clone = log.clone();
        clone.flush().unwrap();
        let contents = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            contents.contains("=== [build] ==="),
            "unexpected contents: {contents:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn write_appends_bytes() {
        let dir = TempDir::new().unwrap();
        let mut log = make_log(&dir, "write").await;
        log.write_all(b"hello").unwrap();
        log.write_all(b" world").unwrap();
        log.flush().unwrap();
        let contents = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            contents.ends_with("hello world"),
            "unexpected contents: {contents:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn flush_returns_ok() {
        let dir = TempDir::new().unwrap();
        let mut log = make_log(&dir, "flush").await;
        log.flush().unwrap();
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn into_raw_fd_returns_non_negative() {
        let dir = TempDir::new().unwrap();
        let log = make_log(&dir, "rawfd").await;
        let fd = (&log).into_raw_fd();
        assert!(fd >= 0, "expected non-negative fd, got {fd}");
        // Wrap in a File so the descriptor is properly closed.
        let _ = unsafe { std::fs::File::from_raw_fd(fd) };
    }

    // ── redaction ───────────────────────────────────────────────────────

    use crate::environment::{Secret, SecretSource};
    use zeroize::Zeroizing;

    const PEM: &str = "-----BEGIN PRIVATE KEY-----\n\
        MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7\n\
        VJTUt9Us8cKjMzEfYyjiWA4R4/M2bS1GB4t7NXp98C3SC6dVMvDu\n\
        -----END PRIVATE KEY-----\n";

    fn secret(id: &str, value: &str) -> Secret {
        Secret::new(
            id,
            SecretSource::Bytes(Zeroizing::new(value.as_bytes().to_vec())),
            "fp",
        )
    }

    fn contents(log: &Log) -> String {
        log.clone().flush().unwrap();
        std::fs::read_to_string(log.path()).unwrap()
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn redacts_single_line_value_on_every_path() {
        let dir = TempDir::new().unwrap();
        let mut log = make_log(&dir, "redact-single").await;
        log.set_redactions(&[secret("token", "hunter2-hunter2")]);
        log.write_all(b"value=hunter2-hunter2;\n").unwrap();
        log.record("exec", "curl -H 'auth: hunter2-hunter2'")
            .unwrap();
        log.set_subject("hunter2-hunter2");
        let text = contents(&log);
        assert!(!text.contains("hunter2"), "{text}");
        assert_eq!(text.matches("[REDACTED:token]").count(), 3, "{text}");
        assert!(text.contains("value=[REDACTED:token];"), "{text}");
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn redacts_multi_line_pem_and_its_lines() {
        let dir = TempDir::new().unwrap();
        let mut log = make_log(&dir, "redact-pem").await;
        log.set_redactions(&[secret("key.pem", PEM)]);
        log.write_all(format!("whole:\n{PEM}").as_bytes()).unwrap();
        let line = PEM.lines().nth(1).unwrap();
        log.write_all(format!("one: {line}\n").as_bytes()).unwrap();
        let text = contents(&log);
        for line in PEM.lines() {
            assert!(!text.contains(line), "{line:?} leaked: {text}");
        }
        assert!(
            text.contains("whole:\n[REDACTED:key.pem]"),
            "whole value is one redaction: {text}"
        );
        assert!(text.contains("one: [REDACTED:key.pem]\n"), "{text}");
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn redacts_value_split_across_writes() {
        let dir = TempDir::new().unwrap();
        let mut log = make_log(&dir, "redact-split").await;
        log.set_redactions(&[secret("k", "split-secret-value")]);
        log.write_all(b"before split-sec").unwrap();
        log.write_all(b"ret-value after").unwrap();
        let text = contents(&log);
        assert_eq!(text, "before [REDACTED:k] after");
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn redacts_child_output_through_raw_fd() {
        let dir = TempDir::new().unwrap();
        let log = make_log(&dir, "redact-child").await;
        log.set_redactions(&[secret("k", "child-secret-value"), secret("pem", PEM)]);
        let line = PEM.lines().nth(2).unwrap();
        let ok = crate::util::cmd_noinput(
            dir.path(),
            &log,
            "sh",
            [
                "-c",
                &format!(
                    "printf 'out child-secret-value\\n'; printf 'err %s\\n' '{line}' >&2; printf '%s' 'child-secret-'; printf 'value\\n'"
                ),
            ],
            &std::collections::HashMap::new(),
        )
        .unwrap();
        assert!(ok);
        log.record("after", "done").unwrap();
        let text = contents(&log);
        assert!(!text.contains("child-secret-value"), "{text}");
        assert!(!text.contains(line), "{text}");
        assert_eq!(text.matches("[REDACTED:k]").count(), 2, "{text}");
        assert!(text.contains("err [REDACTED:pem]"), "{text}");
        let child = text.find("out [REDACTED:k]").expect("child output");
        let record = text.find("(after): done").expect("record");
        assert!(child < record, "child output must precede later records");
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn pump_keeps_draining_when_the_log_is_full() {
        if !std::path::Path::new("/dev/full").exists() {
            eprintln!("skip: no /dev/full");
            return;
        }
        let mgr = shared_log_manager().await;
        let log = Log::new(&mgr, "/dev/full").expect("Log::new");
        log.set_redactions(&[secret("k", "full-disk-secret")]);
        let ok = crate::util::cmd_noinput(
            ".",
            &log,
            "sh",
            ["-c", "head -c 1048576 /dev/zero"],
            &std::collections::HashMap::new(),
        )
        .unwrap();
        assert!(ok, "the child must not see a broken pipe");
        assert!(log.drain_pumps(std::time::Duration::from_secs(5)));
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn short_secrets_are_not_redacted() {
        let dir = TempDir::new().unwrap();
        let mut log = make_log(&dir, "redact-short").await;
        log.set_redactions(&[secret("pin", "1234"), secret("padded", " abc1234\n")]);
        log.write_all(b"12:34:56 src/1234.rs abc1234\n").unwrap();
        let text = contents(&log);
        assert_eq!(text, "12:34:56 src/1234.rs abc1234\n");
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn commands_do_not_wait_for_background_processes() {
        let dir = TempDir::new().unwrap();
        let log = make_log(&dir, "redact-daemon").await;
        log.set_redactions(&[secret("k", "daemon-secret-value")]);
        let start = std::time::Instant::now();
        let ok = crate::util::cmd_noinput(
            dir.path(),
            &log,
            "sh",
            ["-c", "sleep 3 & echo started daemon-secret-value"],
            &std::collections::HashMap::new(),
        )
        .unwrap();
        assert!(ok);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "waited {:?} for a background process",
            start.elapsed()
        );
        log.record("after", "done").unwrap();
        let text = contents(&log);
        let child = text.find("started [REDACTED:k]").expect("child output");
        let record = text.find("(after): done").expect("record");
        assert!(child < record, "{text}");
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn draining_one_pump_leaves_the_others() {
        let dir = TempDir::new().unwrap();
        let log = make_log(&dir, "redact-pumps").await;
        log.set_redactions(&[secret("k", "pump-secret-value")]);
        let (first, first_id) = log.child_output().unwrap();
        let (second, second_id) = log.child_output().unwrap();
        drop(first);
        assert!(log.drain_pump(first_id, std::time::Duration::from_secs(5)));
        assert_eq!(log.pumps.lock().len(), 1, "the open pump is kept");
        assert_eq!(log.pumps.lock()[0].id, second_id.unwrap());
        drop(second);
        assert!(log.drain_pumps(std::time::Duration::from_secs(5)));
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn without_redactions_raw_fd_is_the_log_file() {
        let dir = TempDir::new().unwrap();
        let log = make_log(&dir, "redact-none").await;
        log.set_redactions(&[Secret::new(
            "f",
            SecretSource::File("/etc/hostname".into()),
            "fp",
        )]);
        let fd = (&log).into_raw_fd();
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        file.write_all(b"plain").unwrap();
        drop(file);
        assert!(log.drain_pumps(std::time::Duration::from_secs(1)));
        assert_eq!(contents(&log), "plain");
    }
}
