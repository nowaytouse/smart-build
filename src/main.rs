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

// A closed progress pipe must never interrupt a build or an atomic app exchange.
macro_rules! diagnostic {
    ($($args:tt)*) => {{ let _ = writeln!(std::io::stderr().lock(), $($args)*); }};
}

macro_rules! buildln {
    ($($args:tt)*) => {
        if let Err(e) = crate::report_line(format_args!($($args)*)) {
            diagnostic!("Warning: could not write build progress: {e}");
        }
    };
}

// Read-only reports still propagate output errors other than an early reader exit.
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
#[command(
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("SMART_BUILD_REVISION"), ")"),
    about = "Build the current project and verify its outputs.",
    after_help = "Start with smart-build --plan. Run smart-build to build, then smart-build --check to confirm.",
    group = clap::ArgGroup::new("mode").args([
        "plan", "check", "status", "verify", "verify_binary", "force", "adopt",
        "stage", "cache", "prune_staged", "versions"
    ]),
    group = clap::ArgGroup::new("inspection").args(["plan", "check", "status"]),
    group = clap::ArgGroup::new("destination_check").args(["status", "check", "verify"])
)]
struct Options {
    /// Project root
    #[arg(default_value = ".")]
    project: PathBuf,

    /// Preview changes and expected work without building
    #[arg(long, help_heading = "Inspect")]
    plan: bool,
    /// Compare inputs and outputs. Exit 1 unless they match
    #[arg(long, help_heading = "Inspect")]
    check: bool,
    /// Show the current state and last build attempt
    #[arg(long, help_heading = "Inspect")]
    status: bool,
    /// Verify outputs only, without checking source freshness
    #[arg(long, help_heading = "Inspect")]
    verify: bool,
    /// Select an exact app copy for --check, --status or --verify
    #[arg(
        long,
        help_heading = "Inspect",
        requires = "destination_check",
        value_name = "APP"
    )]
    installed: Option<PathBuf>,
    /// Include full details for --plan, --check or --status
    #[arg(long, help_heading = "Inspect", requires = "inspection")]
    json: bool,

    /// Trusted recipe path, relative to the caller
    #[arg(long, help_heading = "Build", value_name = "FILE")]
    config: Option<PathBuf>,
    /// Limit compiler workers for this run
    #[arg(short='j', long, help_heading = "Build", conflicts_with_all = ["verify","verify_binary"])]
    jobs: Option<std::num::NonZeroUsize>,
    /// Select a Cargo target with an independent receipt
    #[arg(long, help_heading = "Build", value_name = "TRIPLE")]
    target: Option<String>,
    /// Use the Cargo development profile
    #[arg(long, help_heading = "Build")]
    debug: bool,

    /// Build and test a private preview without installing it
    #[arg(long, help_heading = "Managed macOS apps")]
    stage: bool,
    /// With --stage, reuse an installation. Use =rust to allow partial rebuilds
    #[arg(long, help_heading = "Managed macOS apps", requires = "stage", num_args=0..=1,
        require_equals=true, default_missing_value="all", value_name="SCOPE")]
    from_installed: Option<Installed>,
    /// Reassemble the app. Cargo retains its cache
    #[arg(long, help_heading = "Managed macOS apps")]
    force: bool,
    /// Adopt a verified same-ID app once and keep the old copy
    #[arg(long, help_heading = "Managed macOS apps")]
    adopt: bool,
    /// List state sizes and retained previews
    #[arg(long, help_heading = "Managed macOS apps")]
    cache: bool,
    /// Remove one verified, idle preview listed by --cache
    #[arg(long, help_heading = "Managed macOS apps", value_name = "CANDIDATE")]
    prune_staged: Option<String>,

    /// Record build progress in a new JSONL file
    #[arg(long, help_heading = "Diagnostics", conflicts_with_all=["inspection","verify","verify_binary","cache","prune_staged"], value_name="NEW_JSONL")]
    events: Option<PathBuf>,
    /// Summarize local build logs as redacted JSON. No uploads
    #[arg(long, help_heading = "Diagnostics", exclusive = true, num_args = 0.., value_name = "PROJECT")]
    feedback: Option<Vec<PathBuf>>,
    /// Identify this CLI and other installations without running them
    #[arg(long, help_heading = "Diagnostics", exclusive = true)]
    versions: bool,
    /// Inspect a native executable for --target without running it
    #[arg(long, help_heading = "Diagnostics", requires = "target", conflicts_with_all = ["config", "debug"], value_name="FILE")]
    verify_binary: Option<PathBuf>,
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
    schema: u8,
    #[serde(default)]
    executables: Vec<PathBuf>,
    inputs: Hashes,
    outputs: Hashes,
    #[serde(default)]
    origin: Option<provenance::Origin>,
    #[serde(default)]
    consumers: Consumers,
    #[serde(default)]
    evidence: Option<String>,
}

// Bind the complete inventory so a valid JSON subset cannot pass verification.
fn evidence(
    inputs: &Hashes,
    outputs: &Hashes,
    executables: &[impl Serialize],
    consumers: &Consumers,
) -> Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(&(
        inputs,
        outputs,
        executables,
        consumers,
    ))?)
    .to_string())
}

impl Receipt {
    fn load(path: &Path, cfg: &Recipe, recipe: Option<&String>) -> Result<Option<Self>> {
        let Some(r): Option<Self> = read_state(path)? else {
            return Ok(None);
        };
        ensure!(
            !r.outputs.is_empty() && r.executables.iter().all(|p| r.outputs.contains_key(p)),
            "incomplete output inventory in {}",
            path.display()
        );
        match (r.schema, &r.evidence) {
            (0, None) => (), // Receipts before 0.12 did not bind the inventory.
            (1, Some(proof)) => ensure!(
                *proof == evidence(&r.inputs, &r.outputs, &r.executables, &r.consumers)?,
                "inconsistent dependency evidence or damaged receipt: {}",
                path.display()
            ),
            _ => anyhow::bail!("unsupported or incomplete receipt: {}", path.display()),
        }
        if r.inputs.get(Path::new("<recipe>")) == recipe {
            for name in &cfg.bins {
                ensure!(
                    r.outputs.keys().any(|p| cargo::matches_binary(p, name)),
                    "receipt is missing the configured binary {name}"
                );
            }
        }
        Ok(Some(r))
    }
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

fn input_path(path: &Path) -> Result<()> {
    relative(path)?;
    for parent in path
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

fn inputs(cfg: &Recipe, config: &Path, opts: &Options) -> Result<Hashes> {
    let mut paths = cfg.inputs.clone();
    let cargo = cfg.cargo_bins() || cfg.cdylib.is_some();
    if cfg.swift_package.is_some() {
        paths.extend([PathBuf::from("Package.swift"), "Sources".into()]);
        if Path::new("Package.resolved").try_exists()? {
            paths.push("Package.resolved".into());
        }
    }
    let discover = paths.is_empty();
    let metadata = if cargo {
        Some(cargo::metadata(cfg)?)
    } else {
        None
    };
    if discover && cargo {
        ensure!(
            Path::new("Cargo.toml").is_file(),
            "no Cargo.toml in the selected project; select a Cargo root or declare a SwiftPM product in SmartBuild.toml"
        );
        cargo::workspace_inputs(
            &mut paths,
            metadata.as_ref().context("missing workspace metadata")?,
        )?;
    }
    if discover || cargo {
        // Explicit source roots do not replace Cargo's build definition.
        let roots: &[&str] = if discover {
            &["src", "crates", ".cargo"]
        } else {
            &[".cargo/config.toml", ".cargo/config"]
        };
        for &p in [
            "Cargo.toml",
            "Cargo.lock",
            "build.rs",
            "rust-toolchain",
            "rust-toolchain.toml",
        ]
        .iter()
        .chain(roots)
        {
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
        input_path(p)?;
    }
    paths.sort();
    paths.dedup_by(|child, parent| child.starts_with(&*parent));
    let mut hashes = snapshot(paths)?;
    if let Some(meta) = &metadata {
        let target = cargo::target_directory(meta)?;
        if let Some(dir) = cargo::build_directory(meta)?
            && dir != target
        {
            hashes.insert(
                "<cargo-build-dir>".into(),
                blake3::hash(dir.as_os_str().as_encoded_bytes()).to_string(),
            );
        }
        if cfg.target_dir.is_none() && target != std::env::current_dir()?.join("target") {
            hashes.insert(
                "<cargo-target-dir>".into(),
                blake3::hash(target.as_os_str().as_encoded_bytes()).to_string(),
            );
        }
    }
    if let Some(pin) = project_pin()? {
        hashes.insert("<builder>".into(), pin);
    }
    // Compiler flags can change the executable with no edit to a source file.
    // Unset defaults stay absent so earlier matching receipts remain readable.
    let mut settings = Vec::new();
    if cargo {
        let triple = image::cargo_target(opts.target.as_deref())?
            .to_ascii_uppercase()
            .replace(['-', '.'], "_");
        for option in ["LINKER", "RUSTFLAGS"] {
            settings.push(format!("CARGO_TARGET_{triple}_{option}"));
        }
        // Only the selected profile can affect this product. Build job counts
        // and linker settings for unrelated platforms are not product inputs.
        let profile = if opts.debug { "DEV" } else { "RELEASE" };
        for option in [
            "OPT_LEVEL",
            "DEBUG",
            "SPLIT_DEBUGINFO",
            "STRIP",
            "DEBUG_ASSERTIONS",
            "OVERFLOW_CHECKS",
            "LTO",
            "PANIC",
            "INCREMENTAL",
            "CODEGEN_UNITS",
            "RPATH",
            "CODEGEN_BACKEND",
            "RUSTFLAGS",
        ] {
            settings.push(format!("CARGO_PROFILE_{profile}_{option}"));
        }
    }
    let compiler_env = [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "RUSTC",
        "RUSTUP_TOOLCHAIN",
        "CARGO_BUILD_RUSTC",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "MACOSX_DEPLOYMENT_TARGET",
        "SDKROOT",
        "DEVELOPER_DIR",
    ]
    .into_iter()
    .chain(settings.iter().map(String::as_str))
    .chain(cfg.target_dir.is_none().then_some("CARGO_TARGET_DIR"))
    .chain(opts.target.is_none().then_some("CARGO_BUILD_TARGET"))
    .filter(|key| cargo && std::env::var_os(key).is_some());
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
    for (path, expected) in &old.outputs {
        if let Err(issue) = inspection::check_file(path, expected, old.executables.contains(path)) {
            return Err(anyhow::Error::new(issue).context(format!(
                "artifact changed or unavailable: {}",
                path.display()
            )));
        }
    }
    if cfg.external.is_none() && cfg.swift_package.is_none() {
        let target = image::cargo_target(opts.target.as_deref())?;
        for path in old.outputs.keys() {
            image::verify(path, &target, false)
                .with_context(|| inspection::Issue::new(path, "invalid_image"))?;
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
        if !opts.json
            && opts.feedback.is_none()
            && let Some(record) = versions::conflict()
        {
            diagnostic!(
                "Warning: running smart-build {} ({}), Cargo records {record}. Reinstall with an empty --target-dir and confirm --version.",
                env!("CARGO_PKG_VERSION"),
                env!("SMART_BUILD_REVISION")
            );
        }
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
            diagnostic!("Warning: could not record preflight error: {e:#}");
        }
        result
    })();
    match run {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            if opts.json {
                let reason = feedback::reason(&err);
                let status = if reason == "build_active" {
                    reason
                } else {
                    "blocked"
                };
                if let Err(error) = report_line(format_args!(
                    "{}",
                    serde_json::json!({"schema":1, "status":status, "reason":reason,
                        "builder_version":env!("CARGO_PKG_VERSION"), "builder":env!("SMART_BUILD_REVISION"),
                        "conflicting_install_record":versions::conflict()})
                )) {
                    diagnostic!("Error writing report: {error}");
                }
            }
            diagnostic!("Error: {err:#} [{}]", feedback::reason(&err));
            if !opts.json
                && matches!(
                    err.downcast_ref::<Blocked>().map(|b| b.0),
                    Some("builder_version" | "builder_pin")
                )
                && let Err(error) = versions::show()
            {
                diagnostic!("Error writing versions: {error}");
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
    let previous =
        Receipt::load(&receipt, &cfg, recipe_hash.as_ref()).context(Blocked("receipt"))?;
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
    let mut before = inputs(&cfg, &config, opts).context(Blocked("inputs"))?;
    let prior_cargo = previous
        .as_ref()
        .filter(|_| cfg.cargo_bins() || cfg.cdylib.is_some());
    let extra = cargo::previous_inputs(&mut before, prior_cargo).context(Blocked("inputs"))?;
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
    let mut origin = provenance::Origin::capture(&cfg, &before, &config)?;
    let changes = report::changes(previous.as_ref(), &before, |line| {
        buildln!("{line}");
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
            // Drop the Cargo target guard only after the receipt (or the app)
            // has been published. This binding intentionally spans the branch.
            let artifacts;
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
                let initial_count = before.len();
                artifacts = cargo::build(
                    &cfg,
                    opts,
                    previous.as_ref(),
                    cargo::Inputs::new(&mut before, &extra)?,
                    &mut outputs,
                    &mut consumers,
                    attempt,
                )?;
                let mut changed = before.len() != initial_count;
                for key in extra {
                    if !consumers.contains_key(&key) {
                        before.remove(&key);
                        changed = true;
                    }
                }
                if changed {
                    origin.refresh_inputs(&before, &config)?;
                }
                attempt.phase("verification");
                if opts.from_installed.is_none() && !artifacts.bins.is_empty() {
                    buildln!("Cargo executables: {}", artifacts.bins.len());
                }
                if let Some(a) = &cfg.app {
                    #[cfg(not(target_os = "macos"))]
                    anyhow::bail!("{} requires macOS", a.name);
                    #[cfg(target_os = "macos")]
                    {
                        let current = || {
                            ensure!(
                                current_inputs(&cfg, &config, opts, &consumers)? == before,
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
                current_inputs(&cfg, &config, opts, &consumers)? == before,
                "inputs changed during build; receipt not updated"
            );
            compare_files(&outputs)?;
            save(&receipt, &before, &outputs, &origin, &consumers, None)
        })
    })?;
    Ok(true)
}

fn current_inputs(
    cfg: &Recipe,
    config: &Path,
    opts: &Options,
    consumers: &Consumers,
) -> Result<Hashes> {
    let mut now = inputs(cfg, config, opts)?;
    cargo::include_files(&mut now, consumers.keys(), None)?;
    Ok(now)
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
    let proof = evidence(inputs, outputs, &executables, consumers)?;
    persist(
        receipt,
        &serde_json::json!({
            "schema":1, "inputs":inputs, "outputs":outputs, "executables":executables,
            "origin":origin, "consumers":consumers, "evidence":proof
        }),
    )?;
    buildln!("Build verified. Receipt: {}", receipt.display());
    Ok(())
}

fn state_file(path: &Path) -> Result<Option<fs::File>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(m) => ensure!(
            m.is_file(),
            "expected a regular state file: {}",
            path.display()
        ),
    }
    let mut options = fs::File::options();
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.read(true).open(path)?;
    ensure!(file.metadata()?.is_file(), "invalid state file");
    Ok(Some(file))
}

fn read_state<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    state_file(path)?
        .map(|file| {
            serde_json::from_reader(BufReader::new(file))
                .with_context(|| format!("read {}", path.display()))
        })
        .transpose()
}

fn persist(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(STATE)?;
    serde_json::to_writer_pretty(&mut temp, value)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}
