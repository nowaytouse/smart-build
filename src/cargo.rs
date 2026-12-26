use super::*;
use std::collections::BTreeSet;

// Resolve target roots without executing build scripts or writing a lockfile.
pub fn metadata(cfg: &Recipe) -> Result<serde_json::Value> {
    let mut command = Command::new("cargo");
    // Metadata has no --target-dir. Match the explicit override passed to
    // build so Cargo can resolve any separate, possibly templated build-dir.
    if let Some(dir) = &cfg.target_dir {
        command.env("CARGO_TARGET_DIR", std::path::absolute(dir)?);
    }
    let data = command
        .args(["metadata", "--format-version", "1", "--no-deps", "--frozen"])
        .output()?;
    ensure!(
        data.status.success(),
        "cannot inspect Cargo workspace: {}",
        String::from_utf8_lossy(&data.stderr).trim()
    );
    Ok(serde_json::from_slice(&data.stdout)?)
}

pub fn target_directory(metadata: &serde_json::Value) -> Result<&Path> {
    let dir = Path::new(
        metadata["target_directory"]
            .as_str()
            .context("missing Cargo target directory")?,
    );
    ensure!(dir.is_absolute(), "relative Cargo target directory");
    Ok(dir)
}

pub fn build_directory(metadata: &serde_json::Value) -> Result<Option<&Path>> {
    let Some(value) = metadata.get("build_directory") else {
        // Older Cargo releases do not expose separate intermediate artifacts.
        return Ok(None);
    };
    let dir = Path::new(value.as_str().context("invalid Cargo build directory")?);
    ensure!(dir.is_absolute(), "relative Cargo build directory");
    Ok(Some(dir))
}

pub fn workspace_inputs(paths: &mut Vec<PathBuf>, metadata: &serde_json::Value) -> Result<()> {
    let root = std::env::current_dir()?;
    let local = |field: &serde_json::Value| -> Result<PathBuf> {
        let path = Path::new(field.as_str().context("missing Cargo target path")?);
        Ok(path
            .strip_prefix(&root)
            .context("workspace extends outside project; use the workspace root or declare inputs")?
            .into())
    };
    for package in metadata["packages"]
        .as_array()
        .context("missing workspace members")?
    {
        let manifest = local(&package["manifest_path"])?;
        let src = manifest
            .parent()
            .context("missing package root")?
            .join("src");
        paths.push(manifest);
        if src.try_exists()? {
            paths.push(src);
        }
        for target in package["targets"]
            .as_array()
            .context("missing Cargo targets")?
        {
            if !matches!(
                target["kind"][0].as_str(),
                Some("test" | "bench" | "example")
            ) {
                paths.push(local(&target["src_path"])?);
            }
        }
    }
    Ok(())
}

// The project lock cannot protect a final directory shared by several workspaces.
// The OS releases this guard even when a builder is killed. Never take Cargo's
// own locks, which the child needs in order to make progress.
struct TargetGuard {
    base: PathBuf,
    root: PathBuf,
    intermediate: Option<PathBuf>,
    _lock: fs::File,
}

impl TargetGuard {
    fn acquire(cfg: &Recipe) -> Result<Self> {
        let meta = metadata(cfg)?;
        let dir = target_directory(&meta)?;
        if let Some(explicit) = &cfg.target_dir {
            ensure!(
                std::path::absolute(explicit)? == dir,
                "unexpected Cargo target directory"
            );
        }
        Self::lock(dir, build_directory(&meta)?.map(Path::to_owned))
    }

    fn lock(dir: &Path, intermediate: Option<PathBuf>) -> Result<Self> {
        fs::create_dir_all(dir).context("create Cargo target directory")?;
        let root = dir.canonicalize()?;
        ensure!(root.is_dir(), "invalid Cargo target directory");
        #[cfg(unix)]
        let file = fs::File::open(&root)?;
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            // LockFileEx requires a regular file. Deny delete-sharing and open
            // reparse points themselves instead of following a substituted link.
            let file = fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(3)
                .custom_flags(0x0020_0000)
                .open(root.join(".smart-build.lock"))?;
            ensure!(file.metadata()?.is_file(), "invalid Cargo target lock");
            file
        };
        file.try_lock().context("Cargo target directory is busy or cannot be locked; retry after other builds finish or select a separate target directory")?;
        Ok(Self {
            base: std::path::absolute(dir)?,
            root,
            intermediate,
            _lock: file,
        })
    }

    // Cargo can decide to relink a unit during the second invocation, e.g.
    // after splitting a Unicode space in dep-info. Two Windows links need
    // not produce identical PE files. Nightly Cargo can retain its own
    // selection inside the first build, before releasing its file lock.
    fn retain_binaries(&self, cmd: &mut Command) -> Result<tempfile::TempDir> {
        let copies = tempfile::Builder::new()
            .prefix(".smart-build-")
            .tempdir_in(&self.base)?;
        cmd.args(["-Z", "unstable-options", "--artifact-dir"])
            .arg(copies.path());
        Ok(copies)
    }

    fn confirm_binaries(&self, copies: &Path, expected: &Hashes) -> Result<()> {
        for (path, digest) in expected {
            let witness = copies.join(path.file_name().context("missing executable name")?);
            self.check(&witness)?;
            ensure!(
                hash_file(&witness).context("read private Cargo executable")? == *digest,
                "Cargo retained a different executable. Use separate target directories."
            );
        }
        Ok(())
    }

    // A launcher may buffer all of Cargo's JSON while another command
    // replaces both the executable and its .d file. Even the same source
    // and dep-info base do not identify a feature set. Ask Cargo to select
    // the same units from its build cache into a private final directory.
    fn confirm(
        &self,
        command: &mut Command,
        expected: &Hashes,
        attempt: &mut Attempt,
    ) -> Result<()> {
        let Some(build) = &self.intermediate else {
            diagnostic!(
                "Warning: Cargo did not report its build directory. Private output comparison is unavailable. Isolate other builds."
            );
            return Ok(());
        };
        let proof = tempfile::Builder::new()
            .prefix(".smart-build-")
            .tempdir_in(&self.base)?;
        command
            .args(["--quiet", "--frozen", "--target-dir"])
            .arg(proof.path())
            .arg("--config")
            .arg(format!("build.build-dir={}", serde_json::to_string(build)?));
        let mut selected = Hashes::new();
        run_cargo(command, attempt, |msg, _| {
            for file in msg["filenames"]
                .as_array()
                .context("missing Cargo filenames")?
            {
                let path = Path::new(file.as_str().context("invalid Cargo filename")?);
                let Ok(relative) = path.strip_prefix(proof.path()) else {
                    continue;
                };
                let original = self.base.join(relative);
                if expected.contains_key(&original) {
                    self.check(path)?;
                    ensure!(
                        selected.insert(original, hash_file(path)?).is_none(),
                        "ambiguous private Cargo output"
                    );
                }
            }
            Ok(())
        })?;
        (&selected == expected).then_some(())
            .context("Cargo selected missing or different outputs. Use a separate target directory for other builds.")
            .context(Blocked("cargo_reuse"))
    }

    fn check(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .context("missing Cargo output directory")?
            .canonicalize()?;
        ensure!(
            parent.starts_with(&self.root),
            "Cargo wrote outside the locked target directory"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let held = self._lock.metadata()?;
            let current = self.root.symlink_metadata()?;
            ensure!(
                held.dev() == current.dev() && held.ino() == current.ino(),
                "Cargo target directory was replaced"
            );
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Products {
    target: Option<TargetGuard>,
    pub bins: BTreeMap<String, PathBuf>,
    pub library: Option<PathBuf>,
    // Keep the last raw fingerprints separate from the signed images in the app.
    #[cfg(target_os = "macos")]
    pub inherited: Hashes,
}

#[cfg(target_os = "macos")]
impl Products {
    pub fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.bins.values().chain(&self.library)
    }
}

pub fn matches_binary(path: &Path, name: &str) -> bool {
    path.is_absolute() && (path.ends_with(name) || path.ends_with(format!("{name}.exe")))
}

struct Collected {
    files: Hashes,
    sources: BTreeMap<PathBuf, PathBuf>,
    base: PathBuf,
}

fn run_cargo(
    cmd: &mut Command,
    attempt: &mut Attempt,
    mut artifact: impl FnMut(&serde_json::Value, bool) -> Result<()>,
) -> Result<()> {
    attempt.data.cargo_finished = None;
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start Cargo")
        .context(Blocked("cargo_start"))?;
    let stderr = child.stderr.take().context("missing Cargo diagnostics")?;
    let events = attempt.events.clone();
    let diagnostics = std::thread::spawn(move || progress::cargo_diagnostics(stderr, &events));
    let stdout = child.stdout.take().context("missing Cargo output")?;
    let mut finished = None;
    let read = (|| -> Result<()> {
        for line in BufReader::new(stdout).lines() {
            let msg: serde_json::Value =
                serde_json::from_str(&line?).context("read Cargo artifact message")?;
            if msg["reason"] == "build-finished" {
                ensure!(finished.is_none(), "duplicate Cargo completion");
                finished = Some(
                    msg["success"]
                        .as_bool()
                        .context("invalid Cargo completion")?,
                );
            }
            if msg["reason"] != "compiler-artifact" {
                continue;
            }
            ensure!(
                finished.is_none(),
                "Cargo artifact arrived after completion"
            );
            let fresh = msg["fresh"]
                .as_bool()
                .context("missing Cargo freshness evidence")?;
            artifact(&msg, fresh)?;
        }
        Ok(())
    })();
    let status = child.wait()?;
    match diagnostics.join() {
        Ok(Ok(blocked)) => attempt.data.cargo_lock_observed |= blocked,
        _ => diagnostic!("Warning: could not forward all Cargo diagnostics"),
    }
    attempt.data.cargo_finished = finished;
    let exit = attempt.child_status(status, "Cargo");
    if let Err(error) = read {
        return Err(error
            .context(format!("invalid Cargo stream ({status})"))
            .context(Blocked("cargo_stream")));
    }
    if finished == Some(false) && status.code().is_some() {
        return Err(
            anyhow::anyhow!("Cargo reported an unsuccessful build ({status})")
                .context(Blocked("cargo_build")),
        );
    }
    exit?;
    finished
        .context("Cargo exited without build-finished")
        .context(Blocked("cargo_incomplete"))?;
    Ok(())
}

fn collect(
    cmd: &mut Command,
    cfg: &Recipe,
    library: bool,
    products: &mut Products,
    cached: &mut Vec<PathBuf>,
    attempt: &mut Attempt,
) -> Result<Collected> {
    if products.target.is_none() {
        products.target = Some(TargetGuard::acquire(cfg).context(Blocked("cargo_target"))?);
    }
    let guard = products.target.as_ref().context("missing target lock")?;
    let mut seen = Hashes::new();
    let mut sources = BTreeMap::new();
    // The final .d target must be relative to the locked directory and
    // its inputs resolve from the same base. A project-relative src/main.rs
    // alone cannot distinguish two sibling workspaces. Pass the setting to
    // this invocation only, not to any nested Cargo processes.
    cmd.args([
        "--locked",
        "--message-format=json-render-diagnostics",
        "--config",
    ])
    .arg(format!(
        "build.dep-info-basedir={}",
        serde_json::to_string(&guard.base)?
    ));
    if cfg.offline {
        cmd.arg("--offline");
    }
    let (jobs, _slot) = attempt.compiler_jobs(cfg.jobs);
    if let Some(jobs) = jobs {
        cmd.arg("--jobs").arg(jobs.to_string());
    }
    if !library {
        if cfg.no_default_features {
            cmd.arg("--no-default-features");
        }
        if !cfg.features.is_empty() {
            cmd.arg("--features").arg(cfg.features.join(","));
        }
    }
    let mut confirm = Command::new(cmd.get_program());
    confirm.args(cmd.get_args());
    if let Some(dir) = &cfg.target_dir {
        cmd.arg("--target-dir").arg(dir);
    }
    #[cfg(target_os = "macos")]
    if let Some(a) = &cfg.app
        && let Some(minimum) = a.macos.minimum()?
    {
        cmd.env("MACOSX_DEPLOYMENT_TARGET", &minimum);
        confirm.env("MACOSX_DEPLOYMENT_TARGET", minimum);
    }
    let copies = if cfg!(windows) && !library && provenance::nightly_cargo() {
        Some(
            guard
                .retain_binaries(cmd)
                .context(Blocked("cargo_target"))?,
        )
    } else {
        None
    };
    let events = attempt.events.clone();
    run_cargo(cmd, attempt, |msg, fresh| {
        let target = &msg["target"];
        let kind = &target["kind"][0];
        let name = target["name"].as_str().context("missing target name")?;
        if !fresh || kind == "bin" || kind == "cdylib" {
            let event = if fresh { "cargo_fresh" } else { "cargo_built" };
            let _ = events.send(progress::Event::Note(event, name.to_owned()));
        }
        let path = if library && kind == "cdylib" {
            let files = msg["filenames"]
                .as_array()
                .context("missing library artifacts")?;
            let mut libs = files
                .iter()
                .filter_map(|f| f.as_str())
                .map(PathBuf::from)
                .filter(|p| {
                    p.extension()
                        .is_some_and(|ext| ext == std::env::consts::DLL_EXTENSION)
                });
            let path = libs.next().context("missing dynamic library")?;
            ensure!(
                path.is_absolute()
                    && libs.next().is_none()
                    && products.library.replace(path.clone()).is_none(),
                "ambiguous cdylib, expected one dynamic library"
            );
            path
        } else if !library
            && kind == "bin"
            && (cfg.bins.is_empty() || cfg.bins.iter().any(|bin| bin == name))
        {
            component(name)?;
            let path = PathBuf::from(msg["executable"].as_str().context("missing executable")?);
            ensure!(
                matches_binary(&path, name),
                "unexpected Cargo executable for {name}"
            );
            check_executable(&path)?;
            ensure!(
                products
                    .bins
                    .insert(name.to_owned(), path.clone())
                    .is_none(),
                "ambiguous binary {name}"
            );
            path
        } else {
            return Ok(());
        };
        // Take the first digest while processing Cargo's report, before
        // waiting for a launcher or any later compiler in the pipeline.
        guard.check(&path)?;
        seen.insert(path.clone(), hash_file(&path)?);
        let source = target["src_path"]
            .as_str()
            .context("missing Cargo target source")?;
        sources.insert(path.clone(), PathBuf::from(source));
        if fresh {
            buildln!("cached: {name}");
            cached.push(path);
        } else {
            buildln!("built: {name}");
        }
        Ok(())
    })?;
    if let Some(copies) = copies {
        guard
            .confirm_binaries(copies.path(), &seen)
            .context(Blocked("cargo_reuse"))
            .context("confirm Cargo selection")?;
    } else {
        guard
            .confirm(&mut confirm, &seen, attempt)
            .context("confirm Cargo selection")?;
    }
    for path in seen.keys() {
        guard.check(path).context(Blocked("cargo_target"))?;
    }
    compare_files(&seen).context(Blocked("cargo_reuse"))?;
    Ok(Collected {
        files: seen,
        sources,
        base: guard.base.clone(),
    })
}

// Cargo may reuse an output after a source restore preserves the old mtime.
// Compare the inputs Cargo actually lists for each target.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Evidence {
    Legacy(String),
    Product {
        hash: String,
        dependencies: Option<String>,
        // Cargo may relink a previous feature configuration into the same
        // final filename. Never authorize a hit by its file digest alone.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        verified: Vec<String>,
    },
}

// Keep only project-local files. Directory entries in dep-info are build-script
// watches, not permission to recursively add a second project tree.
fn dependency_paths(
    path: &Path,
    inputs: &Hashes,
    base: Option<&Path>,
) -> Result<Option<Vec<PathBuf>>> {
    let Some(file) = state_file(&path.with_extension("d"))? else {
        return Ok(None);
    };
    let line = BufReader::new(file)
        .lines()
        .next()
        .context("empty Cargo dependency list")??;
    let (output, deps) = line
        .split_once(": ")
        .context("invalid Cargo dependency list")?;
    let root = std::env::current_dir()?;
    if let Some(dir) = base {
        let output = PathBuf::from(output.replace("\\ ", " "));
        ensure!(
            path.strip_prefix(dir).ok() == Some(output.as_path()),
            "Cargo dependency list does not match the selected target; another build may have replaced it"
        );
    }
    let product_dir = path.parent().context("missing Cargo product directory")?;
    let mut keys = BTreeSet::new();
    ensure!(!deps.contains('\0'), "invalid Cargo dependency path");
    for escaped in deps.replace("\\ ", "\0").split(' ') {
        let file = PathBuf::from(escaped.replace('\0', " "));
        let file = if let Some(dir) = base {
            dir.join(file)
        } else {
            file
        };
        let local = file.strip_prefix(&root).unwrap_or(&file);
        if local.is_absolute() || local.as_os_str().is_empty() {
            continue;
        }
        let mut key = PathBuf::new();
        for part in local.components() {
            match part {
                Component::Normal(name) => key.push(name),
                Component::CurDir => (),
                Component::ParentDir if key.pop() => (),
                _ => {
                    key.clear();
                    break;
                }
            }
        }
        if !key.as_os_str().is_empty()
            && !key.starts_with(STATE)
            && !key.starts_with(".git")
            && !key.starts_with("target")
            && !root.join(&key).starts_with(product_dir)
        {
            keys.insert(key);
        }
    }
    // Cargo can split a rustc filename on tabs or Unicode whitespace. Check
    // the immediate parent only when the reported file is missing.
    let mut partial = BTreeMap::<&Path, BTreeSet<&str>>::new();
    for key in &keys {
        if !inputs.contains_key(key)
            && !key.try_exists()?
            && let Some(name) = key.file_name().and_then(|n| n.to_str())
            && let Some(parent) = key.parent()
            && (parent.as_os_str().is_empty() || parent.is_dir())
        {
            input_path(key)?;
            partial.entry(parent).or_default().insert(name);
        }
    }
    let mut found = Vec::new();
    for (parent, prefixes) in partial {
        for entry in fs::read_dir(root.join(parent))? {
            let name = entry?.file_name();
            let Some(file) = name.to_str() else { continue };
            let mut parts = file
                .split(|c: char| c != ' ' && c.is_whitespace())
                .filter(|p| !p.is_empty());
            if let Some(prefix) = parts.next()
                && prefix != file
                && prefixes.contains(prefix)
                && parts.all(|part| keys.contains(Path::new(part)))
            {
                found.push(parent.join(name));
            }
        }
    }
    keys.extend(found);
    Ok(Some(keys.into_iter().collect()))
}

pub fn include_files<'a>(
    inputs: &mut Hashes,
    keys: impl Iterator<Item = &'a PathBuf>,
    started: Option<std::time::SystemTime>,
) -> Result<Vec<PathBuf>> {
    let mut added = Vec::new();
    for key in keys {
        if inputs.contains_key(key) {
            continue;
        }
        relative(key)?;
        let meta = match key.symlink_metadata() {
            Ok(meta) if meta.is_dir() => continue,
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        input_path(key)?;
        if let Some(start) = started {
            ensure!(
                meta.modified()? <= start,
                "new dependency changed during build: {}",
                key.display()
            );
        }
        inputs.insert(key.clone(), hash_file(key)?);
        added.push(key.clone());
    }
    Ok(added)
}

pub fn previous_inputs(inputs: &mut Hashes, old: Option<&Receipt>) -> Result<Vec<PathBuf>> {
    let Some(old) = old else {
        return Ok(Vec::new());
    };
    let mut added = include_files(inputs, old.consumers.keys(), None)?;
    // An older receipt may not have recorded embedded files outside inputs.
    if old.evidence.is_none() {
        for path in old.outputs.keys().filter(|p| p.is_absolute()) {
            if let Some(keys) = dependency_paths(path, inputs, None)? {
                added.extend(include_files(inputs, keys.iter(), None)?);
            }
        }
    }
    Ok(added)
}

fn dependency_hash<'a>(keys: impl Iterator<Item = &'a PathBuf>, inputs: &Hashes) -> Result<String> {
    let relevant: BTreeMap<_, _> = keys.filter_map(|k| Some((k, inputs.get(k)?))).collect();
    Ok(blake3::hash(&serde_json::to_vec(&relevant)?).to_string())
}

// Upgrade only an unchanged Cargo hit with the entire previous dependency set intact.
fn expanded_coverage(
    path: &Path,
    old: &Receipt,
    keys: &[PathBuf],
    inputs: &Hashes,
    expected: &str,
) -> Result<bool> {
    let prior = || keys.iter().filter(|k| old.inputs.contains_key(*k));
    if prior().next().is_none()
        || dependency_hash(prior(), &old.inputs)? != expected
        || dependency_hash(prior(), inputs)? != expected
    {
        return Ok(false);
    }
    let built = path.metadata()?;
    let mut expanded = false;
    for key in keys
        .iter()
        .filter(|p| !old.inputs.contains_key(*p) && inputs.contains_key(*p))
    {
        let meta = key.symlink_metadata()?;
        if meta.modified()? > built.modified()? {
            return Ok(false);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (meta.ctime(), meta.ctime_nsec()) > (built.mtime(), built.mtime_nsec()) {
                return Ok(false);
            }
        }
        expanded = true;
    }
    Ok(expanded)
}

fn recorded_dependencies(old: &Receipt, name: &str) -> Result<Option<String>> {
    let mut keys = old
        .consumers
        .iter()
        .filter(|(_, list)| list.iter().any(|n| n == name))
        .map(|(key, _)| key)
        .peekable();
    if keys.peek().is_none() {
        return Ok(None);
    }
    dependency_hash(keys, &old.inputs).map(Some)
}

// Check that the receipt's consumer map still covers every retained Cargo fingerprint.
#[cfg(target_os = "macos")]
pub fn confirm_installed<'a>(
    old: &Receipt,
    paths: impl Iterator<Item = &'a PathBuf>,
) -> Result<()> {
    let known: BTreeMap<PathBuf, Evidence> =
        read_state(&Path::new(STATE).join("cargo.json"))?.context("missing Cargo fingerprints")?;
    for path in paths {
        let name = path
            .file_name()
            .context("missing binary name")?
            .to_string_lossy();
        let Some(Evidence::Product {
            hash,
            dependencies: Some(digest),
            ..
        }) = known.get(path)
        else {
            anyhow::bail!("missing Cargo fingerprint for {name}");
        };
        ensure!(
            old.outputs.get(path) == Some(hash)
                && recorded_dependencies(old, &name)?.as_ref() == Some(digest),
            "inconsistent dependency evidence for {name}"
        );
    }
    Ok(())
}

// Include every declared input in each variant, plus only that product's
// dependency list. A file embedded by feature B may still be tracked for the
// previous receipt while Cargo is restoring feature A.
pub struct Inputs<'a> {
    all: &'a mut Hashes,
    declared: String,
}

impl<'a> Inputs<'a> {
    pub fn new(all: &'a mut Hashes, previous_only: &[PathBuf]) -> Result<Self> {
        let extra: BTreeSet<_> = previous_only.iter().collect();
        let declared = dependency_hash(all.keys().filter(|key| !extra.contains(*key)), all)?;
        Ok(Self { all, declared })
    }
}

fn check_reuse(
    cache: &Path,
    old: Option<&Receipt>,
    snapshot: &mut Inputs<'_>,
    selected: &Collected,
    cached: &[PathBuf],
    consumers: &mut Consumers,
    started: std::time::SystemTime,
) -> Result<BTreeMap<PathBuf, Evidence>> {
    let inputs = &mut *snapshot.all;
    let mut known: BTreeMap<PathBuf, Evidence> = read_state(cache)?.unwrap_or_default();
    let root = std::env::current_dir()?;
    for (path, hash) in &selected.files {
        // An independent Cargo process does not take our lock. Its output
        // could already be in place when buffered JSON reaches the builder.
        let keys = dependency_paths(path, inputs, Some(&selected.base))?
            .context("missing Cargo dependency list")?;
        let source = selected
            .sources
            .get(path)
            .context("missing Cargo target source")?
            .strip_prefix(&root)
            .context("Cargo target source is outside this project")?;
        ensure!(
            keys.iter().any(|key| key == source),
            "Cargo output does not belong to the reported target; another build may have replaced it"
        );
        let name = path
            .file_name()
            .context("missing product name")?
            .to_string_lossy();
        include_files(inputs, keys.iter(), Some(started))?;
        for key in keys.iter().filter(|p| inputs.contains_key(*p)) {
            consumers
                .entry(key.clone())
                .or_default()
                .push(name.to_string());
        }
        let dependencies = dependency_hash(keys.iter(), inputs)?;
        let mut verified = match known.get(path) {
            Some(Evidence::Product { verified, .. }) => verified.clone(),
            _ => Vec::new(),
        };
        let key = serde_json::to_vec(&(path, &snapshot.declared, &dependencies, hash))?;
        let variant = blake3::hash(&key).to_string();
        if cached.contains(path) && !verified.contains(&variant) {
            let (prior, proof) = match known.get(path) {
                Some(Evidence::Product {
                    hash, dependencies, ..
                }) => (Some(hash), dependencies.clone()),
                Some(Evidence::Legacy(hash)) => (Some(hash), None),
                None => (old.and_then(|r| r.outputs.get(path)), None),
            };
            ensure!(
                prior.is_none_or(|value| value == hash),
                "Cargo reused a changed artifact: {}. Another build may have replaced it. Rebuild the affected package before deploying.",
                path.display()
            );
            let expected = match (proof, old) {
                (None, Some(r)) if r.outputs.get(path) == Some(hash) => {
                    // Missing cache files must not shrink the last verified dependency set.
                    match recorded_dependencies(r, &name)? {
                        Some(digest) => Some(digest),
                        None => Some(dependency_hash(keys.iter(), &r.inputs)?),
                    }
                }
                (other, _) => other,
            };
            if let Some(expected) = expected.as_deref()
                && expected != dependencies
            {
                let upgrade = match old {
                    Some(r) if r.evidence.is_none() && r.outputs.get(path) == Some(hash) => {
                        expanded_coverage(path, r, &keys, inputs, expected)?
                    }
                    _ => false,
                };
                ensure!(
                    upgrade,
                    "Cargo reported a cache hit with changed dependencies for {}. Rebuild this target in a fresh target directory before publishing.",
                    path.display()
                );
                buildln!("Tracking additional inputs for {}", path.display());
            }
        }
        verified.retain(|v| v != &variant);
        verified.insert(0, variant);
        verified.truncate(8);
        known.insert(
            path.clone(),
            Evidence::Product {
                hash: hash.clone(),
                dependencies: Some(dependencies),
                verified,
            },
        );
    }
    Ok(known)
}

pub fn build(
    cfg: &Recipe,
    opts: &Options,
    old: Option<&Receipt>,
    mut inputs: Inputs<'_>,
    outputs: &mut Hashes,
    consumers: &mut Consumers,
    attempt: &mut Attempt,
) -> Result<Products> {
    #[cfg(target_os = "macos")]
    let installed = app::reuse::select(cfg, opts, old, inputs.all, consumers, attempt)?;
    #[cfg(not(target_os = "macos"))]
    let installed = Products::default();
    let mut products = Products::default();
    let mut cached = Vec::new();
    let changes = report::dependency_changes(old, inputs.all);
    let started = std::time::SystemTime::now();
    // Commit each verified Cargo step independently. A later cdylib failure
    // must not leave stale cache evidence for freshly rebuilt executables.
    let cache = Path::new(STATE).join("cargo.json");
    let mut record = |selection: Collected,
                      library: bool,
                      cached: &[PathBuf],
                      attempt: &mut Attempt|
     -> Result<()> {
        attempt.phase("verification");
        let known = check_reuse(
            &cache,
            old,
            &mut inputs,
            &selection,
            cached,
            consumers,
            started,
        )
        .context(Blocked("cargo_reuse"))?;
        let files = selection.files;
        let target = if cfg.app.is_some() {
            image::HOST.to_owned()
        } else {
            image::cargo_target(opts.target.as_deref())?
        };
        for path in files.keys() {
            image::verify(path, &target, library)?;
        }
        persist(&cache, &known)?;
        for path in files.keys() {
            if cached.contains(path) {
                attempt.cargo_product(path, "reused");
                continue;
            }
            attempt.cargo_product(path, "built");
            if old.is_some_and(|r| r.outputs.contains_key(path))
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
                && let Some(&count) = changes.get(name)
            {
                attempt
                    .data
                    .cargo_rebuild_dependency_changes
                    .insert(name.to_owned(), count);
            }
        }
        outputs.extend(files);
        Ok(())
    };
    let needed: Vec<_> = cfg
        .bins
        .iter()
        .filter(|name| !installed.bins.contains_key(*name))
        .collect();
    if cfg.cargo_bins() && (cfg.bins.is_empty() || !needed.is_empty()) {
        attempt.phase("cargo");
        let mut cmd = Command::new("cargo");
        cmd.arg("build");
        if !opts.debug {
            cmd.arg("--release");
        }
        if let Some(triple) = &opts.target {
            cmd.arg("--target").arg(triple);
        }
        for package in &cfg.packages {
            cmd.arg("-p").arg(package);
        }
        if cfg.bins.is_empty() {
            cmd.arg("--bins");
        }
        for bin in &needed {
            cmd.arg("--bin").arg(bin);
        }
        let files = collect(&mut cmd, cfg, false, &mut products, &mut cached, attempt)?;
        ensure!(
            !products.bins.is_empty()
                && needed.iter().all(|b| products.bins.contains_key(*b))
                && products
                    .bins
                    .keys()
                    .all(|name| !installed.bins.contains_key(name)),
            "missing binary targets"
        );
        record(files, false, &cached, attempt)?;
    }
    if let Some(package) = &cfg.cdylib
        && installed.library.is_none()
    {
        cached.clear();
        attempt.phase("cargo_library");
        let files = collect(
            Command::new("cargo").args([
                "rustc",
                "--release",
                "-p",
                package,
                "--lib",
                "--crate-type",
                "cdylib",
            ]),
            cfg,
            true,
            &mut products,
            &mut cached,
            attempt,
        )?;
        products
            .library
            .as_ref()
            .with_context(|| format!("Cargo produced no cdylib for {package}"))?;
        record(files, true, &cached, attempt)?;
        compare_files(&*outputs)?;
    }
    products.bins.extend(installed.bins);
    products.library = products.library.or(installed.library);
    #[cfg(target_os = "macos")]
    {
        products.inherited = installed.inherited;
    }
    Ok(products)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_build_copy_detects_a_replaced_executable() -> Result<()> {
        if !provenance::nightly_cargo() {
            return Ok(());
        }
        let project = tempfile::tempdir()?;
        let dir = project.path();
        fs::create_dir(dir.join("src"))?;
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname='observer'\nversion='0.1.0'\nedition='2021'\n",
        )?;
        let asset = "title\u{2003}v1.txt";
        fs::write(dir.join(asset), "one")?;
        fs::write(
            dir.join("src/main.rs"),
            format!(r#"fn main(){{println!("{{}}",include_str!("../{asset}"));}}"#),
        )?;
        let base = dir.join("target");
        let guard = TargetGuard::lock(&base, None)?;
        let mut build = Command::new("cargo");
        build
            .current_dir(dir)
            .args(["build", "--offline", "--quiet", "--target-dir"])
            .arg(&base);
        let copies = guard.retain_binaries(&mut build)?;
        assert!(build.status()?.success());
        let exe = format!("observer{}", std::env::consts::EXE_SUFFIX);
        let path = base.join("debug").join(&exe);
        let mut expected = Hashes::from([(path.clone(), hash_file(&path)?)]);
        guard.confirm_binaries(copies.path(), &expected)?;
        fs::rename(&path, path.with_extension("prior"))?;
        fs::write(&path, b"another build")?;
        expected.insert(path.clone(), hash_file(&path)?);
        assert!(guard.confirm_binaries(copies.path(), &expected).is_err());
        fs::remove_file(copies.path().join(exe))?;
        assert!(guard.confirm_binaries(copies.path(), &expected).is_err());
        Ok(())
    }
}
