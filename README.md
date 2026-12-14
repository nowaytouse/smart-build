# Smart Build

A CLI for incremental Cargo and SwiftPM builds with verified local macOS app deployment.
It uses Cargo's artifact messages, assembles optional Rust or Swift hosts, and
checks the installed bundle before retiring the previous one. No background service.

## Start

Use a recent Rust toolchain and Xcode command line tools for macOS apps.
From a checkout of Smart Build, install the CLI once. Run it at your project root.

```sh
cargo install --locked --path .
smart-build --plan
smart-build
smart-build --check
```

For a team, commit the tested 40-character Git revision in `SmartBuild.lock`.
Install once per revision. Use the same command on clean CI runners.

```sh
cargo install --locked --git https://github.com/nowaytouse/smart-build.git --rev "$(cat SmartBuild.lock)" smart-build
```

The lock selects the install revision. The CLI does not download or switch its own
version at runtime. Include the lock in `inputs` to detect changes.

Run in a trusted project, or pass its directory as a positional argument.
By default Cargo runs a locked release build of binary targets. Commit a
Cargo.lock first. Cargo controls compilation and dependency freshness.

| Command | Contract |
| --- | --- |
| `smart-build --target <triple>` | Build Cargo binaries for one target. Repeat the same option for checks. |
| `smart-build --debug` | Build Cargo binaries with the dev profile. Each profile and target has a separate receipt. |
| `smart-build --plan` | Report declared input differences and planned steps without compiling or deploying. |
| `smart-build` | Build, then write a local receipt only after success. |
| `smart-build --verify` | Check recorded binaries or the managed app on disk. No claim about source freshness or a running process. |
| `smart-build --check` | Compare declared input hashes and recorded outputs, including the app when configured. Requires a receipt. |
| `smart-build --stage` | Build and test a private candidate. Keep it for inspection without updating the installed app or its receipt. |
| `smart-build --adopt` | One-time migration of a signed same-ID, same-executable app with no receipt. Retain the old app at the printed backup path. |
| `smart-build --force` | Reassemble a managed app, retaining Cargo's cache. |

Ignore `.smart-build/` and your generated app in version control. Receipts
contain machine-local paths. Keep the managed app receipt while using that app.
Normal builds refuse to replace unmanaged or changed apps. Inspect the
signer and origin yourself before explicitly adopting an app. Matching
identifiers and valid signatures alone do not establish a trusted publisher.

If Cargo reports a cache hit but the executable differs from the previous
build, deployment stops. A separate Cargo invocation can cause this too.
Set `CARGO_TARGET_DIR` (or the recipe’s explicit `target_dir`) to a fresh directory and rebuild there
to avoid deleting any shared cache. When developing this CLI, run
`smart-build` before `cargo install --locked --path .` so the local build
receipt is written first.

## SmartBuild.toml

Omit this file for a plain Cargo build. For a Rust host, set one bin and omit
`swift`. For a Swift host, bins are optional nested helpers. The following
example assumes that all the named files and the worker binary exist.

```toml
bins = ["worker"]

[app]
name = "Demo"
identifier = "org.example.demo"
swift = ["mac/main.swift"]
resources = ["assets/icon.png"]
self_test = ["--self-test"]
```

The optional self-test must exit successfully within 60 seconds. It runs the
staged executable with your permissions. The host and helpers go in
`Contents/MacOS`. Resource files are copied by basename. Local ad hoc signing
does not provide Developer ID distribution or notarization.

The CLI compares BLAKE3 hashes of the recipe, declared files and outputs.
The default input roots, when present, are `Cargo.toml`, `Cargo.lock`, `src`,
`crates`, `build.rs`, `.cargo` and `rust-toolchain.toml`. Set top-level
`inputs` to replace this list for other layouts. Swift sources and resources
are always added. Keep generated files and symlinks outside the input set.
Swift host reuse considers the toolchain and SDK and allows Rust-only source
changes. Checks do not model all environment variables, external libraries
or files read by build scripts. Use trusted worktrees and caches.

Builds take a project lock. On macOS the CLI checks visible process paths
before swapping an existing app, and defers if it sees an active host or helper.
Close it and run again. This check cannot prevent a concurrent launch.
A failed post-swap check triggers rollback. On publication error inspect the
reported staging directory. After a crash keep both copies and receipts until
you have checked the installed version.

## Build inputs

For Cargo, select `packages`, `bins`, `features`, `no_default_features`,
`offline` and a positive `jobs` limit as needed. Omitting `bins` builds all
binaries of the selected packages. Feature choices apply to binaries.
Declare build-time environment names such as `env_inputs = ["APP_VERSION"]`
to detect changes without logging the values. Exclude secrets. Changing a
receipt input cannot force a build system to recompile an undeclared dependency.

A Swift package uses the release product and the directory reported by
SwiftPM. A checked-in Package.resolved disables automatic resolution.
The tool tracks Package.swift, Sources and the optional lock automatically.
Require individual resource files relative to the product directory.

```toml
jobs = 2
[swift_package]
product = "Demo"
resources = ["Demo_Demo.bundle/Contents/Resources/en.json"]
```

## Native macOS configuration

[The tested example](examples/desktop.toml) uses one Rust package for a
worker and a dynamic library with a Swift host and a nested writer app.
[The integration test](tests/cli.rs) creates all its inputs from scratch.

* `packages` selects Cargo workspace packages for a single batched build.
  `bins` selects their executables. `target_dir` overrides Cargo's target
  directory. `cdylib` names a package built separately with Cargo rustc.
  The library goes into Frameworks. Use `app.macos.library_in_resources`
  to also supply a Resources copy. `workers_in_resources` moves Rust workers
  to Resources. Signed Rust images must retain the source UUIDs for each architecture.
* `app.executable` defaults to the bundle name. For multiple Rust binaries
  without a Swift host, match the host bin name and list any installed worker
  aliases in `app.macos.worker_names`. For example, `{ engine = "helper" }`.
* `app.macos.resource_map` maps each destination below Resources to a project
  file or directory. Use explicit files to limit what ships. `icon_png` renders
  a macOS icon set named by CFBundleIconFile. `version_manifest` checks the
  plist short version against a Cargo manifest without changing the build number.
  Set `full_revision = true` with `revision_key` for a full Git revision.
* Under `[app.macos]`, set `plist` to a project template. Its executable and
  identifier must match the recipe. `cargo_version` stamps both version fields.
  `revision_key` stamps an existing string field with the checkout revision
  or "unknown" outside Git. `minimum_system` sets the Rust, Swift and plist
  deployment targets, with the process MACOSX_DEPLOYMENT_TARGET taking precedence.
* `swift_version` and `frameworks` configure the Swift compiler. Each
  `[[app.macos.helpers]]` entry has its own name, plist, Swift files and
  frameworks. It can opt into `parse_as_library`, `warnings_as_errors` and
  `inherit_branding` (parent name and icon, independent identity).
* `resource_dirs` copies directory contents. `catalogs` maps locales to
  JSON string dictionaries with matching keys. Set `require_localized_info`
  to require an InfoPlist.strings file for each locale.
* `signing_identity` selects a certificate or explicit `"-"` for ad hoc.
  When set, a nonempty CODESIGN_IDENTITY overrides it. No fallback follows
  signing failure. Without this setting the default is ad hoc. `entitlements`
  applies to the host and Rust workers. Only build trusted source trees.
* `test_identifier` runs `self_test` on a separately signed background copy
  with access to the staged resources. Names in `test_state_env` receive a
  temporary state directory. This isolates application state only when the
  application honors those variables.

### Cooperative deployment

```toml
[app.coordination]
lock_directory = "Library/Application Support/Example/locks"
flock = ["task.lock"]
record_locks = ["writer.lock"]
quit_notification = "org.example.demo.quit-if-idle"
```

The directory is relative to the real account home. Its last two directories
must be private. Smart Build holds exclusive nonblocking flock and whole-file
POSIX record locks from the deployment check through publication. Writers
must use the same locks. A busy lock defers publication. If the host supports
the notification, the CLI posts the prefix plus `.<pid>` and waits up to
eight seconds. The application decides whether it can quit safely. A running
helper prevents replacement. No processes are force-killed for installation.

Existing projects with their own build command may still supply an explicit
`--config` recipe with `[external]` and an image map. That builder owns
deployment and rollback. Native recipes need no external command.

## Development

Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`
and `cargo test --locked`. Tests use disposable projects and local ad hoc signing.

MIT. The macOS exchange and Mach-O identity routines were adapted from
[Pemia Smart Build](https://github.com/nowaytouse/Pemia/blob/6e094161/crates/dev/src/bin/smart_build.rs).
See [LICENSE](LICENSE).
