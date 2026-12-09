use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use tempfile::TempDir;

/// Absolute path to the offline fixture tree (`crates/cli/tests/fixtures/`).
pub fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

/// Absolute path to the expected-failure fixture tree (`crates/cli/tests/error_fixtures/`).
pub fn error_fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("error_fixtures")
}

/// Absolute path to the network/container opt-in fixture tree (`crates/cli/tests/net_fixtures/`).
pub fn net_fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("net_fixtures")
}

/// A copy of a fixture placed in a temporary directory so tests cannot pollute each other.
///
/// `path` is the directory edo is invoked from — it is the parent of a copied
/// `<name>/edo.toml` subtree, which means the walker sees the fixture at
/// namespace `//<name>` (matching the umbrella layout). This lets individual
/// tests reference addresses like `//hello_local/emit` regardless of whether
/// the fixture was copied standalone or as part of the umbrella.
pub struct Fixture {
    pub dir: TempDir,
    pub path: PathBuf,
    pub storage: PathBuf,
}

impl Fixture {
    /// Returns the path to the lockfile edo will write on load.
    pub fn lock_path(&self) -> PathBuf {
        self.path.join("edo.lock.json")
    }

    /// Builds a bare `edo` invocation rooted at this fixture.
    ///
    /// Does not inject `--storage` — use [`Fixture::edo`] when you want that
    /// isolation (which is what every test default does).
    pub fn cmd(&self) -> Command {
        let mut c = Command::cargo_bin("edo-cli")
            .expect("CARGO_BIN_EXE_edo-cli is set by cargo for integration tests");
        c.current_dir(&self.path);
        c.env_remove("RUST_LOG");
        c
    }

    /// Invokes `edo --storage <fixture>/.edo-test-store --event-log=none <args...>`
    /// and returns the [`Assert`] for the caller to assert on.
    ///
    /// `--storage` and `--event-log` must be passed as global flags
    /// BEFORE the subcommand (see `Args` in `crates/cli/src/main.rs`).
    /// The JSONL event log is disabled so tests leave no extra files behind.
    pub fn edo(&self, args: &[&str]) -> Assert {
        self.edo_env(&[], args)
    }

    /// Like [`Fixture::edo`], with extra environment variables for edo.
    pub fn edo_env(&self, envs: &[(&str, &OsStr)], args: &[&str]) -> Assert {
        let mut c = self.cmd();
        c.envs(envs.iter().copied());
        c.arg("--storage").arg(&self.storage);
        c.arg("--event-log=none");
        for a in args {
            c.arg(a);
        }
        c.assert()
    }
}

/// Copies `fixtures_root()/<name>` into a fresh tempdir (preserving the name
/// as a subdir) and returns a [`Fixture`]. Edo addresses inside the fixture
/// are at namespace `//<name>` — the same as in the committed umbrella tree.
pub fn copy_fixture(name: &str) -> Fixture {
    copy_from(&fixtures_root(), name)
}

/// Copies `root/<name>` into `tempdir/<name>`.
pub fn copy_from(root: &Path, name: &str) -> Fixture {
    let src = root.join(name);
    let dir = TempDir::new().expect("create tempdir");
    let dst = dir.path().join(name);
    copy_dir(&src, &dst).unwrap_or_else(|e| panic!("copy {}: {e}", src.display()));
    let path = dir.path().to_path_buf();
    let storage = path.join(".edo-test-store");
    Fixture { dir, path, storage }
}

/// Copies the entire `fixtures/` tree into a tempdir so umbrella / cross-project
/// tests can walk it.
pub fn copy_umbrella() -> Fixture {
    let src = fixtures_root();
    let dir = TempDir::new().expect("create tempdir");
    let path = dir.path().join("umbrella");
    copy_dir(&src, &path).unwrap_or_else(|e| panic!("copy {}: {e}", src.display()));
    let storage = path.join(".edo-test-store");
    Fixture { dir, path, storage }
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir(&from, &to)?;
        } else if file_type.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// First regular file under `root` whose contents contain `needle`.
pub fn find_bytes(root: &Path, needle: &[u8]) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file()
                && std::fs::read(&path)
                    .is_ok_and(|data| data.windows(needle.len()).any(|w| w == needle))
            {
                return Some(path);
            }
        }
    }
    None
}

/// The `config` objects of manifests whose ids start with `<prefix>:`, keyed by id.
pub fn manifest_configs_by_prefix(
    storage: &Path,
    prefix: &str,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let path = storage.join("storage").join("catalog.json");
    let raw =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let v: serde_json::Value = serde_json::from_str(&raw).expect("catalog json");
    v["manifests"]
        .as_object()
        .expect("catalog.manifests is an object")
        .iter()
        .filter(|(k, _)| k.starts_with(&format!("{prefix}:")))
        .map(|(k, m)| (k.clone(), m["config"].clone()))
        .collect()
}
