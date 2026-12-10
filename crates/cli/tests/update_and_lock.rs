mod common;
use common::*;

#[test]
fn update_writes_lockfile() {
    let fx = copy_fixture("hello_local");
    assert!(!fx.lock_path().exists(), "no lockfile before update");
    fx.edo(&["update"]).success();
    assert!(
        fx.lock_path().exists(),
        "edo update must create edo.lock.json at {}",
        fx.lock_path().display(),
    );
}

#[test]
fn run_is_locked_after_update() {
    let fx = copy_fixture("hello_local");
    fx.edo(&["update"]).success();

    // `calculate_digest` in `crates/edo/src/context/builder.rs` only hashes
    // `[requires]` entries, which this offline fixture does not have. To
    // trigger the `DependencyChange` error on a locked run we directly
    // corrupt the recorded digest — this is exactly the state a user would
    // land in if their dependency graph changed after the lock was written.
    let lock_body = std::fs::read_to_string(fx.lock_path()).unwrap();
    let mut lock: serde_json::Value = serde_json::from_str(&lock_body).unwrap();
    lock["digest"] = serde_json::Value::String("tampered".into());
    std::fs::write(fx.lock_path(), serde_json::to_string(&lock).unwrap()).unwrap();

    fx.edo(&["run", "//hello_local/emit"]).failure();
}

#[test]
fn update_without_edits_then_run_ok() {
    let fx = copy_fixture("hello_local");
    fx.edo(&["update"]).success();
    fx.edo(&["run", "//hello_local/emit"]).success();
    // Running again without edits must remain successful.
    fx.edo(&["run", "//hello_local/emit"]).success();
}

#[test]
fn update_refreshes_mismatching_lock() {
    let fx = copy_fixture("hello_local");
    fx.edo(&["update"]).success();
    let original: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fx.lock_path()).unwrap()).unwrap();
    let mut stale = original.clone();
    stale["digest"] = serde_json::json!("stale");
    std::fs::write(fx.lock_path(), serde_json::to_vec(&stale).unwrap()).unwrap();
    fx.edo(&["update"]).success();
    let refreshed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fx.lock_path()).unwrap()).unwrap();
    assert_eq!(refreshed, original);
    fx.edo(&["run", "//hello_local/emit"]).success();
}

#[test]
fn custom_lock_file_is_honored() {
    let fx = copy_fixture("hello_local");
    fx.edo(&["--lock-file", "custom/x.json", "update"])
        .success();
    assert!(fx.path.join("custom/x.json").exists());
    assert!(!fx.lock_path().exists(), "project root must stay untouched");
    fx.edo(&[
        "--lock-file",
        "custom/x.json",
        "--lock-mode",
        "frozen",
        "run",
        "//hello_local/emit",
    ])
    .success();
    assert!(!fx.lock_path().exists());
}

#[test]
fn frozen_without_lock_fails() {
    let fx = copy_fixture("hello_local");
    fx.edo(&["--lock-mode", "frozen", "run", "//hello_local/emit"])
        .failure()
        .stderr(predicates::str::contains("mode=frozen"));
    assert!(!fx.lock_path().exists());
}

#[test]
fn read_only_run_creates_no_lock() {
    let fx = copy_fixture("hello_local");
    fx.edo(&["--lock-mode", "read-only", "run", "//hello_local/emit"])
        .success();
    assert!(!fx.lock_path().exists());
}

#[test]
fn invalid_lock_mode_is_rejected() {
    let fx = copy_fixture("hello_local");
    fx.edo(&["--lock-mode", "bogus", "update"]).failure();
}

#[test]
fn update_repairs_corrupt_lock() {
    let fx = copy_fixture("hello_local");
    std::fs::write(fx.lock_path(), b"").unwrap();
    fx.edo(&["run", "//hello_local/emit"])
        .failure()
        .stderr(predicates::str::contains(
            fx.lock_path().display().to_string(),
        ));
    fx.edo(&["update"]).success();
    fx.edo(&["run", "//hello_local/emit"]).success();
}

#[test]
fn update_rejects_lock_mode() {
    let fx = copy_fixture("hello_local");
    fx.edo(&["--lock-mode", "update", "list"]).failure();
    fx.edo(&["--lock-mode", "auto", "update"])
        .failure()
        .stderr(predicates::str::contains("--lock-mode cannot be used"));
    assert!(!fx.lock_path().exists());
}

#[test]
fn stale_hint_keeps_custom_lock_file() {
    let fx = copy_fixture("hello_local");
    fx.edo(&["--lock-mode", "frozen", "--lock-file", "c.json", "list"])
        .failure()
        .stderr(predicates::str::contains(
            "run `edo --lock-file c.json update`",
        ));
}
