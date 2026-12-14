# Smart Build

A CLI for incremental Cargo builds and verified local macOS app deployment.
It uses Cargo's artifact messages, assembles optional Rust or Swift hosts, and
checks the installed bundle before retiring the previous one. No background service.

## Start

Use a recent Rust toolchain. macOS app work also requires Xcode command line tools.

```sh
cargo install --locked --path .
smart-build --plan
smart-build
smart-build --check
```

Run in a trusted project, or pass its directory as a positional argument.
By default Cargo runs a locked release build of binary targets. Commit a
Cargo.lock first. Cargo controls compilation and dependency freshness.

| Command | Contract |
| --- | --- |
| `smart-build --plan` | Report declared input differences and planned steps without compiling or deploying. |
| `smart-build` | Build, then write a local receipt only after success. |
| `smart-build --verify` | Check recorded binaries or the managed app on disk. No claim about source freshness or a running process. |
| `smart-build --check` | Compare declared input hashes and recorded outputs, including the app when configured. Requires a receipt. |
| `smart-build --force` | Reassemble a managed app, retaining Cargo's cache. |

Ignore `.smart-build/` and your generated app in version control. Receipts
contain machine-local paths. Keep the managed app receipt while using that app.
The tool refuses to take ownership of an existing app without its receipt.

If Cargo reports a cache hit but the executable differs from the previous
build, deployment stops. A separate Cargo invocation can cause this too.
Set `CARGO_TARGET_DIR` to a fresh directory for the project and rebuild there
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

## Existing builders

```sh
smart-build ../Pemia --config examples/pemia.toml --plan
smart-build ../Pemia --config examples/pemia.toml --verify
smart-build ../Pemia --config examples/pemia.toml
```

The first two commands are read-only. External verification compares the app
signature and each declared Mach-O UUID and architecture against local build
artifacts. This also works without a receipt. The third runs the trusted
command from the explicit recipe, then audits its output. The external builder
owns deployment, rollback and any application-specific production locks.
An audit failure cannot undo side effects of an external command.

## Development

Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`
and `cargo test --locked`. Tests use disposable projects and local ad hoc signing.

MIT. The macOS exchange and Mach-O identity routines were adapted from
[Pemia Smart Build](https://github.com/nowaytouse/Pemia/blob/6e094161/crates/dev/src/bin/smart_build.rs).
See [LICENSE](LICENSE).
