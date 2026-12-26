# Smart Build

Smart Build checks whether the program you intend to use matches the build
you verified. Cargo and SwiftPM handle compilation and their caches. Smart
Build tracks inputs, resumes interrupted Swift assembly and checks deployed
macOS apps against the last successful build. It runs locally without a daemon.

## Start

Use a recent Rust toolchain and Xcode command line tools for macOS apps.
From a checkout of Smart Build, install the CLI once. Run it at your project root.

```sh
cargo install --path .
smart-build --plan
smart-build
smart-build --check
```

Local projects need no builder lock. To use the latest compatible CLI and its
compatible dependencies, install with `cargo install --git https://github.com/nowaytouse/smart-build.git smart-build`.
Set `minimum_smart_build = "0.6.0"` at the top of `SmartBuild.toml` to require
that stable version or newer. The three version numbers are compared numerically.
Remove any previous builder pin and its entry in `inputs` when switching to a
minimum. Keep the ordinary Cargo.lock for the application. Updating project
dependencies remains a separate, explicit Cargo operation.

For releases, store a tested 40-character revision in
`.github/smart-build-revision` outside the recipe inputs. Install it in an
isolated CI directory so local development keeps using the current CLI.

```sh
rev=$(cat .github/smart-build-revision)
cargo install --locked --git https://github.com/nowaytouse/smart-build.git --rev "$rev" --root "$RUNNER_TEMP/builder" smart-build
"$RUNNER_TEMP/builder/bin/smart-build" --version
```

Only projects requiring an exact builder for every invocation should put the
revision in `SmartBuild.lock` and install it with

```sh
cargo install --locked --git https://github.com/nowaytouse/smart-build.git --rev "$(cat SmartBuild.lock)" smart-build
```

From 0.4.0, the CLI checks the lock against its compiled Git revision before
planning, building or verifying. A nested workspace inherits the Git root lock
unless it supplies its own. A mismatch, a malformed lock or a build from modified
builder sources stops the command before it writes build state. Check
`smart-build --version` to see the revision. Reinstall explicitly after a pin
change. The CLI never downloads a replacement on its own. Include the lock in
`inputs` to require it even on a fresh checkout. Use trusted repositories and
binaries. A Git revision alone cannot authenticate an executable.

Run in a trusted project, or pass its directory as a positional argument.
By default Cargo runs a locked release build of binary targets. Commit a
Cargo.lock first. Cargo controls compilation and dependency freshness.

| Command | Contract |
| --- | --- |
| `smart-build --target <triple>` | Build Cargo binaries for one target. Repeat the same option for checks. |
| `smart-build --verify-binary <file> --target <triple>` | Inspect a native executable without running it, including each slice of a universal Mac binary. |
| `smart-build --debug` | Build Cargo binaries with the dev profile. Each profile and target has a separate receipt. |
| `smart-build --plan` | Show expected work, affected components, and output drift without compiling or deploying. |
| `smart-build --versions` | Show the running CLI, the first match on the absolute PATH entries and Cargo records for other installations. |
| `smart-build --status` | See what is current, what to do next, and how the last attempt ended. Add `--json` for full timings and history. |
| `smart-build --check --installed <path>` | Check a specific copy of a managed app, such as the one in Applications. Also works with `--status` or `--verify`. |
| `smart-build` | Build, then write a local receipt only after success. |
| `smart-build --verify` | Check recorded binaries or the managed app on disk. No claim about source freshness or a running process. |
| `smart-build --check` | Check tracked inputs and delivery. Missing packaging products are reported separately for managed apps. |
| `smart-build --events <new.jsonl>` | Write phase, component, heartbeat and completion events to a new file relative to the caller. |
| `smart-build --feedback [PROJECT ...]` | Read local build history across targets and print a redacted JSON report. Defaults to the current project. |
| `smart-build -j 3` | Limit Cargo, SwiftPM and swiftc workers for this build, overriding the recipe's job count. |
| `smart-build --stage` | Build and test a private candidate. Keep it for inspection without updating the installed app or its receipt. |
| `smart-build --stage --from-installed` | Repackage a verified managed macOS app without compiling, even after removing `target`. |
| `smart-build --stage --from-installed=rust` | Refresh Swift, resources or individual Rust binaries in a private preview. Keep verified independent products. |
| `smart-build --cache` | Show logical bytes in a managed app’s local build state and mark verified previews. |
| `smart-build --prune-staged candidate-ABC123` | Delete one verified, idle preview by its exact directory name. |
| `smart-build --adopt` | One-time migration of a signed same-ID, same-executable app with no receipt. Retain the old app at the printed backup path. |
| `smart-build --force` | Reassemble a managed app, retaining Cargo's cache. |

Ignore `.smart-build/` and your generated app in version control. Receipts
contain machine-local paths. Keep the managed app receipt while using that app.
Normal builds refuse to replace unmanaged or changed apps. Inspect the
signer and origin yourself before explicitly adopting an app. Matching
identifiers and valid signatures alone do not establish a trusted publisher.

## Verify the copy you use

```sh
smart-build --plan --json
smart-build --status
smart-build --check --json --installed "/Applications/Demo.app"
```

The selected path is relative to the caller. Inspection compares the complete
file inventory, executable permissions, signature, bundle identity and any
configured revision with the successful project receipt. It never launches,
quits or replaces an app. A process seen at that path may still have older
code in memory. A staged candidate or a later failed attempt cannot certify
an installation.

Removing Cargo's target directory does not invalidate a signed, matching app.
For a managed app, `artifacts` reports the number of verified and missing
packaging files and each problem by component. The original target directory
is never recreated by inspection. A changed or unreadable intermediate fails a
project-wide check. An explicit `--check --installed` checks only the tracked
inputs and that exact app, reporting intermediate problems separately.
Cargo-only and SwiftPM builds still require their recorded final products.

For a private repack, `--stage --from-installed` requires the same tracked
inputs, including any configured Git revision and signing identity. Smart Build
checks the installation against its receipt, matches copied components before
signing, runs the configured self-test and checks the installation again.
If the evidence is missing or has changed, it stops. Use a normal build to
compile changed sources. The staged copy cannot replace an installation or
populate Cargo's cache.

After upgrading from a version before 0.12, run one normal build before
reusing installed Rust components. Old receipts still support output
verification. A new receipt binds the tracked inputs, outputs, executable
list and component dependencies together to detect accidental changes.
This local consistency check cannot authenticate a project or a publisher.

`--stage --from-installed=rust` accepts
isolated edits to Swift sources, resources and existing Rust files under a
crate's `src`. Declare all build inputs explicitly, including Cargo.toml,
Cargo.lock, build scripts and environment inputs. Smart Build checks Cargo's
target declarations, toolchain, SDK and dependency fingerprints. A changed
Rust module can have several named binary consumers if it belongs to one
of their source trees. Cargo handles all those binaries. At least one
independent Rust product must remain. Added files, unknown dependencies and
changes shared by every product require a normal build. The strict `--from-installed` form still rejects any changed input.

To use this selection automatically on a normal build after removing Cargo
outputs, opt in at the workspace root in `Cargo.toml` and build once.

```toml
[workspace.metadata.smart-build]
reuse-after-clean = true
bundle-only-revision = true
```

Set the second key only if the Git revision is used exclusively for bundle
stamps. Omit it if a compiler or build script embeds the revision. When proof
is insufficient, normal builds return to Cargo. Repacking verifies the signed
installation, checks each copy and reruns the configured self-test before
publication. Signed copies never populate Cargo's target directory. Use
`--force` to go through Cargo even when installed reuse would be available.

`--versions` never executes a discovered binary or changes PATH. It checks
absolute PATH entries, Cargo's bin directory and
`~/.local/share/<lowercase project directory>/build-tools/bin`. A Cargo
install record may be stale. A mismatch between the running CLI and its Cargo
version or Git revision produces a warning. JSON inspections report the
conflicting version and revision in `conflicting_install_record`. The warning
does not impose a version lock. Reinstall with a fresh `--target-dir` if Cargo
reused an older executable, then confirm the revision with `--version`.

Use `--cache` to list local state sizes before running `--prune-staged`.
Only explicit previews created by 0.8 or newer qualify. The command checks
the directory, preview receipt, contents, modes, signature and observed
processes again under the project lock. It leaves backups, interrupted
deployments, unrecognized directories and Cargo's target tree alone.

Use `plan.decision` for expected work and `plan.impact` for the last recorded
consumers of each changed input. An empty list means there is no per-product
evidence. An `up_to_date` app can still have targets in
`plan.decision.cargo_check`. Cargo will check their freshness before Smart
Build decides whether the app needs packaging. Products selected for direct
reuse from a verified installation skip that Cargo check.
`builder_source` distinguishes the first CLI on PATH from an explicit path.

For automation, `--plan`, `--status` and `--check` accept `--json`. Read the
single schema 1 object on stdout. Human diagnostics on stderr can include
local paths. Use `--check` as a gate. It exits successfully only for
`verified`. The two informational commands also succeed for `no_receipt`,
`inputs_changed`, `artifact_mismatch` or `delivery_mismatch`. A busy project
returns `build_active` and a failed inspection returns `blocked`. Both exit
unsuccessfully. Readers take a shared lock when the project has a build lock.

Human plans show up to eight changed inputs. Use `--plan --json` for the
complete list in `plan.impact`. The inspection report includes `next_step` and can identify
the affected component in `artifact_issue`. An unreadable attempt log sets
`history_issue` without erasing the result of an independent output check.
`receipt_schema` is 0 for a legacy receipt, 1 for a bound inventory and
null when no receipt exists.

Check `inputs_match`, `artifacts_verified` and `bundle_verified` independently.
A null field means the evidence is unavailable or inapplicable. The latest
build attempt is kept separately in one local `*.last.json` per receipt.
Its counts cover selected Cargo products and individual Swift executables.
Phase timings measure elapsed milliseconds inside the build attempt.
An interruption can leave `unfinished`. Only the successful receipt can
establish the delivered version.

## Diagnose a slow or interrupted build

```sh
smart-build --status
smart-build --feedback . ../another-project
smart-build --events next-run.jsonl
```

Each target's `.smart-build/*.last.json` keeps the current attempt and up to
29 earlier attempts, including failures and unfinished work. The current entry
updates at phase and worker-budget changes. The separate successful receipt
remains the authority for verification. A missing finish after a process or
machine stops leaves the last checkpoint, with no claim about who stopped it.
If a command fails before an attempt starts, an explicit `--events` file
records the preflight category when it can be created. Read-only inspections
do not create history. Closing a progress reader early does not abort a build.
Use the exit status and final event to check whether it succeeded.
Keep event logs outside app bundles. Inside `.smart-build`, use a new
`.jsonl` file directly in that directory to avoid collisions with build state.

`--feedback` reads all target histories directly, even when the usual build
uses a different `--target` or profile. It numbers projects in argument order
and reports recent attempts newest first, stage timings, failed and unfinished
counts, worker limits, and successful timing groups. Older versions retained
fewer details. `receipt_only` means receipt files exist without attempt logs.
The reader counts those files without validating their contents. A missing
history says nothing about builds elsewhere. A damaged log leaves the other
targets visible and increments `unreadable_targets`. Partial results and busy
or unreadable projects produce a nonzero exit. The command never discovers
projects in the background, executes recipes or uploads data.

The feedback view omits paths, target names, command lines, Git identifiers,
timestamps, environment values and raw compiler messages. Review it before
sharing. Local receipts, terminal diagnostics and explicit JSONL streams
can identify components. Keep them private.

For a failed run, compare the final phase with the recorded reason.

| Reason | What to check |
| --- | --- |
| `cargo_build` | Cargo reported an unsuccessful build. Inspect the compiler diagnostic in the terminal. |
| `child_signal`, `child_exit` | Inspect the signal or exit code. A signal alone cannot identify a user cancellation. |
| `cargo_stream`, `cargo_incomplete` | Cargo's stream was malformed or ended without a completion record. Check wrappers and retry. |
| `cargo_target` | Another builder may own this target directory. Check permissions, wait for it to finish or use a separate directory. |
| `cargo_reuse` | Artifact ownership or cache evidence conflicts. Rebuild the affected target in a fresh target directory. |

For an app, compare the installed copy with `--check --installed ./Example.app`
before retrying. A Cargo-only check covers its recorded outputs. An external
packager can still have an older app installed.

## Understand a rebuild

`--status --json` separates current Git changes from the saved build origin. The
receipt records the builder version and revision, tracked input digest,
available Cargo and rustc versions, and Git state including a changed Cargo.lock.
Older receipts have no recorded origin. Worktree counts cover changed inputs
and unrelated tracked changes. A matching Git revision alone cannot establish
an identical build. `--plan` shows affected products when previously recorded
Cargo dependency lists link them to changed inputs. Missing evidence leaves
the rebuild decision with Cargo. The plan distinguishes changes to build
scripts, manifests, dependency locks and compiler flags. Set values of
`RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`, `RUSTC`,
`RUSTC_WRAPPER` and `RUSTC_WORKSPACE_WRAPPER` contribute hashes to Rust inputs.
Smart Build also tracks `CARGO_TARGET_DIR` and `CARGO_BUILD_TARGET` unless
overridden by `target_dir` or `--target`, respectively.
Cargo resolves both inherited final directories and separate intermediate
directories configured by `build.build-dir` or `CARGO_BUILD_BUILD_DIR`.
A change to either effective path can change embedded build paths and
invalidates the recorded inputs. Smart Build also tracks the selected
target’s linker and Rust flags, explicit `RUSTUP_TOOLCHAIN`, Cargo compiler
overrides and the active development or release profile settings. Job counts
and settings specific to another profile or target are excluded.
Declare project-specific settings in `env_inputs`. A change in the reported
Cargo or rustc version is advisory. It does not invalidate an installed app.

A long build reports elapsed and quiet time every 15 seconds without a new
event. Heartbeats include the last observed Cargo artifact and available
activity hints from Cargo, including explicit lock waits. Silence alone
never implies a lock wait. For automation, use
`--events build.jsonl` and follow the file as it grows. A Cargo freshness
event precedes independent verification. Check the final event and exit code.
The local attempt record also keeps the most recent 30 successful build
timings and component counts, excluding staging and unchanged apps.
`--status --json` groups samples by actual work. Only earlier builds of the same
type contribute to the latest delta. With no comparable sample the delta
is absent. Phase medians use that type and exclude missing timings. JSON
retains the aggregate median and adds `history.groups` and `latest_kind`. The last
attempt records the active phase and reports each verified Cargo product as
`built`, `reused` or `installed`.

`last_attempt.cargo_rebuild_dependency_changes` counts changed inputs for
each rebuilt product previously recorded at the same path with known Cargo
dependencies. It uses the receipt from before that attempt. A zero means
Cargo rebuilt the product even though none of its recorded inputs changed.
`--status` lists these products. Check build script triggers, environment
variables, toolchain changes and missing cache files. The count cannot
establish Cargo's exact reason for rebuilding. Products with no prior
dependency evidence are omitted.

For a known input change, `--plan --json` reports `plan.estimate` when at
least two successes match the builder, recipe, Swift fingerprints, jobs,
input change counts, affected products and missing outputs. Their actual
component sources and build type must agree. The estimate includes the
observed range. Confidence is low below five samples or if the longest run
exceeds twice the shortest. Otherwise it is moderate. Heartbeats show the
remaining range. Event records retain the median-based `remaining_ms`.
`history.components` counts observed builds and reuses without guessing
how long rebuilding would have taken.
A missing estimate, an overrun or a completed build has no countdown.
Publication retries and unexpected compilation on a reuse-only estimate
withdraw the prediction. A changed worker budget also withdraws it and
excludes that success from future full-budget estimates. Budget events
give the requested and effective limits and the reason. A null limit leaves
the choice to the compiler. `plan.estimate_unavailable` explains missing
estimates. `plan.tracked_outside_snapshot` lists up to eight changed tracked
paths to review for missing recipe inputs. Timings never authorize reuse or
stop a build.

A helper may set `self_test` inside `[[app.macos.helpers]]` when the host
also declares a self-test. Both must pass before publishing a new candidate.
Each receives a separate temporary directory. With
`SMART_BUILD_SELF_TEST_TIMINGS=1`, the host can write an optional JSON
object of named millisecond counts to `$TMPDIR/self-test-timings.json`.
Use up to 64 short ASCII labels containing letters, digits, underscores or
hyphens. These diagnostics may overlap. An invalid report is ignored and
never substitutes for the exit status.

## Shared builds

Smart Build holds a nonblocking lock on the resolved Cargo target directory
from the first Cargo build through publication of the receipt or app. Two
projects can use different target directories with the same Cargo download
cache. Sharing the final directory serializes Smart Build writers, including
different profiles. Retrying after an interruption does not require removing
a lock file. The OS releases the lock when the process exits.

Ordinary Cargo invocations ignore this lock. Smart Build records an early
artifact digest and sets `build.dep-info-basedir` for its Cargo invocation
to the selected target directory. It checks the resulting relative output
name and originating source against Cargo’s report before accepting a product.

With nightly Cargo on Windows, binary builds use Cargo's experimental
`--artifact-dir` to retain the selected executables in a private directory
during the same build. This avoids a second link when a dependency name
contains Unicode whitespace. A missing or different executable stops delivery.

For other builds with Cargo 1.91 or later, a second, frozen invocation selects
the requested units from the same intermediate cache into a private temporary
directory. Both reports must complete successfully. If Cargo relinks a stale
unit and the linker produces different bytes, verification stops. This can
affect stable Cargo on Windows. Older Cargo versions that omit the build
directory from metadata warn when the comparison is unavailable.

Both paths require the private files to match the original selection byte for
byte, even if another build switched features before the first report arrived.
Keep independent writers in separate target directories. File checks can
detect a conflicting replacement but cannot prevent a later external write.
If a build stopped before it could record a newly compiled product, a later
cache hit can lack proof. Use a fresh directory and keep the last verified app.

## When Cargo reports a cache hit

Smart Build stops on a changed cached binary or a conflict between the
previous dependency fingerprint and current inputs. The latter can happen
when you restore a source file with the old modification time. A separate
Cargo invocation can also replace the executable.

Switching back to a verified feature set can restore an earlier executable.
Smart Build remembers up to eight variants per output path. Accepting a
changed cached executable requires a matching record of its bytes, declared
inputs and product-specific dependencies. Each record stores a digest.
A retired template from another feature does not invalidate the new receipt.

Explicit `inputs` still track the root Cargo.toml, Cargo.lock, build.rs,
project Cargo configuration and Rust toolchain files.
After a build, Smart Build also remembers individual project files from
each product's Cargo `.d` list, such as a template read by `include_str!`.
Checks keep tracking those files after the target directory is cleared.
Removing the last reference and rebuilding retires that dependency.
Automatic discovery skips directories, generated target files, Git state
and files outside the project. It needs a baseline and cannot prove what
an earlier compiler read. Declare extra build script inputs and resources
in `inputs` and relevant environment settings in `env_inputs`. Use explicit
inputs for unusual paths that Cargo cannot represent unambiguously.

Executable verification is saved before starting a separate cdylib build.
If that step fails, fix the library and rerun the same command. Cargo checks
freshness again and Smart Build validates the products before packaging.
This checkpoint cannot authorize publication.

Set `CARGO_TARGET_DIR` (or the recipe’s explicit `target_dir`) to a fresh directory and rebuild there
to avoid deleting any shared cache. When developing this CLI, run
`smart-build` before `cargo install --locked --path .` so the local build
receipt is written first.

An existing compiler cache works through Cargo's usual environment, for
example `RUSTC_WRAPPER=sccache smart-build`. Its hits concern compiler work.
The reported `reused` count concerns selected products accepted from Cargo
or verified Swift images. A shared dependency can hit sccache while Cargo
still builds a new executable. Dependencies outside the declared input set
require a separate check or a common workspace.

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
`crates`, `build.rs`, `.cargo` and `rust-toolchain.toml`. For Cargo builds,
`cargo metadata --no-deps --frozen` also discovers workspace manifests,
member source directories and build target paths. Run from the workspace
root or set top-level `inputs` to replace workspace discovery. The root Cargo
manifest and lockfile, observed Cargo dependencies, Swift sources and resources
remain tracked. Keep build outputs and symlinks outside the input set.
Each Swift executable has an independent fingerprint of the ordered sources,
compiler arguments, architecture, SDK, toolchain and declared environment inputs.
Changing a resource or signing identity refreshes the package without recompiling
unchanged Swift code. Changing one helper need not rebuild the host. The first
build with the new fingerprints compiles all Swift components once. A reused
image still passes signing, verification and any configured self-test.
If signing or deployment fails, a retry can reuse a completed Swift image
after checking its fingerprint, bytes, executable mode and architecture.
Each component keeps a single pending image, retired after deployment.
`--force` bypasses Swift reuse.

If a signed, verified candidate cannot be published, run `smart-build` again.
For one hour from verification a normal retry can reuse the candidate after
Cargo checks its products. The receipt binds declared inputs, builder, tools,
OS build, previous installation and candidate contents and modes. Changed
or expired evidence requires fresh packaging and any configured self-test.
A retry checks the signature, waits for an idle destination and verifies the
published files. Look for `last_attempt.publication_resumed` in JSON.
`--stage`, `--force` and `--adopt` do not publish a saved candidate.

On macOS each Cargo, SwiftPM and swiftc invocation checks a per-user compiler
lock and current memory pressure. A concurrent project or critical pressure
limits the new invocation to one job. A warning halves an explicit Smart Build
job limit rounded up, or uses one job if unspecified. The next invocation
reassesses the budget. Running compilers keep their existing limits.

Checks do not model all environment variables, external libraries or files read
by build scripts. Use trusted worktrees and caches.

Native output checks inspect Mach-O on macOS, PE on Windows and ELF on
Linux or FreeBSD. For cross compilation set `--target` explicitly and use it
again when verifying. For a universal binary run `--verify-binary` once per
required triple. The check validates the file format, CPU and executable kind.
It cannot confirm operating system compatibility, runtime dependencies or that
the executable will start. Unsupported targets produce an explicit error.

Builds take a project lock. On macOS the CLI checks visible process paths
before swapping an existing app, and defers if it sees an active host or helper.
Close it and run again. This check cannot prevent a concurrent launch.
A failed post-swap check triggers rollback. Before exchanging apps, the CLI
records both file inventories in `.smart-build/pending-<name>.json`. After an
interruption, run a normal build with the same project and recipe. It checks the
live app, candidate and receipt under the project lock. A committed install is
verified again. An uncommitted swap with matching evidence is reversed before
building. A first install can be withdrawn to staging. Read-only commands and
`--stage` leave pending work untouched. If evidence conflicts, retain both
copies and the journal for inspection. Recovered staging directories and
explicitly adopted originals are kept at the paths printed by the CLI.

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
