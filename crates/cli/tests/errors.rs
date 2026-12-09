mod common;
use common::*;

#[test]
fn bad_address_nonzero_exit() {
    let fx = copy_fixture("hello_local");
    fx.edo(&["run", "//not-an-addr"]).failure();
}

#[test]
fn bad_toml_nonzero_exit() {
    let fx = copy_from(&error_fixtures_root(), "bad_toml");
    fx.edo(&["list"]).failure();
}

#[test]
fn unresolved_source_nonzero_exit() {
    let fx = copy_from(&error_fixtures_root(), "unresolved_source");
    fx.edo(&["list"]).failure();
}

#[test]
fn invalid_schema_is_rejected_during_loading() {
    for input in [
        "[source.src]\nkind = \"local\"\npath = \"x\"",
        "schema-version = \"99\"",
        "schema-version = \"1\"\n[transfrom.build]\nkind = \"script\"",
        "schema-version = \"1\"\n[cache.buid]\nkind = \"local\"",
        "schema-version = \"1\"\n[requires.gcc]\nkind = \"image\"\nat = \"*\"\nvendro = \"//v\"",
    ] {
        let fx = copy_fixture("hello_local");
        std::fs::write(fx.path.join("hello_local/edo.toml"), input).unwrap();
        fx.edo(&["list"])
            .failure()
            .stderr(predicates::str::contains("failed to deserialize toml"));
    }
}

#[test]
fn mounts_fail_closed_on_local_environment() {
    let fx = copy_from(&error_fixtures_root(), "local_mount");
    fx.edo(&["run", "//local_mount/build"])
        .failure()
        .stderr(predicates::str::contains(
            "this environment does not support attachments",
        ));
}

const LOCAL_SECRET: &str = "local-secret-value-0123456789";

/// A tmpfs runtime directory for edo's secret store, isolated per test.
fn runtime_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("edo-cli-test")
        .tempdir_in("/dev/shm")
        .unwrap()
}

fn secret_env(xdg: &tempfile::TempDir) -> [(&'static str, &std::ffi::OsStr); 2] {
    [
        ("EDO_TEST_SECRET", LOCAL_SECRET.as_ref()),
        ("XDG_RUNTIME_DIR", xdg.path().as_os_str()),
    ]
}

#[test]
fn secrets_fail_closed_on_default_local_environment() {
    let fx = copy_from(&error_fixtures_root(), "local_secret");
    let xdg = runtime_dir();
    fx.edo_env(&secret_env(&xdg), &["run", "//local_secret/default"])
        .failure()
        .stderr(predicates::str::contains(
            "this environment does not support secrets",
        ));
}

#[test]
fn secrets_are_accepted_by_a_local_farm_that_allows_them() {
    let fx = copy_from(&error_fixtures_root(), "local_secret");
    let xdg = runtime_dir();
    fx.edo_env(&secret_env(&xdg), &["run", "//local_secret/allowed"])
        .success();
    let out = fx.dir.path().join("out");
    fx.edo_env(
        &secret_env(&xdg),
        &["checkout", "//local_secret/allowed", out.to_str().unwrap()],
    )
    .success();
    assert_eq!(
        std::fs::read_to_string(out.join("k.sha256"))
            .unwrap()
            .trim(),
        sha256(LOCAL_SECRET),
        "`{{secrets.k}}` must name a readable file holding the value"
    );
    let configs = manifest_configs_by_prefix(&fx.storage, "local_secret_allowed");
    assert_eq!(configs.len(), 1, "{configs:?}");
    for config in configs.values() {
        assert_eq!(config["built-with-secrets"], serde_json::json!(true));
    }
    assert_eq!(
        find_bytes(fx.dir.path(), LOCAL_SECRET.as_bytes()),
        None,
        "secret value leaked to disk"
    );
    let store = xdg.path().join("edo").join("secrets");
    assert_eq!(
        std::fs::read_dir(&store).map_or(0, |dir| dir.count()),
        0,
        "materialized secrets must be removed"
    );
}

fn sha256(value: &str) -> String {
    use std::io::Write;
    let mut sha = std::process::Command::new("sha256sum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    sha.stdin
        .take()
        .unwrap()
        .write_all(value.as_bytes())
        .unwrap();
    let out = String::from_utf8(sha.wait_with_output().unwrap().stdout).unwrap();
    out.split_whitespace().next().unwrap().to_string()
}

/// The `unrelated` transform fails if it can see `EDO_TEST_SECRET`.
#[test]
fn env_secret_variables_are_hidden_from_other_transforms() {
    let fx = copy_from(&error_fixtures_root(), "local_secret");
    let xdg = runtime_dir();
    fx.edo_env(&secret_env(&xdg), &["run", "//local_secret/unrelated"])
        .success();
}

/// Without the secret, everything that does not run its transform works.
#[test]
fn secrets_are_read_only_when_their_transform_runs() {
    let fx = copy_from(&error_fixtures_root(), "local_secret");
    let xdg = runtime_dir();
    for args in [&["list"][..], &["run", "//local_secret/unrelated"]] {
        let mut c = fx.cmd();
        c.env_remove("EDO_TEST_SECRET")
            .env("XDG_RUNTIME_DIR", xdg.path())
            .arg("--storage")
            .arg(&fx.storage)
            .arg("--event-log=none")
            .args(args);
        c.assert().success();
    }
}

#[test]
fn missing_secret_env_var_is_a_config_error_naming_the_id() {
    let fx = copy_from(&error_fixtures_root(), "local_secret");
    let xdg = runtime_dir();
    let mut c = fx.cmd();
    c.env_remove("EDO_TEST_SECRET")
        .env("XDG_RUNTIME_DIR", xdg.path())
        .args(["--storage"])
        .arg(&fx.storage)
        .args(["--event-log=none", "run", "//local_secret/allowed"]);
    c.assert().failure().stderr(predicates::str::contains(
        "invalid secret \"k\": environment variable is not set",
    ));
}
