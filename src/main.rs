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

#[cfg(target_os = "macos")]
mod app;
#[cfg(any(target_os = "macos", test))]
mod publish;
#[cfg(target_os = "macos")]
mod uuid;

#[derive(Parser)]
#[command(version,about, group=clap::ArgGroup::new("mode").args(["plan","check","verify","force"]))]
struct Options {
    /// Project root (defaults to the current directory)
    #[arg(default_value = ".")]
    project: PathBuf,
    /// Explicit trusted recipe, relative to the caller
    #[arg(long)]
    config: Option<PathBuf>,
    /// Show build steps and changed inputs without executing them
    #[arg(long)]
    plan: bool,
    /// Compare inputs and artifacts with the last successful build
    #[arg(long)]
    check: bool,
    /// Verify recorded outputs, or inspect a signed external bundle directly
    #[arg(long)]
    verify: bool,
    /// Reassemble the app even with unchanged inputs. Cargo retains its cache
    #[arg(long)]
    force: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Recipe {
    bins: Vec<String>,
    inputs: Vec<PathBuf>,
    app: Option<Bundle>,
    external: Option<External>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    name: String,
    identifier: String,
    #[serde(default)]
    swift: Vec<PathBuf>,
    #[serde(default)]
    resources: Vec<PathBuf>,
    #[serde(default)]
    self_test: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct External {
    command: Vec<String>,
    bundle: PathBuf,
    images: BTreeMap<PathBuf, PathBuf>,
}

type Hashes = BTreeMap<PathBuf, String>;
#[derive(Serialize, Deserialize)]
struct Receipt {
    inputs: Hashes,
    outputs: Hashes,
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

fn inputs(cfg: &Recipe, config: &Path) -> Result<Hashes> {
    let mut paths = cfg.inputs.clone();
    if paths.is_empty() {
        for p in [
            "Cargo.toml",
            "Cargo.lock",
            "src",
            "crates",
            "build.rs",
            ".cargo",
            "rust-toolchain.toml",
        ] {
            if Path::new(p).try_exists()? {
                paths.push(p.into());
            }
        }
    }
    if let Some(app) = &cfg.app {
        paths.extend(app.swift.iter().chain(&app.resources).cloned());
    }
    for p in &paths {
        relative(p)?;
    }
    paths.sort();
    paths.dedup();
    let mut hashes = snapshot(paths)?;
    #[cfg(target_os = "macos")]
    if cfg.app.as_ref().is_some_and(|a| !a.swift.is_empty()) {
        hashes.insert("<swift-toolchain>".into(), app::swift_toolchain()?);
    }
    if config.try_exists()? {
        hashes.insert("<recipe>".into(), hash_file(config)?);
    }
    Ok(hashes)
}

fn differences(label: &str, old: &Hashes, new: &Hashes) -> bool {
    let mut count = 0;
    for key in old
        .keys()
        .chain(new.keys().filter(|k| !old.contains_key(*k)))
    {
        if old.get(key) != new.get(key) {
            if count < 8 {
                println!("{label} changed: {}", key.display());
            }
            count += 1;
        }
    }
    if count > 8 {
        println!("... {} more {label} changes", count - 8);
    }
    count != 0
}

fn cargo_build(
    bins: &[String],
    old: Option<&Receipt>,
    outputs: &mut Hashes,
) -> Result<BTreeMap<String, PathBuf>> {
    let mut cmd = Command::new("cargo");
    cmd.args([
        "build",
        "--release",
        "--locked",
        "--message-format=json-render-diagnostics",
    ]);
    if bins.is_empty() {
        cmd.arg("--bins");
    }
    for bin in bins {
        cmd.arg("--bin").arg(bin);
    }
    let mut child = cmd.stdout(Stdio::piped()).spawn().context("start Cargo")?;
    let mut artifacts = BTreeMap::new();
    let mut cached = Vec::new();
    let mut duplicate = false;
    let mut finished = false;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let msg: serde_json::Value = serde_json::from_str(&line?)?;
        if msg["reason"] == "build-finished" {
            finished = msg["success"] == true;
        }
        if msg["reason"] != "compiler-artifact" || msg["target"]["kind"][0] != "bin" {
            continue;
        }
        if let (Some(name), Some(path)) =
            (msg["target"]["name"].as_str(), msg["executable"].as_str())
        {
            let status = if msg["fresh"] == true {
                cached.push(PathBuf::from(path));
                "cached"
            } else {
                "built"
            };
            println!("{status}: {name}");
            duplicate |= artifacts.insert(name.into(), PathBuf::from(path)).is_some();
        }
    }
    ensure!(
        child.wait()?.success() && finished,
        "Cargo did not finish successfully"
    );
    ensure!(
        !duplicate && !artifacts.is_empty() && bins.iter().all(|b| artifacts.contains_key(b)),
        "missing or ambiguous binary targets"
    );
    let cache = Path::new(STATE).join("cargo.json");
    let mut known: Hashes = if cache.try_exists()? {
        serde_json::from_slice(&fs::read(&cache)?)?
    } else {
        Hashes::new()
    };
    outputs.extend(snapshot(artifacts.values().cloned())?);
    for path in cached {
        if let Some(hash) = known
            .get(&path)
            .or_else(|| old.and_then(|r| r.outputs.get(&path)))
        {
            ensure!(
                outputs.get(&path) == Some(hash),
                "Cargo reused a changed artifact: {}. Another build may have replaced it. Use a fresh CARGO_TARGET_DIR and run smart-build again, or rebuild the affected package before deploying.",
                path.display()
            );
        }
    }
    known.extend(outputs.clone());
    persist(&cache, &known)?;
    Ok(artifacts)
}

fn verify_outputs(old: &Receipt) -> Result<()> {
    ensure!(!old.outputs.is_empty(), "empty output receipt");
    compare_files(&old.outputs)
}
fn compare_files(outputs: &Hashes) -> Result<()> {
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
fn main() -> Result<()> {
    let opts = Options::parse();
    let config = match &opts.config {
        Some(p) => p.canonicalize()?,
        None => opts.project.canonicalize()?.join("SmartBuild.toml"),
    };
    std::env::set_current_dir(&opts.project)?;
    let (cfg, recipe_hash): (Recipe, _) = if config.try_exists()? {
        let bytes = fs::read_to_string(&config)?;
        (
            toml::from_str(&bytes)?,
            Some(blake3::hash(bytes.as_bytes()).to_hex().to_string()),
        )
    } else {
        (Recipe::default(), None)
    };
    if let Some(ext) = &cfg.external {
        ensure!(
            cfg.app.is_none()
                && cfg.bins.is_empty()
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
        ensure!(
            !a.name.is_empty()
                && a.name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                && !a.identifier.is_empty()
                && a.identifier
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b)),
            "invalid app name or identifier"
        );
        ensure!(
            !a.swift.is_empty() || cfg.bins.len() == 1,
            "Rust app requires exactly one bin"
        );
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
        !opts.force || cfg.app.is_some(),
        "--force requires a managed app; Cargo controls its own cache"
    );
    let state = Path::new(STATE);
    if state.try_exists()? {
        ensure!(
            state.symlink_metadata()?.is_dir(),
            "invalid state directory"
        );
    }
    let read_only = opts.plan || opts.check || opts.verify;
    let _lock = if read_only {
        None
    } else {
        if !state.try_exists()? {
            fs::create_dir(state)?;
        }
        let file = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(state.join("build.lock"))?;
        file.try_lock().context("another build is active")?;
        Some(file)
    };
    let receipt = state.join(if let Some(app) = &cfg.app {
        format!("app-{}.json", app.name)
    } else if cfg.external.is_some() {
        "external.json".into()
    } else {
        "receipt.json".into()
    });
    let previous: Option<Receipt> = if receipt.try_exists()? {
        Some(serde_json::from_slice(&fs::read(&receipt)?)?)
    } else {
        None
    };
    #[cfg(not(target_os = "macos"))]
    ensure!(
        opts.plan || (cfg.app.is_none() && cfg.external.is_none()),
        "app operations require macOS"
    );
    if opts.verify {
        if cfg.external.is_none() {
            let old = previous.as_ref().context("no build receipt")?;
            ensure!(
                old.inputs.get(Path::new("<recipe>")) == recipe_hash.as_ref(),
                "recipe differs from build receipt"
            );
        }
        #[cfg(target_os = "macos")]
        if let Some(e) = &cfg.external {
            return app::audit(e);
        }
        ensure!(
            cfg.external.is_none(),
            "external app verification requires macOS"
        );
        if cfg.app.is_none() {
            verify_outputs(previous.as_ref().context("no build receipt")?)?;
        }
        #[cfg(target_os = "macos")]
        if let Some(a) = &cfg.app {
            app::verify_managed(a, previous.as_ref().context("no build receipt")?)?;
        }
        println!("Recorded artifacts verified. Source freshness not checked.");
        return Ok(());
    }
    let before = inputs(&cfg, &config)?;
    ensure!(
        before.get(Path::new("<recipe>")) == recipe_hash.as_ref(),
        "recipe changed during planning"
    );
    let changed = previous
        .as_ref()
        .is_none_or(|r| differences("input", &r.inputs, &before));
    if opts.plan {
        if previous.is_none() {
            println!("No prior build receipt");
        }
        if let Some(e) = &cfg.external {
            println!(
                "Project builder: {} then verify {} images",
                e.command[0],
                e.images.len()
            );
        } else if cfg.app.as_ref().is_none_or(|a| a.swift.is_empty()) || !cfg.bins.is_empty() {
            let targets = if cfg.bins.is_empty() {
                "all default package binaries".into()
            } else {
                cfg.bins.join(", ")
            };
            println!("Cargo release --locked: {targets} (Cargo decides freshness)");
        }
        if let Some(a) = &cfg.app {
            println!(
                "{} Swift sources, sign and verify {}.app",
                a.swift.len(),
                a.name
            );
        }
        if let Some(old) = &previous
            && let Err(e) = verify_outputs(old)
        {
            println!("Output needs attention: {e:#}");
        }
        if !changed {
            println!("Declared inputs unchanged");
        }
        return Ok(());
    }
    if opts.check {
        let old = previous.as_ref().context("no build receipt")?;
        verify_outputs(old)?;
        #[cfg(target_os = "macos")]
        if let Some(e) = &cfg.external {
            app::audit(e)?;
        } else if let Some(a) = &cfg.app {
            app::verify_managed(a, previous.as_ref().context("no build receipt")?)?;
        }
        ensure!(!changed, "declared inputs changed");
        println!("Declared inputs and recorded outputs match.");
        return Ok(());
    }

    let mut outputs = Hashes::new();
    if let Some(e) = &cfg.external {
        ensure!(
            opts.config.is_some(),
            "explicit --config required to run a trusted external builder"
        );
        #[cfg(not(target_os = "macos"))]
        anyhow::bail!("{} requires macOS", e.bundle.display());
        #[cfg(target_os = "macos")]
        {
            let mut cmd = Command::new(&e.command[0]);
            cmd.args(&e.command[1..]);

            ensure!(cmd.status()?.success(), "project builder failed");
            app::audit(e)?;
            outputs.extend(snapshot([e.bundle.clone()])?);
        }
    } else {
        let artifacts =
            if cfg.app.as_ref().is_some_and(|a| !a.swift.is_empty()) && cfg.bins.is_empty() {
                BTreeMap::new()
            } else {
                cargo_build(&cfg.bins, previous.as_ref(), &mut outputs)?
            };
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
                    compare_files(&outputs)
                };
                return app::deploy(
                    a,
                    &artifacts,
                    previous.as_ref(),
                    &before,
                    opts.force,
                    current,
                    |bundle_files| {
                        let mut all = outputs.clone();
                        all.extend(bundle_files);
                        save(&receipt, &before, &all)
                    },
                );
            }
        }
    }
    ensure!(
        inputs(&cfg, &config)? == before,
        "inputs changed during build; receipt not updated"
    );
    save(&receipt, &before, &outputs)
}

fn save(receipt: &Path, inputs: &Hashes, outputs: &Hashes) -> Result<()> {
    ensure!(!outputs.is_empty(), "no build outputs");
    persist(
        receipt,
        &serde_json::json!({"inputs":inputs,"outputs":outputs}),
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
