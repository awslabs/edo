# Edo Environment Component - Detailed Design

## 1. Overview

The Environment component is one of Edo's four core architectural pillars
(alongside Storage, Source, and Transform). It provides flexible, pluggable
control over **where** and **how** build commands execute, enabling precise
environment configuration while maintaining reproducibility.

Concretely, a declarative `[environment.<name>]` TOML section registers a
**Farm** on the `Context`. When the `Scheduler` reaches a transform node, it
asks the transform for its `environment()` address, looks up the Farm, and
calls `Farm::create(...)` to obtain an `Environment` handle for the duration
of that single transform.

## 2. Core Responsibilities

1. **Environment Management** — creating, configuring, and tearing down build
   environments per transform invocation.
2. **Isolation Control** — providing configurable isolation between the build
   and the host system (e.g. container farms).
3. **File System Operations** — reading, writing, unpacking, and directory
   manipulation inside an environment.
4. **Command Execution** — running shell commands or pre-composed `Command`
   builders inside the environment.
5. **Platform Abstraction** — a single interface across host and container
   backends (Docker / Podman / Finch).

## 3. Component Architecture

### 3.1 Configuration (TOML)

Environments and farms are declared with `[environment.<name>]` tables keyed
by `kind`. Builtin kinds dispatched by `CorePlugin` are **`local`** and
**`container`**:

```toml
# A container-based build farm backed by an image source
[environment.gcc]
kind   = "container"
source = ["//hello_oci/gcc"]
# optional: pin the container runtime binary; default is auto-detect
# runtime = "podman"
# user    = "root"
```

Anything else (e.g. a chroot/bubblewrap/remote farm) is not built in.

There is also a reserved auto-registered farm at `//default` that the CLI
installs at startup (see `crates/edo/src/cmd/mod.rs`):

```rust
ctx.add_farm(
    &Addr::parse("//default").unwrap(),
    &Node::new_definition("environment", "local", "default", BTreeMap::new()),
).await?;
```

Transforms that do not specify `environment = "//..."` get this default local
farm.

### 3.2 Key Abstractions

#### 3.2.1 `Farm` trait

A `Farm` is a factory for `Environment` handles. One Farm is registered per
`[environment.<name>]` section; `create` is called per transform node.

```rust
#[async_trait]
pub trait Farm {
    /// One-time initialization for this farm (e.g. pull a base image).
    async fn setup(&self, log: &Log, storage: &Storage) -> EnvResult<()>;

    /// Create a fresh environment rooted at `path`.
    async fn create(&self, log: &Log, path: &Path) -> EnvResult<Environment>;
}
```

Declared with the `arc_handle` macro: implementations write `FarmImpl`, wrap
with `Farm::new(impl)`, and the resulting handle is `Clone + Send + Sync`.

#### 3.2.2 `Environment` trait

Full definition in `crates/edo-core/src/environment/mod.rs`. Its methods fall
into four groups:

```rust
#[async_trait]
pub trait Environment {
    // Path / filesystem
    async fn expand(&self, path: &Path) -> EnvResult<PathBuf>;
    async fn create_dir(&self, path: &Path) -> EnvResult<()>;
    async fn write(&self, path: &Path, reader: Reader) -> EnvResult<()>;
    async fn unpack(&self, path: &Path, reader: Reader) -> EnvResult<()>;
    async fn read(&self, path: &Path, writer: Writer) -> EnvResult<()>;

    // Env vars
    async fn set_env(&self, key: &str, value: &str) -> EnvResult<()>;
    async fn get_env(&self, key: &str) -> Option<String>;

    // Lifecycle
    async fn setup(&self, log: &Log, storage: &Storage) -> EnvResult<()>;
    async fn attach(&self, log: &Log, attachments: &[Attachment]) -> EnvResult<()>; // defaulted, see 5.3.1
    async fn up(&self, log: &Log) -> EnvResult<()>;
    async fn down(&self, log: &Log) -> EnvResult<()>;
    async fn clean(&self, log: &Log) -> EnvResult<()>;

    // Execution
    async fn cmd(&self, log: &Log, id: &Id, path: &Path, command: &str) -> EnvResult<bool>;
    async fn run(&self, log: &Log, id: &Id, path: &Path, command: &Command) -> EnvResult<bool>;
    fn shell(&self, path: &Path) -> EnvResult<()>;
}

impl Environment {
    /// Start building a deferred `Command` bound to this environment.
    pub fn defer_cmd(&self, log: &Log, id: &Id) -> Command;
}
```

Typical lifecycle driven by the `Scheduler`:

```
Farm::create(log, workdir)
    → Environment::setup(log, storage)
    → Environment::attach(log, transform.attachments(ctx))
    → Environment::up(log)
    → (write / unpack / set_env / cmd / run / read)*
    → Environment::down(log)
    → Environment::clean(log)
```

#### 3.2.3 `Command` — deferred build command

`Command` (in `crates/edo-core/src/environment/command.rs`) is a scriptable
builder returned from `Environment::defer_cmd(log, id)`. It accumulates a
shell script (interpreter `bash` by default) with Handlebars variable
substitution, then emits it through `Environment::run` via `send`.

```rust
#[derive(Clone)]
pub struct Command {
    id: Id,
    env: Environment,
    log: Log,
    interpreter: String,
    commands: Vec<String>,
    variables: HashMap<String, String>,
}

impl Command {
    pub fn new(log: &Log, id: &Id, env: &Environment) -> Self { /* ... */ }

    pub fn set_interpreter(&mut self, interpreter: &str);
    pub fn set(&mut self, key: &str, value: &str) -> EnvResult<()>;

    pub fn chdir(&mut self, path: &str) -> EnvResult<()>;
    pub fn pushd(&mut self, path: &str) -> EnvResult<()>;
    pub fn popd(&mut self);

    pub async fn create_dir(&mut self, path: &str) -> EnvResult<()>;
    pub async fn create_named_dir(&mut self, key: &str, path: &str) -> EnvResult<()>;
    pub async fn remove_dir(&mut self, path: &str) -> EnvResult<()>;
    pub async fn remove_file(&mut self, path: &str) -> EnvResult<()>;
    pub async fn mv(&mut self, from: &str, to: &str) -> EnvResult<()>;
    pub async fn copy(&mut self, from: &str, to: &str) -> EnvResult<()>;

    pub async fn run(&mut self, cmd: &str) -> EnvResult<()>;
    pub async fn send(&self, path: &str) -> EnvResult<()>;
}
```

Key points:

- **Command aggregation** — builds up a sequence executed as one script.
- **Handlebars templating** — `{{var}}` references substituted against
  `variables`. Script transforms observe at least `{{install-root}}` and
  `{{build-root}}`.
- **Environment-bound** — every `Command` carries the `Environment` and `Log`
  it will eventually execute under via `send`.

> There is **no** `NetworkAccess` enum or resource-limit struct in the current
> core. Network and resource policy, if needed, are handled by the
> implementation of a specific Farm (e.g. flags passed to the container CLI)
> or left to future extensions.

### 3.3 Component Structure

```mermaid
classDiagram
    class Context {
        +add_farm(addr, node)
        +get_farm(addr) Farm
    }

    class Scheduler {
        +run(ctx, addr)
    }

    class Farm {
        <<trait>>
        +setup(log, storage) EnvResult
        +create(log, path) EnvResult~Environment~
    }

    class Environment {
        <<trait>>
        +expand(path) PathBuf
        +create_dir(path)
        +set_env(key, value)
        +get_env(key) Option~String~
        +setup(log, storage)
        +up(log)
        +down(log)
        +clean(log)
        +write(path, reader)
        +unpack(path, reader)
        +read(path, writer)
        +cmd(log, id, path, command) bool
        +run(log, id, path, command) bool
        +shell(path)
        +defer_cmd(log, id) Command
    }

    class Command {
        -interpreter: String
        -commands: Vec~String~
        -variables: HashMap~String,String~
        +chdir / pushd / popd
        +create_dir / remove_dir / mv / copy
        +run(cmd) / send(path)
    }

    class LocalFarm
    class ContainerFarm {
        -config: ContainerConfig
        -addr: Addr
        -user: String
        -source: Source
    }
    class LocalEnv
    class ContainerEnv

    Context o-- "*" Farm : registry
    Scheduler ..> Context : resolves farm per transform
    Scheduler ..> Farm : create(log, workdir)
    Farm <|.. LocalFarm
    Farm <|.. ContainerFarm
    Farm ..> Environment : creates
    Environment <|.. LocalEnv
    Environment <|.. ContainerEnv
    Environment ..> Command : defer_cmd
```

## 4. Key Interfaces

### 4.1 Farm Interface

```rust
#[async_trait]
pub trait Farm {
    async fn setup(&self, log: &Log, storage: &Storage) -> EnvResult<()>;
    async fn create(&self, log: &Log, path: &Path) -> EnvResult<Environment>;
}
```

Responsibilities:

1. **One-time setup** — e.g. ensure a base container image is present.
2. **Environment creation** — produce a fresh `Environment` for one transform,
   rooted at the workdir the scheduler hands out.
3. **No cross-environment sharing of mutable state** — each `create` call
   should yield an independent handle.

### 4.2 Environment Interface

See section 3.2.2. Grouped semantics:

1. **Lifecycle**: `setup`, `up`, `down`, `clean`.
2. **File system**: `expand`, `create_dir`, `write`, `unpack`, `read`.
3. **Env vars**: `set_env`, `get_env`.
4. **Execution**: `cmd` (one-shot shell string), `run` (deferred `Command`),
   `shell` (drop user into interactive shell — used by
   `Transform::shell(env)` for debugging when `can_shell()` is true).

## 5. Implementation Details

### 5.1 Registration flow

1. `Project` loads `edo.toml` and iterates `[environment.<name>]` tables.
2. For each section it calls `Context::add_farm(addr, node)`; the Context
   asks each loaded `Plugin` whether it `supports(Component::Environment,
kind)` and dispatches to `Plugin::create_farm(addr, node, ctx)`.
3. `CorePlugin` (in-process) matches `kind` against `local` / `container` and
   constructs `LocalFarm` or `ContainerFarm` accordingly.
4. The CLI additionally registers `//default` as a `local` farm at startup so
   transforms without an explicit `environment` still run.

### 5.2 `LocalFarm` / `LocalEnv`

Source: `crates/plugins/edo-core-plugin/src/environment/local.rs`.

- **Farm** is zero-config (`non_configurable!`). `setup` is a no-op.
  `create(log, path)` returns a `LocalEnv { path, env: DashMap<String,String> }`.
- **LocalEnv** runs commands on the host using the helpers in
  `edo_core::util::cmd`. `expand` canonicalizes any path to live under the
  environment root (rejecting absolute paths outside it). `set_env`/`get_env`
  use an in-memory `DashMap`. `up`/`down`/`clean` are largely trivial because
  the host is always up; `clean` removes the root.
- No sandboxing, no network isolation, no resource limits — it is literally
  the host.

### 5.3 `ContainerFarm` / `ContainerEnv`

Source: `crates/core/src/environment/container.rs`.

- **Config** (`ContainerConfig`): `runtime: Option<String>` from TOML; the
  resolved `cli: PathBuf` is discovered via the `which` crate. If `runtime`
  is set it must resolve; otherwise the farm probes **podman → finch →
  docker** in order.
- **Overrides**: element-level `runtime`, `cli`, and `network` take precedence
  over global `[container]` settings. Omitted fields inherit global values;
  `network` defaults to `false`, and an explicit `false` overrides `true`.
  Changing the runtime discards an inherited executable for a different runtime.
  Unknown fields and invalid types are rejected.
- **Host user mapping** (`[container] map_host_user`): when unset, it is
  enabled automatically for rootful runtimes. Unprivileged commands in
  `user = "root"` environments then run as the host `uid:gid` (with
  `HOME=/root`) so files written to the bind-mounted workspace are not
  root-owned on the host; only `execute_privileged` runs as root (script
  transforms opt in with `privileged = true`). Set `map_host_user = false`
  to run every command as root, as earlier versions did.
- **Construction** (`FromElement`): reads `user` (default `"root"`) and a
  required `source = [...]` list whose first entry is added to the context as
  a regular `Source` — this is the base image. The farm stores the
  `Addr`/`Source`/`user` for later.
- **`Farm::setup`**: `cache`s the image source into storage and tags it with
  a name derived from the addr (`edo-<addr with / replaced>`).
- **`Farm::create`** returns a `ContainerEnv` that delegates all operations
  to the resolved container CLI:
  - `up`: start a container with bind mounts for build/install roots.
  - `cmd` / `run`: `<cli> exec` with env vars and working directory.
  - `down`: stop the container.
  - `clean`: remove the container.

The `network` boolean enables the runtime's default networking; when false,
containers are started with `--network=none`. Fine-grained network policy,
privileges, volume mounts beyond the workdir (other than the read-only
host mounts below), seccomp/LSM profiles, and resource limits are **not**
currently surfaced in the TOML schema. They would need to be added either to
`ContainerConfig` or delegated to a third-party extension.

#### 5.3.1 Host mounts (attachments)

A transform can mount host paths **read-only** into its environment without
copying them into the workspace.

- **API**: `Transform::attachments(ctx)` (default: none) returns
  `Vec<Attachment>`: `Attachment::Mount(Mount { source, target })` or
  `Attachment::Secret` (§5.3.2). The scheduler always calls `Environment::attach(log, &attachments)`
  between `setup()` and `up()` (phase `attach`). The default `attach` fails
  with `AttachmentsUnsupported` for non-empty input so an environment without
  support fails loudly.
- **Validation** (`edo::environment::validate_mounts`): source and target are
  absolute and contain no `..`, `,`, `"` or control characters; the source exists; the target does not
  overlap the environment home/workspace or `/tmp` (equal, inside, or a
  parent, so `/` is rejected); no target equals or nests with another.
- **Container**: one `--mount type=bind,src=<source>,dst=<target>,readonly`
  per mount is added to `<cli> run`. `attach` once `up()` has begun fails with
  `AttachAfterUp`. Mounts stay in place while a failure shell is open.
- **Local**: unsupported. The host cannot enforce read-only mounts at
  arbitrary paths, so `attach` fails with `AttachmentsUnsupported`.
- **Caching**: attachments do not feed the transform's unique id. A transform
  whose output depends on mounted content must mix a fingerprint into its own
  `get_unique_id`.
- **Script transforms** accept a `mounts` list and therefore need a container
  environment (the default `local` environment rejects them). Relative
  `source` paths resolve against the project directory. Each mount's `target`
  and a content digest of its `source` feed the script's id; host source paths
  do not, keeping ids portable:

  ```toml
  [transform.build]
  kind        = "script"
  environment = "//project/container-env"
  mounts      = [{ source = "tools/tool.sh", target = "/opt/test/bin/tool" }]
  commands    = ["/opt/test/bin/tool > {{install-root}}/out"]
  ```

  The digest covers each entry's path, type, symlink target, file bytes and
  executable bit; symlinks are not followed, and FIFOs, sockets and devices
  are rejected. Sources are re-read on every run and again after the script;
  a change in between fails the run with `MountChanged`.

  For large mounts, set `fingerprint` to hash that string instead of the
  content. You must change it whenever the content changes:

  ```toml
  mounts = [{ source = "/opt/toolchain", target = "/opt/toolchain", fingerprint = "gcc-14.3.0-r2" }]
  ```

#### 5.3.2 Secrets

A transform can declare named secrets (signing keys, certificates). Each one
appears as a read-only file at a fixed path inside the environment for the
lifetime of that environment only.

**Threat model.** Environment variables and the workspace leak: env vars are
passed as `--env K=V` on logged `run`/`exec` command lines and are visible in
the host process table; anything in the workspace lives on the host disk, can
be captured into artifacts, and is visible in failure shells. Secrets
therefore never travel through either. edo protects against the secret
reaching the workspace, artifacts, logs, command lines, environment variables
and the unique id. It does **not** protect against a build script that copies
the secret into its output or prints it in a form the log redaction does not
recognize, nor against other processes of the same host user. The `local`
environment provides no isolation at all.

- **API**: `Attachment::Secret(Secret { id, source, target, mode, fingerprint })`.
  `id` matches `[A-Za-z0-9._-]+`; `target` defaults to `/run/secrets/<id>`.
  `source` is `SecretSource::File(path)` (a host file, mounted directly, never
  copied) or `SecretSource::Bytes(Zeroizing<Vec<u8>>)` (an in-memory value).
  `Debug` never prints the bytes; errors carry only the id and target.
- **Materialization** (`Bytes` only): the value is written to
  `$XDG_RUNTIME_DIR/edo/secrets/<pid>.<random>/<id>` (or
  `/dev/shm/edo-<uid>/secrets/...` without `XDG_RUNTIME_DIR`), in a `0700`
  directory with the requested `mode` (default `0400`). The store must be on
  tmpfs or ramfs unless `allow-disk-backed` is set. The store root and its
  parent (`edo` or `edo-<uid>`) must be real directories (not symlinks) owned
  by the current user and not writable by group or others; otherwise edo
  neither writes nor sweeps there, so another user cannot redirect either.
  The file is removed by `down()`, `clean()`, and a drop guard (covering
  cancellation). The first SIGINT, SIGTERM or SIGHUP cancels the build
  cooperatively; a second one exits at once after removing this process's
  `<pid>.*` directories. Each edo run also sweeps `<pid>.*` directories of
  processes that no longer exist (e.g. after SIGKILL).
- **Mode**: `mode` applies to `Bytes` secrets only. A `File` secret is mounted
  with its host mode and owner. Either way the file is owned by the host user
  running edo, which rootless podman maps to container root and a rootful
  runtime keeps as that uid. So the default `0400` is unreadable by a non-root
  container `user` (e.g. `builder`) with **either** source, unless its uid
  happens to match on a rootful runtime. Set `mode = 0o444` on a `Bytes`
  secret (for a `File` secret, make the host file world-readable); note that
  this makes the secret readable by every user in the container. When
  unprivileged commands don't run as container root, `up` checks each secret
  with `test -r` as that user and fails with `SecretUnreadable`, naming the id
  and the fix, instead of letting the build fail later.
- **Container**: every secret becomes a `--mount type=bind,...,readonly` of
  the source or materialized file at `target`. Targets are validated together
  with host mounts, so they must be absolute, outside home and `/tmp`, and not
  equal to or nested with any other attachment. The privileged-command
  `chown` only covers home, so it never touches secrets. Podman's
  `mounts.conf` (Fedora/RHEL) may bind `/usr/share/rhel/secrets` at
  `/run/secrets`. edo's per-file binds are mounted on top of it, but this is
  unverified on such hosts; `run_script_with_secret_in_container` checks it.
  If `rm -f` fails in `down()`, the container stays tracked as running so a
  later `down()` retries, and edo warns which secret ids remain readable
  inside it.
- **Local**: `attach` fails with `SecretsUnsupported` unless the farm sets
  `allow-secrets = true`; then `expand(target)` resolves to the host file.
  Nothing is isolated, and the host path is per run, so scripts must use
  `{{secrets.<id>}}` rather than the target. The auto-registered `//default`
  never accepts secrets.
- **Logging**: `attach-secret` records `<id> -> <target>`, plus the host path
  of a `File` source; bytes are never logged. For `Bytes` secrets of 8 bytes
  to 64 KiB (trimmed) the transform's log replaces the exact value, and each
  trimmed line longer than 16 bytes (e.g. the body lines of a PEM), with
  `[REDACTED:<id>]`. Shorter values are not redacted, with a warning: a PIN
  like `1234` would match timestamps and paths all over the log, and the
  replacements would reveal it. Do not rely on redaction for such values.
  This covers child process output too. Redaction is defense in depth and
  best-effort: encoded, transformed or partial values are not caught. The
  redactor zeroizes its own pattern list, but its matching automaton keeps
  plain copies that stay in freed heap memory; process memory is out of
  scope (same-user processes are outside the threat model).
- **Failure shell**: secrets stay mounted while a failure shell is open; edo
  prints `edo: secrets mounted in this shell: <ids>` before opening it.
- **Remote caches**: the scheduler marks the artifact of a transform that
  declared any secret, or that depends on a marked artifact, with
  `built-with-secrets: true`, so the mark follows signed output into
  `compose`/image transforms built from it. The mark is decided before the
  transform runs and applied by storage when the artifact is first saved, so
  an interrupted build never leaves an unmarked artifact; if a dependency's
  mark can't be read, the artifact counts as marked. Storage then skips the
  upload to `//edo-build-cache` and `//edo-output-cache` with a warning
  unless `allow-secret-built-artifacts` is set. The local cache is unaffected.

**Transform author checklist.**

1. Feed every `Secret::identity()` (`"<id>:<fingerprint>"`), the `target`
   and, for `Bytes`, the `mode` into `get_unique_id`, so rotating to a
   different key or changing what the build sees changes the artifact id.
   Never hash the bytes or the host path.
2. Read secret values in `attachments()`, not when the transform is
   constructed: every transform is constructed for every command, so a
   value read early breaks `list` and unrelated builds where it is missing.
   An edo-process environment variable holding a value must be registered
   with `edo::util::scrub_env` at construction, before any child starts.
3. Never echo, copy or embed secret values in outputs or logs.
4. Use `Bytes` when you need a specific `mode`; `File` keeps the host mode.

**Configuration keys.** The project `[environment]` table only holds
environment elements (`[environment.secrets]` in `edo.toml` would declare an
environment named `secrets`), so policy keys live in the user config or in
the project's free-form `[config]` table:

| Key | User config (`~/.config/edo.toml`) | Project `edo.toml` |
|---|---|---|
| Allow a disk-backed secret store | `[environment.secrets] allow-disk-backed = true` | `[config.environment.secrets] allow-disk-backed = true` |
| Upload secret-built artifacts | `[storage] allow-secret-built-artifacts = true` | `[config.storage] allow-secret-built-artifacts = true` |
| Accept secrets on a local farm | — | `allow-secrets = true` on the `kind = "local"` environment |

A project `[config]` key replaces the user config's top-level table of the
same name (`environment` or `storage`) rather than merging into it.

**Script transforms** accept a `secrets` list. Each entry has `id` and
`fingerprint`, exactly one of `file` (a host file; relative paths resolve
against the project directory) or `env` (an environment variable of the edo
process, removed from every child process edo starts and never forwarded
into the environment), and optional `target` and `mode` (`env` only; `mode`
with `file` is a configuration error). Values are read only when the
transform attaches its environment, so a missing file or variable fails
that transform, with an error naming the id only, and nothing else. The
sorted identities, targets and modes feed the script's id, never the value.
Commands can use `{{secrets.<id>}}` for the path the secret is readable at
(the target in a container, the host file in an allow-secrets local
environment); write `{{secrets.[<id>]}}` when the id contains a `.`.
Templates are otherwise not strict, but `secrets.` (and `secret.`)
references are checked when the transform is loaded: one that doesn't name
a declared id is an error rather than rendering as an empty string:

```toml
[transform.kernel]
kind        = "script"
environment = "//project/container-env"
secrets     = [
  { id = "module-signing-key.pem", fingerprint = "sha256:1f0c...", env = "MODULE_SIGNING_KEY" },
  { id = "db.crt", fingerprint = "sha256:9a7e...", file = "keys/db.crt", target = "/etc/pki/db.crt" },
]
commands    = ["sign-modules --key {{secrets.[module-signing-key.pem]}}"]
```

### 5.4 Note on sandboxing backends

Earlier design sketches mentioned chroot / user-namespace / bubblewrap
farms. None of those are implemented in the current tree — they remain
**planned** extension points. The only builtin farms are `local` and
`container`.

## 6. Security Considerations

The current implementation deliberately keeps security policy out of the
trait surface: isolation is whatever the chosen Farm provides.

- `LocalFarm`: no isolation. Runs with the user's privileges. Appropriate for
  trusted local builds only.
- `ContainerFarm`: isolation is whatever the container runtime gives you by
  default (namespaces, cgroups), with networking disabled unless enabled by
  configuration. There is no TOML-level knob yet for read-only mounts,
  seccomp, user namespaces, or resource caps. Anyone
  needing those today will find they are not currently available.

Planned enhancements — network ACLs, resource limits, user-namespace
remapping, seccomp/AppArmor/SELinux profiles — are listed under Future
Enhancements (§9). Do not assume any of them are enforced by the current
code.

## 7. Error Handling

The real error type is `EnvironmentError` in
`crates/edo-core/src/environment/error.rs`:

```rust
pub type EnvResult<T> = Result<T, EnvironmentError>;
```

It uses `snafu` with `#[snafu(transparent)]` bubbling to surface errors from
storage, source, command execution, and template rendering. Notable variants
exercised in the builtin farms include: `NoRuntime` (no container CLI
found), `NoSource` (container farm missing `source`), `Source { source: ... }`
(failure fetching the image), `Mutate { path }` (LocalEnv refusing to touch
a path outside its root), `Absolute { source }` (path canonicalization
failure), `Template { source }` (Handlebars rendering failure in `Command`),
and `Run` (a `Command::send` whose underlying `run` returned `false`).

## 8. Testing Strategy

1. **Unit tests** per environment implementation — file ops, command
   execution, env vars, lifecycle ordering.
2. **Integration tests** — round-trip a transform through the Scheduler
   using both `local` and `container` farms.
3. **Container tests** — at least one runtime (podman/finch/docker) must be
   installed; auto-detection via `which` decides which is exercised.
4. **Command tests** — parity checks for the `command` resource.

## 9. Future Enhancements

The following are not implemented today:

### 9.1 Additional builtin farms

- **chroot / user-namespace / bubblewrap** — lightweight Linux sandboxing.
- **Remote farms** — SSH, cluster, or cloud-hosted workers.

### 9.2 Richer container policy in TOML

- Network mode (`none` / `full` / allow-list of hosts).
- CPU / memory / disk caps.
- Read-only and tmpfs mounts, additional volumes, privileged mode.
- Custom seccomp / AppArmor / SELinux profiles, user-namespace remapping.

### 9.3 Environment templates & pooling

- Shareable `[environment]` presets (e.g. common toolchain images).
- Warm / pooled environments for faster startup on incremental builds.

## 10. Conclusion

The Environment component gives Edo pluggable control over where transforms
execute. Its contract is intentionally small — a `Farm` factory plus a
lifecycle-oriented `Environment` trait with a deferred `Command` builder —
which keeps the `Context` + `Scheduler` wiring uniform across host, container,
and future backends. Today those backends are limited to the
builtin `local` and `container` farms;
richer isolation and policy live in the Future Enhancements list rather
than in the current code.
