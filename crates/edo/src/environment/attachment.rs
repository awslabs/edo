//! Host resources attached to an environment before it is started.

use super::EnvResult;
use super::error;
use super::secret::Secret;
use snafu::ensure;
use std::path::{Component, Path, PathBuf};

/// A read-only mount of a host path into an environment.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Mount {
    /// Absolute host path (file or directory). Must exist at attach time.
    pub source: PathBuf,
    /// Absolute path inside the environment.
    pub target: PathBuf,
}

/// A host resource attached to an environment before it is started.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum Attachment {
    /// Mount a host path read-only at a fixed target path.
    Mount(Mount),
    /// Make a secret available read-only at [`Secret::target`].
    Secret(Secret),
}

fn check_path(path: &Path) -> EnvResult<()> {
    ensure!(path.is_absolute(), error::MountNotAbsoluteSnafu { path });
    ensure!(
        !path.components().any(|c| c == Component::ParentDir),
        error::MountTraversalSnafu { path }
    );
    // Runtimes parse `--mount` as CSV, so these would split or requote fields.
    ensure!(
        !path
            .to_string_lossy()
            .chars()
            .any(|c| c == ',' || c == '"' || c.is_control()),
        error::MountInvalidCharacterSnafu { path }
    );
    Ok(())
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Validates `new` mounts against already attached `existing` mounts and the
/// environment's `reserved` paths. Targets may not overlap a reserved path or
/// each other.
pub fn validate_mounts(existing: &[Mount], new: &[Mount], reserved: &[&Path]) -> EnvResult<()> {
    let mut targets: Vec<&Path> = existing.iter().map(|m| m.target.as_path()).collect();
    for mount in new {
        check_path(&mount.source)?;
        check_path(&mount.target)?;
        ensure!(
            mount.source.exists(),
            error::MountSourceMissingSnafu {
                path: &mount.source
            }
        );
        let target = mount.target.as_path();
        for reserved in reserved {
            ensure!(
                !overlaps(target, reserved),
                error::MountTargetReservedSnafu {
                    target,
                    reserved: *reserved
                }
            );
        }
        for other in &targets {
            ensure!(
                !overlaps(target, other),
                error::MountTargetConflictSnafu {
                    target,
                    other: *other
                }
            );
        }
        targets.push(target);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::EnvironmentError;

    fn mount(source: &Path, target: &str) -> Mount {
        Mount {
            source: source.to_path_buf(),
            target: PathBuf::from(target),
        }
    }

    fn validate(existing: &[Mount], new: &[Mount]) -> EnvResult<()> {
        validate_mounts(existing, new, &[Path::new("/root"), Path::new("/tmp")])
    }

    fn host() -> tempfile::NamedTempFile {
        tempfile::NamedTempFile::new().unwrap()
    }

    #[test]
    fn accepts_valid_mounts() {
        let f = host();
        validate(&[], &[mount(f.path(), "/opt/a"), mount(f.path(), "/opt/b")]).unwrap();
    }

    #[test]
    fn rejects_relative_paths() {
        let f = host();
        assert!(matches!(
            validate(&[], &[mount(f.path(), "opt/a")]),
            Err(EnvironmentError::MountNotAbsolute { .. })
        ));
        assert!(matches!(
            validate(&[], &[mount(Path::new("rel/tool"), "/opt/a")]),
            Err(EnvironmentError::MountNotAbsolute { .. })
        ));
    }

    #[test]
    fn rejects_traversal() {
        let f = host();
        assert!(matches!(
            validate(&[], &[mount(f.path(), "/opt/../root/x")]),
            Err(EnvironmentError::MountTraversal { .. })
        ));
    }

    #[test]
    fn rejects_csv_metacharacters() {
        let f = host();
        for target in [
            "/opt/tool,v1",
            "/opt/x,dst=/root/build-root",
            "/opt/\"x",
            "/opt/a\nb",
        ] {
            assert!(
                matches!(
                    validate(&[], &[mount(f.path(), target)]),
                    Err(EnvironmentError::MountInvalidCharacter { .. })
                ),
                "{target:?} should be rejected"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("tool,v1.sh");
        std::fs::write(&source, b"").unwrap();
        assert!(matches!(
            validate(&[], &[mount(&source, "/opt/a")]),
            Err(EnvironmentError::MountInvalidCharacter { .. })
        ));
    }

    #[test]
    fn rejects_missing_source() {
        assert!(matches!(
            validate(&[], &[mount(Path::new("/nonexistent/edo/tool"), "/opt/a")]),
            Err(EnvironmentError::MountSourceMissing { .. })
        ));
    }

    #[test]
    fn rejects_reserved_targets() {
        let f = host();
        for target in ["/root", "/root/bin/tool", "/tmp", "/tmp/x", "/"] {
            assert!(
                matches!(
                    validate(&[], &[mount(f.path(), target)]),
                    Err(EnvironmentError::MountTargetReserved { .. })
                ),
                "{target} should be reserved"
            );
        }
        // A sibling sharing a string prefix is not inside the reserved path.
        validate(&[], &[mount(f.path(), "/tmpfoo")]).unwrap();
    }

    #[test]
    fn rejects_duplicate_and_nested_targets() {
        let f = host();
        for (a, b) in [("/opt/a", "/opt/a"), ("/opt", "/opt/a"), ("/opt/a", "/opt")] {
            assert!(matches!(
                validate(&[], &[mount(f.path(), a), mount(f.path(), b)]),
                Err(EnvironmentError::MountTargetConflict { .. })
            ));
            assert!(matches!(
                validate(&[mount(f.path(), a)], &[mount(f.path(), b)]),
                Err(EnvironmentError::MountTargetConflict { .. })
            ));
        }
    }
}
