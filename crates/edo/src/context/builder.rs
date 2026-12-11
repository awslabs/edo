//! Project loading and build orchestration.
//!
//! This module contains [`Project`], which walks a directory tree for
//! `edo.toml` files, deserializes them into a [`Schema`], merges them under
//! their nested namespaces, runs vendor-backed dependency resolution
//! (writing/reading `edo.lock.json` along the way), and finally registers
//! the resulting caches, environments, sources, and transforms with the
//! [`Context`].
use sha2::{Digest, Sha256};
use snafu::{OptionExt, ResultExt};
use std::collections::HashMap;
use std::fs::read_dir;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{
    Context, ContextResult as Result,
    address::Addr,
    error,
    lock::{Action, FileLockStore, Lock, LockMode, LockState, LockStore, ProjectOptions},
    schema::Schema,
};
use crate::source::{Dependency, Resolver};

/// Intermediate representation of a loaded edo project.
///
/// Owns the merged [`Schema`] (built up from every `edo.toml` discovered
/// under the project root) and the absolute path to that root. Construct
/// it implicitly via [`Project::load`].
pub struct Project {
    project_path: PathBuf,
    schema: Schema,
}

impl Project {
    pub fn new<P: AsRef<Path>>(path: P) -> Self {
        trace!(
            subsystem = "context",
            component = "project",
            op = "init",
            "initializing project builder at {}",
            path.as_ref().display()
        );
        Self {
            project_path: path.as_ref().to_path_buf(),
            schema: Schema::default(),
        }
    }

    pub fn schema_mut(&mut self) -> &mut Schema {
        &mut self.schema
    }

    /// Computes a stable digest over the schema's `requires` table.
    ///
    /// Used to invalidate `edo.lock.json` when dependency declarations
    /// change. Only the requires table participates: changes to plugin
    /// configuration that don't affect resolution shouldn't invalidate
    /// resolved versions.
    pub fn requirements_digest(&self) -> Result<String> {
        let mut hasher = Sha256::new();
        let bytes = serde_json::to_vec(self.schema.requires()).context(error::SerializeSnafu)?;
        hasher.update(&bytes);
        let digest = hasher.finalize();
        Ok(base16::encode_lower(digest.as_slice()))
    }

    #[cfg(test)]
    fn calculate_digest(&self) -> Result<String> {
        self.requirements_digest()
    }

    /// Loads all `edo.toml` files under `path`, resolves dependencies, and
    /// registers plugins, environments, and transforms with the given
    /// [`Context`].
    ///
    /// `error_on_lock` maps to [`LockMode::Locked`] when set, otherwise
    /// [`LockMode::Auto`].
    pub async fn load<P: AsRef<Path>>(path: P, ctx: &Context, error_on_lock: bool) -> Result<()> {
        Self::load_with(path, ctx, Self::legacy_options(error_on_lock)).await
    }

    /// Like [`Project::load`], with explicit lock options.
    pub async fn load_with<P: AsRef<Path>>(
        path: P,
        ctx: &Context,
        opts: ProjectOptions,
    ) -> Result<()> {
        let mut schema = Schema::default();
        Self::walk(&Addr::default(), path.as_ref(), &mut schema)?;
        let mut project = Self {
            project_path: path.as_ref().to_path_buf(),
            schema,
        };
        project.build_with(ctx, opts).await?;
        Ok(())
    }

    fn legacy_options(error_on_lock: bool) -> ProjectOptions {
        ProjectOptions {
            mode: error_on_lock.into(),
            store: None,
        }
    }

    /// Recursively walks `directory`, parsing every `edo.toml` it finds and
    /// merging it into `schema` under the corresponding directory-derived
    /// namespace.
    fn walk(namespace: &Addr, directory: &Path, schema: &mut Schema) -> Result<()> {
        let read = read_dir(directory).context(error::IoSnafu)?;
        for entry in read {
            let entry = entry.context(error::IoSnafu)?;
            let path = entry.path();
            if path.is_file() && path.file_name().and_then(|x| x.to_str()) == Some("edo.toml") {
                info!(subsystem = "context", component = "project", op = "load", path = %path.display(), "loading project file");
                let toml_text = std::fs::read_to_string(&path).context(error::IoSnafu)?;
                let mut toml_schema: Schema =
                    toml::from_str(&toml_text).context(error::DeserializeSnafu)?;
                toml_schema.propagate();
                toml_schema.with_namespace(namespace);
                schema.merge(&toml_schema);
            } else if path.is_dir() {
                let dir_name = Addr::parse(path.file_name().and_then(|x| x.to_str()).unwrap())?;
                let addr = namespace.join(&dir_name);
                Self::walk(&addr, &path, schema)?;
            }
        }
        Ok(())
    }

    /// Resolves dependencies, registers plugins/environments/transforms, and
    /// writes the lock file when needed.
    pub async fn build(&mut self, ctx: &Context, error_on_lock: bool) -> Result<()> {
        self.build_with(ctx, Self::legacy_options(error_on_lock))
            .await
    }

    /// Like [`Project::build`], with explicit lock mode and store.
    pub async fn build_with(&mut self, ctx: &Context, opts: ProjectOptions) -> Result<()> {
        // Calculate the digest of the project configuration.
        let digest = self.requirements_digest()?;
        info!(
            subsystem = "context",
            component = "project",
            op = "resolution",
            "calculated digest to be {digest}"
        );
        ctx.add_config(self.schema.get_config());

        // Resolve all storage backends.
        for (name, element) in self.schema.get_source_caches() {
            let addr = Addr::parse(&format!("//edo-source-cache/{name}"))?;
            debug!(
                subsystem = "context",
                component = "project",
                op = "resolution",
                "adding source cache {addr}"
            );
            ctx.add_cache(&addr, element).await?;
        }
        if let Some(element) = self.schema.get_build_cache() {
            debug!(
                subsystem = "context",
                component = "project",
                op = "resolution",
                "registering build cache"
            );
            ctx.add_cache(&Addr::parse("//edo-build-cache")?, element)
                .await?;
        }
        if let Some(element) = self.schema.get_output_cache() {
            debug!(
                subsystem = "context",
                component = "project",
                op = "resolution",
                "registering output cache"
            );
            ctx.add_cache(&Addr::parse("//edo-output-cache")?, element)
                .await?;
        }

        let store: Arc<dyn LockStore> = opts.store.unwrap_or_else(|| {
            Arc::new(FileLockStore::new(self.project_path.join("edo.lock.json")))
        });
        let mode = opts.mode;
        // Update ignores any existing lock so a corrupt one can be repaired.
        let loaded = if mode == LockMode::Update {
            None
        } else {
            store.load().await?
        };
        let state = super::lock::classify(loaded.as_ref(), &digest, self.schema.requires());
        trace!(
            subsystem = "context",
            component = "project",
            op = "resolution",
            "lock state {state:?} in mode {mode}"
        );
        let action = super::lock::decide(mode, &state);
        let locked_reused = action == Action::Reuse;
        let lock = match (action, loaded) {
            (Action::Reuse, Some(lock)) => {
                crate::ui_info!(
                    subsystem = "context",
                    component = "project",
                    op = "resolution";
                    "no changes detected in project (digest {digest}), reusing lock resolution file"
                );
                let pending: Vec<_> = self.schema.requires().keys().cloned().collect();
                for addr in pending {
                    // classify guarantees every requirement is present.
                    let resolved = lock
                        .content()
                        .get(&addr)
                        .context(error::MalformedLockSnafu { addr: addr.clone() })?;
                    self.schema.add_source(&addr, resolved);
                }
                lock
            }
            (Action::Error, _) => {
                let location = store.describe();
                return match state {
                    LockState::Stale(missing) => error::DependencyChangeSnafu {
                        location,
                        mode,
                        missing,
                    }
                    .fail(),
                    _ => error::LockMissingSnafu { location, mode }.fail(),
                };
            }
            (Action::Resolve { store: persist }, loaded) => {
                if let (Some(old), LockState::Stale(missing)) = (loaded, &state) {
                    if old.digest() != digest {
                        crate::ui_info!(
                            subsystem = "context",
                            component = "project",
                            op = "resolution";
                            "project changed since lockfile was written ({} -> {}); re-resolving",
                            old.digest(),
                            digest
                        );
                    } else {
                        let addrs: Vec<String> = missing.iter().map(ToString::to_string).collect();
                        crate::ui_info!(
                            subsystem = "context",
                            component = "project",
                            op = "resolution";
                            "lockfile is missing entries for {}; re-resolving",
                            addrs.join(", ")
                        );
                    }
                }
                let lock = self.resolve(ctx, digest).await?;
                if persist {
                    store.store(&lock).await?;
                }
                lock
            }
            (Action::Reuse, None) => unreachable!("a fresh lock was loaded"),
        };

        // Resolve every embedded source map into concrete element references.
        self.schema.resolve_sources()?;

        for (addr, element) in self.schema.environments() {
            debug!(
                subsystem = "context",
                component = "project",
                op = "resolution",
                addr = %addr,
                "adding environment farm"
            );
            ctx.add_farm(element).await?;
        }

        for (addr, element) in self.schema.transforms() {
            debug!(
                subsystem = "context",
                component = "project",
                op = "resolution",
                addr = %addr,
                "adding transform"
            );
            ctx.add_transform(element).await?;
        }

        crate::summary!(
            path = self.project_path.as_path(),
            transforms = self.schema.transforms().len(),
            sources = self.schema.sources().len(),
            farms = self.schema.environments().len(),
            locked = locked_reused
        );
        // Published last so a failed load never exposes a lock.
        ctx.set_resolved_lock(lock);

        Ok(())
    }

    /// Runs vendor-backed resolution for every requirement, registering the
    /// resolved sources and returning the resulting lock.
    async fn resolve(&mut self, ctx: &Context, digest: String) -> Result<Lock> {
        let mut resolver = Resolver::default();
        let mut vendors = HashMap::new();
        for (addr, element) in self.schema.vendors() {
            let vendor = ctx.add_vendor(element).await?;
            vendors.insert(addr.to_string(), vendor.clone());
            info!(
                subsystem = "context",
                component = "project",
                op = "resolution",
                addr = %addr,
                "register vendor"
            );
            resolver.add_vendor(&addr.to_string(), vendor.clone());
        }
        // For every requires entry, build the resolver database and
        // register the dependency.
        let mut need_resolution = Vec::new();
        for (addr, requirement) in self.schema.requires() {
            debug!(
                subsystem = "context",
                component = "project",
                op = "resolution",
                addr = %addr,
                "needs resolution"
            );
            let dep = Dependency::new(addr, requirement, ctx).await?;
            resolver.build_db(dep.name.as_str()).await?;
            need_resolution.push(dep);
        }

        // resolvo runs synchronously off rayon; offload via spawn_blocking.
        trace!(
            subsystem = "context",
            component = "project",
            op = "resolution",
            "vendored dependency resolution"
        );
        let resolved = tokio::task::spawn_blocking(move || resolver.resolve(need_resolution))
            .await
            .context(error::ResolverJoinSnafu)??;

        let mut lock = Lock::new(digest);

        for (addr, (vendor_name, name, version)) in resolved.iter() {
            crate::ui_info!(
                subsystem = "context",
                component = "project",
                op = "resolution",
                id = addr;
                "resolved {addr} to {name}@{version} from vendor {vendor_name}"
            );
            let vendor = vendors
                .get(vendor_name)
                .context(error::MissingVendorSnafu { name: vendor_name })?;
            let resolved = vendor.resolve(name, version).await?;
            lock.content_mut().insert(addr.clone(), resolved.clone());
            self.schema.add_source(addr, &resolved);
        }
        Ok(lock)
    }
}

#[cfg(test)]
mod tests {
    //! Tests for project loading, dependency resolution, and lock digests.
    use super::*;
    use tempfile::TempDir;

    fn addr(s: &str) -> Addr {
        Addr::parse(s).unwrap()
    }

    fn write_edo_toml(dir: &Path, content: &str) {
        std::fs::write(
            dir.join("edo.toml"),
            format!("schema-version = \"1\"\n{content}"),
        )
        .expect("write edo.toml");
    }

    fn empty_project(path: &Path) -> Project {
        Project {
            project_path: path.to_path_buf(),
            schema: Schema::default(),
        }
    }

    /// Builds a `Project` whose schema contains a single `[requires.<addr>]`
    /// entry, by deserializing a tiny TOML document. Going through TOML
    /// avoids depending on the schema's private fields.
    fn project_with_require(path: &Path, addr: Addr, kind: &str, at: &str) -> Project {
        let toml_str = format!(
            "schema-version = \"1\"\n[requires.\"{addr}\"]\nkind = \"{kind}\"\nat = \"{at}\"\n",
        );
        let schema: Schema = toml::from_str(&toml_str).unwrap();
        assert!(schema.requires().contains_key(&addr));
        Project {
            project_path: path.to_path_buf(),
            schema,
        }
    }

    // ── Project::calculate_digest tests ──────────────────────────────────────

    /// The digest is non-empty and contains only lowercase hex characters.
    #[test]
    fn calculate_digest_is_lowercase_hex() {
        let dir = TempDir::new().unwrap();
        let project = project_with_require(dir.path(), addr("//x"), "image", "=1.0.0");
        let digest = project.calculate_digest().expect("digest ok");
        assert!(!digest.is_empty(), "digest must be non-empty");
        assert!(
            digest.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
            "digest must be lowercase hex, got: {digest}",
        );
    }

    /// An empty `requires` table still produces a stable digest.
    #[test]
    fn calculate_digest_empty_requires_is_stable() {
        let dir = TempDir::new().unwrap();
        let p = empty_project(dir.path());
        let d1 = p.calculate_digest().unwrap();
        let d2 = p.calculate_digest().unwrap();
        assert_eq!(d1, d2);
    }

    /// The same `requires` content always produces the same digest.
    #[test]
    fn calculate_digest_stable_for_same_input() {
        let dir = TempDir::new().unwrap();
        let p1 = project_with_require(dir.path(), addr("//x"), "image", "=1.0.0");
        let p2 = project_with_require(dir.path(), addr("//x"), "image", "=1.0.0");
        assert_eq!(
            p1.calculate_digest().unwrap(),
            p2.calculate_digest().unwrap()
        );
    }

    /// Different version requirements produce different digests.
    #[test]
    fn calculate_digest_changes_with_version_req() {
        let dir = TempDir::new().unwrap();
        let p1 = project_with_require(dir.path(), addr("//x"), "image", "=1.0.0");
        let p2 = project_with_require(dir.path(), addr("//x"), "image", "=2.0.0");
        assert_ne!(
            p1.calculate_digest().unwrap(),
            p2.calculate_digest().unwrap()
        );
    }

    /// Different kinds produce different digests.
    #[test]
    fn calculate_digest_changes_with_kind() {
        let dir = TempDir::new().unwrap();
        let p1 = project_with_require(dir.path(), addr("//x"), "image", "=1.0.0");
        let p2 = project_with_require(dir.path(), addr("//x"), "git", "=1.0.0");
        assert_ne!(
            p1.calculate_digest().unwrap(),
            p2.calculate_digest().unwrap()
        );
    }

    // ── Project::walk tests ───────────────────────────────────────────────────

    /// `walk` collects elements from the root and a subdirectory, with each
    /// nested file's addresses re-rooted under the directory name.
    #[test]
    fn walk_collects_edo_toml_from_subdirs() {
        let dir = TempDir::new().unwrap();
        let root_content = "[source.\"//a\"]\nkind = \"local\"\npath = \"x\"\n";
        write_edo_toml(dir.path(), root_content);

        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let sub_content = "[source.\"b\"]\nkind = \"local\"\npath = \"y\"\n";
        write_edo_toml(&sub, sub_content);

        let mut schema = Schema::default();
        Project::walk(&Addr::default(), dir.path(), &mut schema).expect("walk ok");

        assert!(
            schema.sources().contains_key(&addr("//a")),
            "schema must contain the absolute root source",
        );
        assert!(
            schema.sources().contains_key(&addr("sub/b")),
            "schema must contain the namespaced subdirectory source",
        );
    }

    /// `walk` on an empty directory succeeds and adds nothing.
    #[test]
    fn walk_empty_directory_is_ok() {
        let dir = TempDir::new().unwrap();
        let mut schema = Schema::default();
        Project::walk(&Addr::default(), dir.path(), &mut schema).expect("walk ok");
        assert!(schema.sources().is_empty(), "schema must be empty");
    }

    /// `walk` ignores non-`edo.toml` files.
    #[test]
    fn walk_skips_non_edo_toml_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("other.toml"),
            "[source.\"//x\"]\nkind = \"local\"\npath=\"y\"\n",
        )
        .unwrap();
        let mut schema = Schema::default();
        Project::walk(&Addr::default(), dir.path(), &mut schema).expect("walk ok");
        assert!(schema.sources().is_empty(), "schema must be empty");
    }

    /// `walk` surfaces malformed TOML as a `Deserialize` error.
    #[test]
    fn walk_malformed_toml_errors() {
        let dir = TempDir::new().unwrap();
        write_edo_toml(dir.path(), "this is = not = valid");
        let mut schema = Schema::default();
        let result = Project::walk(&Addr::default(), dir.path(), &mut schema);
        assert!(
            matches!(result, Err(error::ContextError::Deserialize { .. })),
            "expected Deserialize error, got: {result:?}",
        );
    }

    #[test]
    fn calculate_digest_frames_fields() {
        let dir = TempDir::new().unwrap();
        let left = project_with_require(dir.path(), addr("//x"), "ab", "=1.0.0");
        let right = project_with_require(dir.path(), addr("//xa"), "b", "=1.0.0");
        assert_ne!(
            left.calculate_digest().unwrap(),
            right.calculate_digest().unwrap()
        );
    }

    #[test]
    fn calculate_digest_includes_vendor() {
        let dir = TempDir::new().unwrap();
        let left = project_with_require(dir.path(), addr("//x"), "image", "=1.0.0");
        let mut right = project_with_require(dir.path(), addr("//x"), "image", "=1.0.0");
        right.schema = toml::from_str("schema-version = \"1\"\n[requires.x]\nkind = \"image\"\nat = \"=1.0.0\"\nvendor = \"//private\"").unwrap();
        assert_ne!(
            left.calculate_digest().unwrap(),
            right.calculate_digest().unwrap()
        );
    }

    #[test]
    fn calculate_digest_ignores_declaration_order() {
        let dir = TempDir::new().unwrap();
        let a = "[requires.a]\nkind = \"image\"\nat = \"*\"\n";
        let b = "[requires.b]\nkind = \"git\"\nat = \"*\"\n";
        let project = |entries| Project {
            project_path: dir.path().to_path_buf(),
            schema: toml::from_str(&format!("schema-version = \"1\"\n{entries}")).unwrap(),
        };
        assert_eq!(
            project(format!("{a}{b}")).calculate_digest().unwrap(),
            project(format!("{b}{a}")).calculate_digest().unwrap()
        );
    }

    use crate::context::lock::MemoryLockStore;
    use crate::context::{Config, Element, FromElementNoContext, Registry};
    use crate::scheduler::Scheduler;
    use crate::source::{MockVendorImpl, Vendor};
    use crate::storage::{Backend, LocalBackend, Storage};
    use std::collections::{BTreeMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Builds a `Context` rooted at a fresh temp dir with a `test` vendor
    /// kind registered. The returned counter tracks vendor factory calls;
    /// each factory call expects exactly one `resolve`.
    async fn test_context() -> (Context, TempDir, Arc<AtomicUsize>) {
        let dir = TempDir::new().unwrap();
        let config = Config::default();
        let local = LocalBackend::new(
            &Element::builder()
                .addr(addr("//edo-local-cache"))
                .kind("local")
                .config(BTreeMap::from([(
                    "path".into(),
                    serde_json::json!(dir.path().join("storage")),
                )]))
                .build(),
            &config,
        )
        .await
        .unwrap();
        let ctx = Context {
            project_dir: dir.path().to_path_buf(),
            config: config.clone(),
            storage: Storage::init(&Backend::new(local)).await.unwrap(),
            log: crate::context::logmgr::test_support::shared_log_manager().await,
            scheduler: Scheduler::new(&dir.path().join("env"), &config)
                .await
                .unwrap(),
            registry: Registry::default(),
            farms: Arc::default(),
            transforms: Arc::default(),
            args: HashMap::default(),
            cancellation: tokio_util::sync::CancellationToken::new(),
            resolved_lock: Arc::default(),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        ctx.registry().register_vendor(
            "test",
            Arc::new(move |_: Element, _: Context| {
                count.fetch_add(1, Ordering::SeqCst);
                async {
                    let mut vendor = MockVendorImpl::new();
                    vendor
                        .expect_get_options()
                        .with(mockall::predicate::eq("pkg"))
                        .times(1)
                        .returning(|_| {
                            Ok(HashSet::from([
                                semver::Version::new(1, 0, 0),
                                semver::Version::new(2, 0, 0),
                            ]))
                        });
                    vendor.expect_get_dependencies().returning(|_, _| Ok(None));
                    vendor.expect_resolve().times(1).returning(|_, version| {
                        Ok(Element::builder()
                            .addr(Addr::default())
                            .kind("local")
                            .config(BTreeMap::from([(
                                "version".into(),
                                serde_json::json!(version.to_string()),
                            )]))
                            .build())
                    });
                    Ok(Vendor::new(vendor))
                }
            }),
        );
        (ctx, dir, calls)
    }

    fn vendored_project(path: &Path, version: &str) -> Project {
        let schema = format!(
            r#"schema-version = "1"
[vendor.private]
kind = "test"
[requires.pkg]
kind = "local"
at = "={version}"
vendor = "//private"
"#
        );
        let mut project = Project {
            project_path: path.to_path_buf(),
            schema: toml::from_str(&schema).unwrap(),
        };
        project.schema.propagate();
        project
    }

    fn opts(mode: LockMode, store: &MemoryLockStore) -> ProjectOptions {
        ProjectOptions {
            mode,
            store: Some(Arc::new(store.clone())),
        }
    }

    /// A lock that is fresh for `vendored_project(_, version)`.
    fn fresh_lock(dir: &Path, version: &str) -> Lock {
        let digest = vendored_project(dir, version)
            .requirements_digest()
            .unwrap();
        let mut lock = Lock::new(digest);
        lock.content_mut().insert(
            addr("pkg"),
            Element::builder()
                .addr(addr("pkg"))
                .kind("local")
                .config(BTreeMap::from([(
                    "version".into(),
                    serde_json::json!(version),
                )]))
                .build(),
        );
        lock
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn changed_requirement_refreshes_sources_and_lock() {
        let (ctx, dir, calls) = test_context().await;
        let project = |version: &str| vendored_project(dir.path(), version);
        let mut first = project("1.0.0");
        let dependency =
            Dependency::new(&addr("pkg"), &first.schema.requires()[&addr("pkg")], &ctx)
                .await
                .unwrap();
        assert_eq!(dependency.vendor.as_deref(), Some("//private"));
        first.build(&ctx, false).await.unwrap();
        assert_eq!(
            first.schema.sources()[&addr("pkg")].config["version"],
            "1.0.0"
        );
        let mut changed = project("2.0.0");
        assert!(matches!(
            changed.build(&ctx, true).await,
            Err(error::ContextError::DependencyChange { .. })
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        changed.build(&ctx, false).await.unwrap();
        assert_eq!(
            changed.schema.sources()[&addr("pkg")].config["version"],
            "2.0.0"
        );
        let lock: Lock =
            serde_json::from_slice(&std::fs::read(dir.path().join("edo.lock.json")).unwrap())
                .unwrap();
        assert_eq!(lock.digest(), changed.calculate_digest().unwrap());
        assert_eq!(lock.content()[&addr("pkg")].config["version"], "2.0.0");
        let mut reused = project("2.0.0");
        reused.build(&ctx, true).await.unwrap();
        assert_eq!(
            reused.schema.sources()[&addr("pkg")].config["version"],
            "2.0.0"
        );
        assert_eq!(reused.schema.sources()[&addr("pkg")].addr, addr("pkg"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn read_only_without_lock_resolves_without_storing() {
        let (ctx, dir, calls) = test_context().await;
        let store = MemoryLockStore::new();
        let mut project = vendored_project(dir.path(), "1.0.0");
        project
            .build_with(&ctx, opts(LockMode::ReadOnly, &store))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            project.schema.sources()[&addr("pkg")].config["version"],
            "1.0.0"
        );
        assert!(store.get().is_none());
        assert_eq!(store.stores(), 0);
        assert!(!dir.path().join("edo.lock.json").exists());
        assert!(ctx.resolved_lock().is_some());
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn frozen_without_lock_fails_without_vendor() {
        let (ctx, dir, calls) = test_context().await;
        let store = MemoryLockStore::new();
        let result = vendored_project(dir.path(), "1.0.0")
            .build_with(&ctx, opts(LockMode::Frozen, &store))
            .await;
        assert!(
            matches!(
                &result,
                Err(error::ContextError::LockMissing { location, mode: LockMode::Frozen })
                    if location == "memory"
            ),
            "{result:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(store.stores(), 0);
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn fresh_seeded_lock_is_reused_without_vendor() {
        let (ctx, dir, calls) = test_context().await;
        for mode in [
            LockMode::Locked,
            LockMode::Frozen,
            LockMode::Auto,
            LockMode::ReadOnly,
        ] {
            let store = MemoryLockStore::with_lock(fresh_lock(dir.path(), "1.0.0"));
            let mut project = vendored_project(dir.path(), "1.0.0");
            project.build_with(&ctx, opts(mode, &store)).await.unwrap();
            assert_eq!(
                project.schema.sources()[&addr("pkg")].config["version"],
                "1.0.0",
                "{mode}"
            );
            assert_eq!(store.stores(), 0, "{mode}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn update_resolves_and_stores_once() {
        let (ctx, dir, calls) = test_context().await;
        let store = MemoryLockStore::with_lock(fresh_lock(dir.path(), "1.0.0"));
        let mut project = vendored_project(dir.path(), "1.0.0");
        project
            .build_with(&ctx, opts(LockMode::Update, &store))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.stores(), 1);
        assert!(!dir.path().join("edo.lock.json").exists());
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn failed_load_does_not_publish_resolved_lock() {
        let (ctx, dir, _) = test_context().await;
        let store = MemoryLockStore::new();
        let mut project = vendored_project(dir.path(), "1.0.0");
        let broken: Schema =
            toml::from_str("schema-version = \"1\"\n[transform.broken]\nkind = \"nonexistent\"")
                .unwrap();
        project.schema.merge(&broken);
        let result = project.build_with(&ctx, opts(LockMode::Auto, &store)).await;
        assert!(result.is_err());
        assert!(ctx.resolved_lock().is_none());
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn resolved_lock_matches_between_resolve_and_reuse() {
        let (ctx, dir, calls) = test_context().await;
        let store = MemoryLockStore::new();
        vendored_project(dir.path(), "1.0.0")
            .build_with(&ctx, opts(LockMode::Auto, &store))
            .await
            .unwrap();
        let resolved = serde_json::to_value(ctx.resolved_lock().unwrap()).unwrap();
        vendored_project(dir.path(), "1.0.0")
            .build_with(&ctx, opts(LockMode::Locked, &store))
            .await
            .unwrap();
        let reused = serde_json::to_value(ctx.resolved_lock().unwrap()).unwrap();
        assert_eq!(resolved, reused);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.stores(), 1);
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn locked_stale_error_names_store_and_mode() {
        let (ctx, dir, calls) = test_context().await;
        let store = MemoryLockStore::with_lock(fresh_lock(dir.path(), "1.0.0"));
        let err = vendored_project(dir.path(), "2.0.0")
            .build_with(&ctx, opts(LockMode::Locked, &store))
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains(&store.describe()), "{message}");
        assert!(message.contains("mode=locked"), "{message}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial(log_manager)]
    async fn lock_missing_entry_is_stale() {
        let (ctx, dir, calls) = test_context().await;
        let mut lock = fresh_lock(dir.path(), "1.0.0");
        lock.content_mut().clear();
        let store = MemoryLockStore::with_lock(lock);
        let err = vendored_project(dir.path(), "1.0.0")
            .build_with(&ctx, opts(LockMode::Frozen, &store))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, error::ContextError::DependencyChange { missing, .. } if missing == &[addr("pkg")]),
            "{err:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
