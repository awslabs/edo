mod common;
use common::*;

#[test]
fn run_git_source() {
    let fx = copy_from(&net_fixtures_root(), "net_git");
    fx.edo(&["run", "//net_git/build"]).success();
}

#[test]
fn run_remote_source() {
    let fx = copy_from(&net_fixtures_root(), "net_remote");
    fx.edo(&["run", "//net_remote/build"]).success();
}

#[test]
fn run_script_in_container() {
    if !container_enabled() {
        eprintln!("skip: EDO_TEST_CONTAINER not set or no podman/docker on PATH");
        return;
    }
    let fx = copy_from(&net_fixtures_root(), "net_container_script");
    fx.edo(&["run", "//net_container_script/build"]).success();
}

/// A script transform mounts a host file read-only and executes it; the
/// mount is neither writable nor captured, and the host file is untouched.
#[test]
fn run_script_with_mount_in_container() {
    use std::os::unix::fs::MetadataExt;
    if !container_enabled() {
        eprintln!("skip: EDO_TEST_CONTAINER not set or no podman/docker on PATH");
        return;
    }
    let fx = copy_from(&net_fixtures_root(), "net_container_mount");
    let tool = fx.path.join("net_container_mount").join("tool.sh");
    let before = std::fs::metadata(&tool).unwrap();

    fx.edo(&["run", "//net_container_mount/build"]).success();
    let out = fx.dir.path().join("out");
    fx.edo(&[
        "checkout",
        "//net_container_mount/build",
        out.to_str().unwrap(),
    ])
    .success();

    let produced = find_entry(&out, "out").expect("out must exist");
    assert_eq!(
        std::fs::read_to_string(&produced).unwrap(),
        "hello-from-mounted-tool\n"
    );
    assert!(
        find_entry(&out, "tool").is_none(),
        "mount captured in artifact"
    );

    let after = std::fs::metadata(&tool).unwrap();
    assert_eq!(after.mode(), before.mode(), "host mode changed");
    assert_eq!(after.uid(), before.uid(), "host owner changed");
    assert_eq!(after.gid(), before.gid(), "host group changed");

    // Changing the mounted content must invalidate the cached artifact.
    std::fs::write(&tool, "#!/bin/sh\necho hello-from-updated-tool\n").unwrap();
    fx.edo(&["run", "//net_container_mount/build"]).success();
    let out = fx.dir.path().join("out-updated");
    fx.edo(&[
        "checkout",
        "//net_container_mount/build",
        out.to_str().unwrap(),
    ])
    .success();
    let produced = find_entry(&out, "out").expect("out must exist");
    assert_eq!(
        std::fs::read_to_string(&produced).unwrap(),
        "hello-from-updated-tool\n"
    );
}

const CONTAINER_SECRET: &str = "-----BEGIN TEST KEY-----\n\
    c2VjcmV0LWxpbmUtb25lLWZvci1lZG8tY29udGFpbmVyLXRlc3Q=\n\
    c2VjcmV0LWxpbmUtdHdvLWZvci1lZG8tY29udGFpbmVyLXRlc3Q=\n\
    -----END TEST KEY-----\n";

/// Entries of edo's default secret store, which podman's own use of
/// `XDG_RUNTIME_DIR` keeps this test from overriding.
fn secret_store_entries() -> std::collections::BTreeSet<std::ffi::OsString> {
    let root = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => std::path::PathBuf::from(dir).join("edo/secrets"),
        _ => {
            let uid = std::fs::metadata("/proc/self").unwrap();
            std::path::PathBuf::from(format!(
                "/dev/shm/edo-{}/secrets",
                std::os::unix::fs::MetadataExt::uid(&uid)
            ))
        }
    };
    std::fs::read_dir(root)
        .map(|dir| dir.flatten().map(|entry| entry.file_name()).collect())
        .unwrap_or_default()
}

/// A secret is readable at `/run/secrets/<id>`, read-only, and never reaches
/// the log, the workspace, the artifact, or the secret store after the run.
#[test]
fn run_script_with_secret_in_container() {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    if !container_enabled() {
        eprintln!("skip: EDO_TEST_CONTAINER not set or no podman/docker on PATH");
        return;
    }
    let fx = copy_from(&net_fixtures_root(), "net_container_secret");
    let env = [("EDO_TEST_SECRET", std::ffi::OsStr::new(CONTAINER_SECRET))];
    let key = fx.path.join("net_container_secret").join("key.pem");
    let before = std::fs::metadata(&key).unwrap();
    let store_before = secret_store_entries();
    let needles = || std::iter::once(CONTAINER_SECRET).chain(CONTAINER_SECRET.lines());

    let run = fx.edo_env(&env, &["run", "//net_container_secret/build"]);
    let output = run.get_output().clone();
    run.success();
    // Every edo start wipes the log directory, so check the log first.
    let logs = fx.storage.join("logs");
    let log = std::fs::read_dir(&logs)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name().is_some_and(|name| {
                name.to_string_lossy()
                    .starts_with("net_container_secret_build")
            })
        })
        .expect("build log");
    let log = std::fs::read_to_string(log).unwrap();
    assert!(log.contains("attach-secret"), "{log}");
    assert!(log.contains("[REDACTED:k]"), "{log}");
    for needle in needles() {
        assert!(!log.contains(needle), "{needle:?} leaked into the log");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains(needle),
            "{needle:?} leaked to stderr"
        );
    }
    fx.edo_env(&env, &["run", "//net_container_secret/privileged"])
        .success();
    let out = fx.dir.path().join("out");
    fx.edo_env(
        &env,
        &[
            "checkout",
            "//net_container_secret/build",
            out.to_str().unwrap(),
        ],
    )
    .success();

    let mut sha = std::process::Command::new("sha256sum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    sha.stdin
        .take()
        .unwrap()
        .write_all(CONTAINER_SECRET.as_bytes())
        .unwrap();
    let expected = String::from_utf8(sha.wait_with_output().unwrap().stdout).unwrap();
    let expected = expected.split_whitespace().next().unwrap();
    let produced = find_entry(&out, "k.sha256").expect("k.sha256 must exist");
    assert_eq!(std::fs::read_to_string(produced).unwrap().trim(), expected);

    for needle in needles().filter(|needle| needle.len() > 16) {
        assert_eq!(
            find_bytes(fx.dir.path(), needle.as_bytes()),
            None,
            "{needle:?} leaked to disk"
        );
    }
    assert_eq!(
        secret_store_entries(),
        store_before,
        "materialized secrets must be removed"
    );

    let after = std::fs::metadata(&key).unwrap();
    assert_eq!(after.mode(), before.mode(), "host mode changed");
    assert_eq!(after.uid(), before.uid(), "host owner changed");
    assert_eq!(after.gid(), before.gid(), "host group changed");
}

/// First file, directory, or symlink named `name` anywhere under `root`.
fn find_entry(root: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            if entry.file_name() == name {
                return Some(path);
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            }
        }
    }
    None
}

#[test]
fn run_cargo_vendor_build() {
    let fx = copy_from(&net_fixtures_root(), "rust_src");
    fx.edo(&["run", "//rust_src/build"]).success();
}

#[test]
fn run_go_vendor_build() {
    let fx = copy_from(&net_fixtures_root(), "go_src");
    fx.edo(&["run", "//go_src/build"]).success();
}

/// Regression: changing `out` on a `kind = "remote"` source must
/// invalidate the cached manifest **and** reuse the existing blob (the
/// content-digest reference did not change, only the staging path did).
///
/// Asserts:
/// * two manifests carrying different `path_hints` values exist after run 2;
/// * the blob count for the remote `ref` digest is exactly 1.
#[test]
fn run_remote_source_out_change_reuses_blob() {
    let fx = copy_from(&net_fixtures_root(), "net_remote");
    let toml_path = fx.path.join("net_remote").join("edo.toml");

    fx.edo(&["run", "//net_remote/build"]).success();
    let blobs_after_first = count_blobs(&fx.storage);

    replace_toml_string_value(&toml_path, "out", "README", "docs/README");

    fx.edo(&["run", "//net_remote/build"]).success();

    // Two distinct source manifests, one per `out` value.
    let manifests = read_path_hints_by_prefix(&fx.storage, "octocat_Hello_World_master_README");
    assert!(
        manifests.len() >= 2,
        "expected at least two `octocat_Hello_World_master_README` manifests after `out` \
         change, got {manifests:?}"
    );
    let mut all_hints: Vec<String> = manifests.iter().flat_map(|m| m.values().cloned()).collect();
    all_hints.sort();
    assert!(
        all_hints.contains(&"README".to_string()) && all_hints.contains(&"docs/README".to_string()),
        "both `out` values must appear in path_hints, got {all_hints:?}"
    );

    // The remote source's blob is content-addressed by `ref`; the
    // `out` change must NOT have introduced a second copy. The
    // import transform writes its own output blob, so total blob
    // count for the second run should be `first + 1` (the new
    // `import` output), NOT `first + 2`.
    let blobs_after_second = count_blobs(&fx.storage);
    assert_eq!(
        blobs_after_second,
        blobs_after_first + 1,
        "remote blob must be reused on `out` change \
         (first={blobs_after_first}, second={blobs_after_second})"
    );
}

/// Regression: changing `out` on a `kind = "git"` source must invalidate
/// the cached manifest. Git sources are not blob-reused (their tar of the
/// working tree depends on commit + on-disk state), so we only assert
/// that the run still succeeds and that two distinct manifests exist.
#[test]
fn run_git_source_out_change_invalidates_manifest() {
    let fx = copy_from(&net_fixtures_root(), "net_git");
    let toml_path = fx.path.join("net_git").join("edo.toml");

    fx.edo(&["run", "//net_git/build"]).success();

    replace_toml_string_value(&toml_path, "out", ".", "src");

    fx.edo(&["run", "//net_git/build"]).success();

    // Git source manifests are named after the `url@ref` slug; the prefix
    // depends on the fixture URL. Look for any manifest containing
    // "Hello-World" (matches the `octocat/Hello-World` test repo) and
    // assert that the `out` field landed in `path_hints` for distinct
    // manifests.
    let path = fx.storage.join("storage").join("catalog.json");
    let raw = std::fs::read_to_string(&path).expect("catalog");
    let v: serde_json::Value = serde_json::from_str(&raw).expect("json");
    let manifests = v.get("manifests").and_then(|m| m.as_object()).unwrap();
    let git_hints: Vec<String> = manifests
        .iter()
        .filter(|(k, _)| k.contains("Hello_World"))
        .filter_map(|(_, m)| {
            m.get("config")
                .and_then(|c| c.get("path_hints"))
                .and_then(|p| p.as_object())
                .map(|obj| obj.values().filter_map(|v| v.as_str()).collect::<Vec<_>>())
                .map(|vs| vs.into_iter().map(|s| s.to_string()).collect::<Vec<_>>())
        })
        .flatten()
        .collect();
    assert!(
        git_hints.contains(&".".to_string()) && git_hints.contains(&"src".to_string()),
        "expected both `.` and `src` git path hints after `out` change, got {git_hints:?}"
    );
}
