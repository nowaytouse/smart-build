use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};
use walkdir::WalkDir;

// A reader such as head can close a report early. Keep the inspection's own
// exit status, including a failed --check. Builds retain their normal output.
fn report_line(line: std::fmt::Arguments<'_>) -> Result<()> {
    if let Err(error) = writeln!(std::io::stdout().lock(), "{line}")
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(error.into());
    }
    Ok(())
}

macro_rules! reportln {
    ($($args:tt)*) => { crate::report_line(format_args!($($args)*))? };
}

#[cfg(target_os = "macos")]
mod app;
mod cargo;
mod feedback;
#[cfg(target_os = "macos")]
mod guard;
mod image;
mod inspection;
mod progress;
mod provenance;
mod report;
use report::{Attempt, Blocked};
#[cfg(target_os = "macos")]
mod native;
#[cfg(any(target_os = "macos", test))]
mod publish;
mod swiftpm;
#[cfg(target_os = "macos")]
mod uuid;
mod versions;

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum Installed {
    All,
    Rust,
}

#[derive(Parser)]
#[command(version=concat!(env!("CARGO_PKG_VERSION"), " (", env!("SMART_BUILD_REVISION"), ")"),about, group=clap::ArgGroup::new("mode").args(["plan","check","status","verify","verify_binary","force","adopt","stage","cache","prune_staged","versions"]), group=clap::ArgGroup::new("inspection").args(["plan","check","status"]),
group=clap::ArgGroup::new("destination_check").args(["status","check","verify"]))]
struct Options {
    /// Print local, anonymized build diagnostics as JSON for the selected projects
    #[arg(long, exclusive = true, num_args = 0.., value_name = "PROJECT")]
    feedback: Option<Vec<PathBuf>>,
    /// Identify this CLI and other installations without executing them
    #[arg(long, exclusive = true)]
    versions: bool,
    /// Project root (defaults to the current directory)
    #[arg(default_value = ".")]
    project: PathBuf,
    /// Explicit trusted recipe, relative to the caller
    #[arg(long)]
    config: Option<PathBuf>,
    /// Write live phase, component and heartbeat events to a new JSONL file
    #[arg(long, conflicts_with_all=["inspection","verify","verify_binary","cache","prune_staged"],value_name="NEW_JSONL")]
    events: Option<PathBuf>,
    /// Limit Cargo, SwiftPM and swiftc workers for this invocation
    #[arg(short='j',long,conflicts_with_all=["verify","verify_binary"])]
    jobs: Option<std::num::NonZeroUsize>,
    /// Target triple for a Cargo-only build, with an independent receipt per target
    #[arg(long)]
    target: Option<String>,
    /// Use the development profile for a Cargo-only build
    #[arg(long)]
    debug: bool,
    /// Show build steps and changed inputs without executing them
    #[arg(long)]
    plan: bool,
    /// Inspect the installed product, input drift and latest build attempt
    #[arg(long)]
    status: bool,
    /// Emit a single JSON report for --status, --plan or --check
    #[arg(long, requires = "inspection")]
    json: bool,
    /// Check this exact copy of a managed .app, relative to the caller (read-only)
    #[arg(long, requires = "destination_check", value_name = "APP")]
    installed: Option<PathBuf>,
    /// Compare inputs and artifacts with the last successful build
    #[arg(long)]
    check: bool,
    /// Verify recorded outputs, or inspect a signed external bundle directly
    #[arg(long)]
    verify: bool,
    /// Inspect a native binary for --target without executing it or changing the project
    #[arg(long, requires = "target", conflicts_with_all = ["config", "debug"])]
    verify_binary: Option<PathBuf>,
    /// Reassemble the app even with unchanged inputs. Cargo retains its cache
    #[arg(long)]
    force: bool,
    /// Build a verified candidate in private staging without publishing it
    #[arg(long)]
    stage: bool,
    /// Repackage without compiling, or use =rust to rebuild Swift and isolated Rust binaries
    #[arg(long, requires = "stage", num_args=0..=1, require_equals=true, default_missing_value="all")]
    from_installed: Option<Installed>,
    /// Report project state bytes and retained macOS candidates without removing files
    #[arg(long)]
    cache: bool,
    /// Remove one intact, idle --stage preview by directory name from --cache
    #[arg(long, value_name = "CANDIDATE")]
    prune_staged: Option<String>,
    /// Replace a verified same-ID legacy app once, preserving its previous bundle
    #[arg(long)]
    adopt: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Recipe {
    minimum_smart_build: Option<String>,
    bins: Vec<String>,
    packages: Vec<String>,
    features: Vec<String>,
    no_default_features: bool,
    offline: bool,
    jobs: Option<std::num::NonZeroUsize>,
    swift_package: Option<swiftpm::Package>,
    target_dir: Option<PathBuf>,
    cdylib: Option<String>,
    inputs: Vec<PathBuf>,
    env_inputs: Vec<String>,
    app: Option<Bundle>,
    external: Option<External>,
}

impl Recipe {
    fn cargo_bins(&self) -> bool {
        self.external.is_none()
            && self.swift_package.is_none()
            && (self.app.as_ref().is_none_or(|a| a.swift.is_empty()) || !self.bins.is_empty())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    name: String,
    identifier: String,
    #[serde(default)]
    executable: Option<String>,
    #[serde(default)]
    swift: Vec<PathBuf>,
    #[serde(default)]
    resources: Vec<PathBuf>,
    #[serde(default)]
    self_test: Vec<String>,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    macos: native::Mac,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    coordination: guard::Coordination,
    #[cfg(not(target_os = "macos"))]
    #[serde(default, rename = "macos")]
    _macos: Option<toml::Table>,
    #[cfg(not(target_os = "macos"))]
    #[serde(default, rename = "coordination")]
    _coordination: Option<toml::Table>,
}

impl Bundle {
    fn destination(&self) -> PathBuf {
        PathBuf::from(format!("{}.app", self.name))
    }
    fn executable(&self) -> &str {
        self.executable.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct External {
    command: Vec<String>,
    bundle: PathBuf,
    images: BTreeMap<PathBuf, PathBuf>,
}

type Hashes = BTreeMap<PathBuf, String>;
type Consumers = BTreeMap<PathBuf, Vec<String>>;
#[derive(Serialize, Deserialize)]
struct Receipt {
    #[serde(default)]
    executables: Vec<PathBuf>,
    inputs: Hashes,
    outputs: Hashes,
    #[serde(default)]
    origin: Option<provenance::Origin>,
    #[serde(default)]
    consumers: Consumers,
}

fn component(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.trim() == name
            && name != "."
            && name != ".."
            && !name.contains(['/', '\\', '\0'])
            && !name.starts_with('-'),
        "expected a single file name: {name}"
    );
    Ok(())
}

fn relative(path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty()
            && path.components().all(|c| matches!(c, Component::Normal(_))),
        "expected a project-relative path: {}",
        path.display()
    );
    Ok(())
}

fn check_executable(path: &Path) -> Result<()> {
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("inspect executable {}", path.display()))?;
    ensure!(
        meta.is_file() && meta.len() > 0,
        "invalid executable: {}",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o111 != 0,
            "missing execute permission: {}",
            path.display()
        );
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<String> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "not a regular file: {}",
        path.display()
    );
    Ok(blake3::Hasher::new()
        .update_reader(fs::File::open(path)?)?
        .finalize()
        .to_hex()
        .to_string())
}

fn snapshot(paths: impl IntoIterator<Item = PathBuf>) -> Result<Hashes> {
    let mut result = Hashes::new();
    for path in paths {
        for entry in WalkDir::new(&path).follow_root_links(false) {
            let e = entry?;
            ensure!(
                !e.file_type().is_symlink(),
                "unexpected symlink: {}",
                e.path().display()
            );
            if !e.file_type().is_dir() {
                result.insert(e.path().to_owned(), hash_file(e.path())?);
            }
        }
    }
    Ok(result)
}

fn check_minimum(minimum: &str) -> Result<()> {
    fn stable(version: &str) -> Result<[u64; 3]> {
        let mut parts = version.split('.');
        let mut result = [0; 3];
        for number in &mut result {
            *number = parts
                .next()
                .context("expected major.minor.patch")?
                .parse()?;
        }
        let [major, minor, patch] = result;
        ensure!(
            format!("{major}.{minor}.{patch}") == version,
            "expected a stable major.minor.patch version"
        );
        Ok(result)
    }
    let running = env!("CARGO_PKG_VERSION");
    ensure!(
        stable(running)? >= stable(minimum)?,
        "Smart Build {minimum} or newer required, running {running}. Update the CLI before building"
    );
    Ok(())
}

fn project_pin() -> Result<Option<String>> {
    let cwd = std::env::current_dir()?;
    // Nested workspaces such as a release worker inherit the repository pin.
    let git_root = cwd.ancestors().find(|dir| dir.join(".git").exists());
    for dir in std::iter::once(cwd.as_path()).chain(git_root.filter(|dir| *dir != cwd)) {
        let path = dir.join("SmartBuild.lock");
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
            Ok(m) => ensure!(m.is_file() && m.len() <= 42, "invalid SmartBuild.lock"),
        }
        let raw = fs::read_to_string(&path)?;
        let pin = raw
            .strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .unwrap_or(&raw);
        ensure!(
            pin.len() == 40 && pin.bytes().all(|b| b.is_ascii_hexdigit()),
            "SmartBuild.lock must contain one full Git revision"
        );
        let built = env!("SMART_BUILD_REVISION");
        ensure!(
            pin.eq_ignore_ascii_case(built),
            "SmartBuild.lock revision mismatch: expected {pin}, running {built}. Install with cargo install --locked --git https://github.com/nowaytouse/smart-build.git --rev {pin} smart-build"
        );
        return Ok(Some(pin.to_ascii_lowercase()));
    }
    Ok(None)
}

fn inputs(cfg: &Recipe, config: &Path) -> Result<Hashes> {
    let mut paths = cfg.inputs.clone();
    if cfg.swift_package.is_some() {
        paths.extend([PathBuf::from("Package.swift"), "Sources".into()]);
        if Path::new("Package.resolved").try_exists()? {
            paths.push("Package.resolved".into());
        }
    }
    if paths.is_empty() {
        if cfg.cargo_bins() || cfg.cdylib.is_some() {
            ensure!(
                Path::new("Cargo.toml").is_file(),
                "no Cargo.toml in the selected project; select a Cargo root or declare a SwiftPM product in SmartBuild.toml"
            );
            cargo::workspace_inputs(&mut paths)?;
        }
        for p in [
            "Cargo.toml",
            "Cargo.lock",
            "src",
            "crates",
            "build.rs",
            ".cargo",
            "rust-toolchain",
            "rust-toolchain.toml",
        ] {
            if Path::new(p).try_exists()? {
                paths.push(p.into());
            }
        }
    }
    if let Some(app) = &cfg.app {
        paths.extend(app.swift.iter().chain(&app.resources).cloned());
        #[cfg(target_os = "macos")]
        paths.extend(app.macos.paths());
    }
    for p in &paths {
        relative(p)?;
        for parent in p
            .ancestors()
            .skip(1)
            .take_while(|d| !d.as_os_str().is_empty())
        {
            ensure!(
                parent.symlink_metadata()?.is_dir(),
                "invalid input directory: {}",
                parent.display()
            );
        }
    }
    paths.sort();
    paths.dedup_by(|child, parent| child.starts_with(&*parent));
    let mut hashes = snapshot(paths)?;
    if let Some(pin) = project_pin()? {
        hashes.insert("<builder>".into(), pin);
    }
    // Compiler flags can change the executable with no edit to a source file.
    // Unset defaults stay absent so earlier matching receipts remain readable.
    let compiler_env = [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "MACOSX_DEPLOYMENT_TARGET",
        "SDKROOT",
        "DEVELOPER_DIR",
    ]
    .into_iter()
    .filter(|key| (cfg.cargo_bins() || cfg.cdylib.is_some()) && std::env::var_os(key).is_some());
    for key in cfg
        .env_inputs
        .iter()
        .map(String::as_str)
        .chain(compiler_env)
    {
        ensure!(
            !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "invalid environment input"
        );
        let value = std::env::var_os(key).map_or_else(
            || "unset".to_owned(),
            |s| blake3::hash(s.as_encoded_bytes()).to_hex().to_string(),
        );
        hashes.insert(format!("<env:{key}>").into(), value);
    }
    #[cfg(target_os = "macos")]
    if cfg.swift_package.is_some()
        || cfg
            .app
            .as_ref()
            .is_some_and(|a| !a.swift.is_empty() || !a.macos.helpers.is_empty())
    {
        hashes.insert("<swift-toolchain>".into(), app::swift_toolchain()?);
    }
    #[cfg(target_os = "macos")]
    if let Some(a) = &cfg.app {
        a.macos.stamp_inputs(a, &mut hashes)?;
    }
    if config.try_exists()? {
        hashes.insert("<recipe>".into(), hash_file(config)?);
    }
    Ok(hashes)
}

fn verify_outputs(old: &Receipt, cfg: &Recipe, opts: &Options) -> Result<()> {
    ensure!(!old.outputs.is_empty(), "empty output receipt");
    for path in &old.executables {
        check_executable(path)?;
    }
    compare_files(&old.outputs)?;
    if cfg.external.is_none() && cfg.swift_package.is_none() {
        let target = image::cargo_target(opts.target.as_deref())?;
        for path in old.outputs.keys() {
            image::verify(path, &target, false)?;
        }
    }
    Ok(())
}
fn compare_files<'a>(outputs: impl IntoIterator<Item = (&'a PathBuf, &'a String)>) -> Result<()> {
    for (p, expected) in outputs {
        ensure!(
            hash_file(p).with_context(|| format!("verify {}", p.display()))? == *expected,
            "artifact changed: {}",
            p.display()
        );
    }
    Ok(())
}

const STATE: &str = ".smart-build";
fn project_lock(state: &Path, read_only: bool) -> Result<Option<fs::File>> {
    if !read_only {
        fs::create_dir_all(state)?;
    }
    let path = state.join("build.lock");
    match path.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_file(), "invalid project lock"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if read_only {
                return Ok(None);
            }
        }
        Err(err) => return Err(err.into()),
    }
    let file = fs::File::options()
        .read(true)
        .write(!read_only)
        .create(!read_only)
        .truncate(false)
        .open(&path)?;
    if read_only {
        file.try_lock_shared().context("another build is active")?;
    } else {
        file.try_lock().context("another build is active")?;
    }
    Ok(Some(file))
}

fn main() -> std::process::ExitCode {
    use std::process::ExitCode;
    let mut opts = Options::parse();
    let run = (|| -> Result<bool> {
        if opts.versions {
            versions::show()?;
            return Ok(true);
        }
        if let Some(projects) = &opts.feedback {
            return feedback::show(projects);
        }
        for path in opts.installed.iter_mut().chain(opts.events.iter_mut()) {
            *path = std::path::absolute(&*path)?;
        }
        let mut pending = opts.events.take();
        let result = execute(&opts, &mut pending);
        if let (Err(error), Some(path)) = (&result, pending)
            && let Err(e) = progress::preflight_error(&path, error)
        {
            eprintln!("Warning: could not record preflight error: {e:#}");
        }
        result
    })();
    match run {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            if opts.json {
                let status = match err.downcast_ref::<fs::TryLockError>() {
                    Some(fs::TryLockError::WouldBlock) => "build_active",
                    _ => "blocked",
                };
                let reason = feedback::reason(&err);
                if let Err(error) = report_line(format_args!(
                    "{}",
                    serde_json::json!({"schema":1, "status":status, "reason":reason})
                )) {
                    eprintln!("Error writing report: {error}");
                }
            }
            eprintln!("Error: {err:#} [{}]", feedback::reason(&err));
            if !opts.json
                && matches!(
                    err.downcast_ref::<Blocked>().map(|b| b.0),
                    Some("builder_version" | "builder_pin")
                )
                && let Err(error) = versions::show()
            {
                eprintln!("Error writing versions: {error}");
            }
            ExitCode::FAILURE
        }
    }
}

fn execute(opts: &Options, pending: &mut Option<PathBuf>) -> Result<bool> {
    let config = match &opts.config {
        Some(p) => p
            .canonicalize()
            .with_context(|| format!("open --config {} relative to the caller", p.display()))?,
        None => opts.project.canonicalize()?.join("SmartBuild.toml"),
    };
    std::env::set_current_dir(&opts.project)?;
    let pin = project_pin().context(Blocked("builder_pin"))?;
    if let Some(path) = &opts.verify_binary {
        let target = opts.target.as_deref().context("missing --target")?;
        image::verify(path, target, false)?;
        reportln!("Native image verified for {target}: {}", path.display());
        return Ok(true);
    }
    let (mut cfg, recipe_hash): (Recipe, _) = if config.try_exists()? {
        let bytes = fs::read_to_string(&config)?;
        (
            toml::from_str(&bytes).context(Blocked("recipe"))?,
            Some(blake3::hash(bytes.as_bytes()).to_hex().to_string()),
        )
    } else {
        (Recipe::default(), None)
    };
    cfg.jobs = opts.jobs.or(cfg.jobs);
    if let Some(minimum) = &cfg.minimum_smart_build {
        check_minimum(minimum).context(Blocked("builder_version"))?;
    }
    validate_recipe(&cfg, opts).context(Blocked("recipe"))?;
    let state = Path::new(STATE);
    if state.try_exists()? {
        ensure!(
            state.symlink_metadata()?.is_dir(),
            "invalid state directory"
        );
    }
    if cfg
        .inputs
        .iter()
        .any(|path| path == Path::new("SmartBuild.lock"))
    {
        pin.as_ref()
            .context("missing required SmartBuild.lock")
            .context(Blocked("builder_pin"))?;
    }
    let read_only = opts.plan || opts.check || opts.verify || opts.status || opts.cache;
    let _lock = project_lock(state, read_only)?;
    let receipt = state.join(if let Some(app) = &cfg.app {
        format!("app-{}.json", app.name)
    } else if cfg.external.is_some() {
        "external.json".into()
    } else if opts.debug {
        format!("dev-{}.json", opts.target.as_deref().unwrap_or("default"))
    } else if let Some(target) = &opts.target {
        format!("receipt-{target}.json")
    } else if cfg.swift_package.is_some() {
        "swift-package.json".into()
    } else {
        "receipt.json".into()
    });
    let previous: Option<Receipt> = if receipt.try_exists()? {
        Some(serde_json::from_slice(&fs::read(&receipt)?).context(Blocked("receipt"))?)
    } else {
        None
    };
    #[cfg(not(target_os = "macos"))]
    ensure!(
        opts.plan || (cfg.app.is_none() && cfg.external.is_none()),
        "app operations require macOS"
    );
    // An explicit version floor can replace an earlier pin without discarding its receipt.
    if cfg.minimum_smart_build.is_none()
        && previous
            .as_ref()
            .is_some_and(|r| r.inputs.contains_key(Path::new("<builder>")))
    {
        pin.as_ref()
            .context("SmartBuild.lock removed since the last pinned build")
            .context(Blocked("builder_pin"))?;
    }
    #[cfg(target_os = "macos")]
    if let Some(a) = &cfg.app {
        app::recovery::reconcile(
            a,
            previous.as_ref(),
            read_only || opts.stage || opts.prune_staged.is_some(),
        )
        .context(Blocked("publication_recovery"))?;
        if opts.cache || opts.prune_staged.is_some() {
            app::staged::manage(a, opts.prune_staged.as_deref())?;
            return Ok(true);
        }
    }
    if opts.verify {
        if cfg.external.is_none() {
            let old = previous.as_ref().context("no build receipt for this configuration. Check --target and --debug or run a build first")?;
            ensure!(
                old.inputs.get(Path::new("<recipe>")) == recipe_hash.as_ref(),
                "recipe differs from build receipt"
            );
        }
        #[cfg(target_os = "macos")]
        if let Some(e) = &cfg.external {
            app::audit(e)?;
            reportln!("External signature and {} images verified", e.images.len());
            return Ok(true);
        }
        ensure!(
            cfg.external.is_none(),
            "external app verification requires macOS"
        );
        if cfg.app.is_none() {
            verify_outputs(previous.as_ref().context("no build receipt")?, &cfg, opts)?;
        }
        #[cfg(target_os = "macos")]
        if let Some(a) = &cfg.app {
            app::verify_at(
                a,
                previous.as_ref().context("no build receipt")?,
                opts.installed.as_deref().unwrap_or(&a.destination()),
            )?;
        }
        reportln!("Recorded artifacts verified. Source freshness not checked.");
        return Ok(true);
    }
    let before = inputs(&cfg, &config).context(Blocked("inputs"))?;
    ensure!(
        before.get(Path::new("<builder>")) == pin.as_ref(),
        "SmartBuild.lock changed during planning"
    );
    ensure!(
        before.get(Path::new("<recipe>")) == recipe_hash.as_ref(),
        "recipe changed during planning"
    );
    if read_only {
        return report::inspect(&cfg, opts, &receipt, previous.as_ref(), &before, &config);
    }
    let origin = provenance::Origin::capture(&cfg, &before, &config)?;
    let changes = report::changes(previous.as_ref(), &before, |line| {
        println!("{line}");
        Ok(())
    })?;
    let prior = report::prior(&receipt);
    let profile = if opts.force || opts.stage || opts.adopt {
        String::new()
    } else {
        report::profile(&cfg, previous.as_ref(), &before)
    };
    let estimate = report::estimate(&prior.samples, &changes, &profile).ok();
    progress::monitor(pending.take().as_deref(), estimate, |events| {
        Attempt::run(&receipt, changes, events, prior, profile, |attempt| {
            let mut outputs = Hashes::new();
            let mut consumers = Consumers::new();
            #[cfg(target_os = "macos")]
            if let Some(app) = &cfg.app
                && !opts.stage
                && app.destination().try_exists()?
            {
                // Fail fast when a production task already owns the app. Publication reacquires the locks.
                attempt.phase("coordination");
                drop(
                    app.coordination
                        .acquire()
                        .context(Blocked("app_coordination"))?,
                );
            }
            if let Some(package) = &cfg.swift_package {
                attempt.phase("swiftpm");
                outputs = package.build(cfg.jobs, attempt)?;
            } else if let Some(e) = &cfg.external {
                ensure!(
                    opts.config.is_some(),
                    "explicit --config required to run a trusted external builder"
                );
                attempt.phase("external");
                #[cfg(not(target_os = "macos"))]
                anyhow::bail!("{} requires macOS", e.bundle.display());
                #[cfg(target_os = "macos")]
                {
                    let mut cmd = Command::new(&e.command[0]);
                    cmd.args(&e.command[1..]);

                    attempt.child_status(cmd.status()?, "project builder")?;
                    app::audit(e)?;
                    outputs.extend(snapshot([e.bundle.clone()])?);
                }
            } else {
                let artifacts = cargo::build(
                    &cfg,
                    opts,
                    previous.as_ref(),
                    &before,
                    &mut outputs,
                    &mut consumers,
                    attempt,
                )?;
                attempt.phase("verification");
                if opts.from_installed.is_none() && !artifacts.bins.is_empty() {
                    println!("Cargo executables: {}", artifacts.bins.len());
                }
                if let Some(a) = &cfg.app {
                    #[cfg(not(target_os = "macos"))]
                    anyhow::bail!("{} requires macOS", a.name);
                    #[cfg(target_os = "macos")]
                    {
                        let current = || {
                            ensure!(
                                inputs(&cfg, &config)? == before,
                                "inputs changed during build"
                            );
                            if opts.from_installed.is_some() {
                                app::verify_at(
                                    a,
                                    previous.as_ref().context("missing receipt")?,
                                    &a.destination(),
                                )?;
                            }
                            compare_files(&outputs)
                        };
                        return app::deploy(
                            app::Deployment {
                                a,
                                products: &artifacts,
                                outputs: &outputs,
                                origin: &origin,
                                old: previous.as_ref(),
                                inputs: &before,
                                opts,
                                jobs: cfg.jobs,
                            },
                            attempt,
                            current,
                            |bundle_files| {
                                let mut all = outputs.clone();
                                all.extend(bundle_files);
                                save(
                                    &receipt,
                                    &before,
                                    &all,
                                    &origin,
                                    &consumers,
                                    previous.as_ref().map(|old| (old, &artifacts.inherited)),
                                )
                            },
                        );
                    }
                }
            }
            ensure!(
                inputs(&cfg, &config)? == before,
                "inputs changed during build; receipt not updated"
            );
            save(&receipt, &before, &outputs, &origin, &consumers, None)
        })
    })?;
    Ok(true)
}

fn validate_recipe(cfg: &Recipe, opts: &Options) -> Result<()> {
    ensure!(
        opts.installed.is_none() || cfg.app.is_some(),
        "--installed requires a managed app recipe"
    );
    if let Some(dir) = &cfg.target_dir {
        relative(dir)?;
        let mut prefix = PathBuf::new();
        for c in dir.components() {
            prefix.push(c);
            match prefix.symlink_metadata() {
                Ok(m) => ensure!(m.is_dir(), "unsafe target directory: {}", prefix.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e.into()),
            }
        }
    }
    if cfg.external.is_some() || cfg.swift_package.is_some() {
        ensure!(
            cfg.app.is_none()
                && cfg.bins.is_empty()
                && cfg.packages.is_empty()
                && cfg.features.is_empty()
                && !cfg.no_default_features
                && !cfg.offline
                && cfg.target_dir.is_none()
                && cfg.cdylib.is_none()
                && !opts.debug
                && opts.target.is_none(),
            "Cargo settings cannot be combined with a Swift package or external build"
        );
    }
    if let Some(package) = &cfg.swift_package {
        ensure!(cfg.external.is_none(), "choose one build backend");
        package.validate()?;
    }
    ensure!(
        !opts.debug || cfg.app.is_none(),
        "--debug is for Cargo-only builds"
    );
    if let Some(target) = &opts.target {
        ensure!(cfg.app.is_none(), "--target is for Cargo-only builds");
        component(target)?;
        ensure!(
            target
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "invalid target triple"
        );
    }
    for feature in &cfg.features {
        ensure!(
            !feature.is_empty() && !feature.starts_with('-') && !feature.contains([',', ' ', '\n']),
            "invalid Cargo feature"
        );
    }
    for name in cfg.bins.iter().chain(&cfg.packages).chain(&cfg.cdylib) {
        component(name)?;
    }
    ensure!(
        cfg.cdylib.is_none() || cfg.app.is_some(),
        "cdylib requires a managed app"
    );
    if let Some(ext) = &cfg.external {
        ensure!(
            cfg.jobs.is_none()
                && !cfg.inputs.is_empty()
                && !ext.command.is_empty()
                && !ext.images.is_empty(),
            "external recipe requires explicit inputs, command and image map only"
        );
        relative(&ext.bundle)?;
        for p in ext.images.keys().chain(ext.images.values()) {
            relative(p)?;
        }
    } else if let Some(a) = &cfg.app {
        component(a.executable())?;
        ensure!(
            !a.name.is_empty()
                && a.name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                && a.executable()
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && !a.identifier.is_empty()
                && a.identifier
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b)),
            "invalid app name or identifier"
        );
        ensure!(
            !a.swift.is_empty()
                || cfg.bins.len() == 1
                || cfg.bins.iter().any(|bin| bin == a.executable()),
            "Rust app needs a single bin or one matching app.executable"
        );
        #[cfg(target_os = "macos")]
        {
            a.coordination.validate()?;
            a.macos.validate(a, cfg)?;
        }
        for path in a.swift.iter().chain(&a.resources) {
            relative(path)?;
            ensure!(path.is_file(), "expected a file: {}", path.display());
        }
        for path in &a.swift {
            ensure!(
                path.extension().is_some_and(|e| e == "swift"),
                "expected a Swift source file"
            );
        }
    }
    ensure!(
        !(opts.force || opts.adopt || opts.stage || opts.cache || opts.prune_staged.is_some())
            || cfg.app.is_some(),
        "this option requires a managed app"
    );
    Ok(())
}

fn save(
    receipt: &Path,
    inputs: &Hashes,
    outputs: &Hashes,
    origin: &provenance::Origin,
    consumers: &Consumers,
    inherited: Option<(&Receipt, &Hashes)>,
) -> Result<()> {
    ensure!(!outputs.is_empty(), "no build outputs");
    #[cfg(unix)]
    let mut executables = Vec::<&Path>::new();
    #[cfg(unix)]
    for path in outputs.keys() {
        use std::os::unix::fs::PermissionsExt;
        if path.symlink_metadata()?.permissions().mode() & 0o111 != 0 {
            executables.push(path);
        }
    }
    #[cfg(not(unix))]
    let mut executables: Vec<&Path> = Vec::new();
    let mut merged;
    let outputs = if let Some((old, kept)) = inherited.filter(|(_, k)| !k.is_empty()) {
        // These hashes describe evicted raw outputs. Never substitute signed bundle hashes.
        merged = outputs.clone();
        for (path, hash) in kept {
            ensure!(
                merged.insert(path.clone(), hash.clone()).is_none(),
                "duplicate raw output"
            );
            if old.executables.contains(path) {
                executables.push(path);
            }
        }
        &merged
    } else {
        outputs
    };
    persist(
        receipt,
        &serde_json::json!({"inputs":inputs,"outputs":outputs,"executables":executables,"origin":origin,"consumers":consumers}),
    )?;
    println!("Build verified. Receipt: {}", receipt.display());
    Ok(())
}

fn persist(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(STATE)?;
    serde_json::to_writer_pretty(&mut temp, value)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}
