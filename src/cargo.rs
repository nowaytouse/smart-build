use super::*;
use std::collections::BTreeSet;

// Resolve target roots without executing build scripts or writing a lockfile.
pub fn metadata() -> Result<serde_json::Value> {
    let data = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps", "--frozen"])
        .output()?;
    ensure!(
        data.status.success(),
        "cannot inspect Cargo workspace: {}",
        String::from_utf8_lossy(&data.stderr).trim()
    );
    Ok(serde_json::from_slice(&data.stdout)?)
}

pub fn workspace_inputs(paths: &mut Vec<PathBuf>) -> Result<()> {
    let metadata = metadata()?;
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

#[derive(Default)]
pub struct Products {
    pub bins: BTreeMap<String, PathBuf>,
    pub library: Option<PathBuf>,
    // Keep the last raw fingerprints separate from the signed images in the app.
    #[cfg(target_os = "macos")]
    pub inherited: Hashes,
}

impl Products {
    pub fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.bins.values().chain(&self.library)
    }
}

pub fn matches_binary(path: &Path, name: &str) -> bool {
    path.is_absolute() && (path.ends_with(name) || path.ends_with(format!("{name}.exe")))
}

fn collect(
    cmd: &mut Command,
    cfg: &Recipe,
    library: bool,
    products: &mut Products,
    cached: &mut Vec<PathBuf>,
    attempt: &mut Attempt,
) -> Result<()> {
    cmd.args(["--locked", "--message-format=json-render-diagnostics"]);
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
    if let Some(dir) = &cfg.target_dir {
        cmd.arg("--target-dir").arg(dir);
    }
    #[cfg(target_os = "macos")]
    if let Some(a) = &cfg.app
        && let Some(minimum) = a.macos.minimum()?
    {
        cmd.env("MACOSX_DEPLOYMENT_TARGET", minimum);
    }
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
            let target = &msg["target"];
            let kind = &target["kind"][0];
            let name = target["name"].as_str().context("missing target name")?;
            if !fresh || kind == "bin" || kind == "cdylib" {
                let event = if fresh { "cargo_fresh" } else { "cargo_built" };
                let _ = attempt
                    .events
                    .send(progress::Event::Note(event, name.to_owned()));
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
                continue;
            };
            if fresh {
                buildln!("cached: {name}");
                cached.push(path);
            } else {
                buildln!("built: {name}");
            }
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

// Cargo may reuse an output after a source restore preserves the old mtime.
// Compare the inputs Cargo actually lists for each target.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Evidence {
    Legacy(String),
    Product {
        hash: String,
        dependencies: Option<String>,
    },
}

// Keep only project-local files. Directory entries in dep-info are build-script
// watches, not permission to recursively add a second project tree.
fn dependency_paths(path: &Path, inputs: &Hashes) -> Result<Option<Vec<PathBuf>>> {
    let Some(file) = state_file(&path.with_extension("d"))? else {
        return Ok(None);
    };
    let line = BufReader::new(file)
        .lines()
        .next()
        .context("empty Cargo dependency list")??;
    let (_, deps) = line
        .split_once(": ")
        .context("invalid Cargo dependency list")?;
    let root = std::env::current_dir()?;
    let product_dir = path.parent().context("missing Cargo product directory")?;
    let mut keys = BTreeSet::new();
    ensure!(!deps.contains('\0'), "invalid Cargo dependency path");
    for escaped in deps.replace("\\ ", "\0").split(' ') {
        let file = PathBuf::from(escaped.replace('\0', " "));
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
            if let Some(keys) = dependency_paths(path, inputs)? {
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

fn check_reuse(
    cache: &Path,
    old: Option<&Receipt>,
    inputs: &mut Hashes,
    outputs: &Hashes,
    cached: &[PathBuf],
    consumers: &mut Consumers,
    started: std::time::SystemTime,
) -> Result<BTreeMap<PathBuf, Evidence>> {
    let mut known: BTreeMap<PathBuf, Evidence> = read_state(cache)?.unwrap_or_default();
    for (path, hash) in outputs.iter() {
        let paths = dependency_paths(path, inputs)?;
        let name = path
            .file_name()
            .context("missing product name")?
            .to_string_lossy();
        if let Some(keys) = &paths {
            include_files(inputs, keys.iter(), Some(started))?;
            for key in keys.iter().filter(|p| inputs.contains_key(*p)) {
                consumers
                    .entry(key.clone())
                    .or_default()
                    .push(name.to_string());
            }
        }
        let fingerprint = |snapshot: &Hashes| {
            paths
                .as_ref()
                .map(|keys| dependency_hash(keys.iter(), snapshot))
                .transpose()
        };
        let dependencies = fingerprint(inputs)?;
        if cached.contains(path) {
            let (prior, proof) = match known.get(path) {
                Some(Evidence::Product { hash, dependencies }) => {
                    (Some(hash), dependencies.clone())
                }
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
                        None => fingerprint(&r.inputs)?,
                    }
                }
                (other, _) => other,
            };
            if let Some(expected) = expected.as_deref()
                && Some(expected) != dependencies.as_deref()
            {
                let upgrade = match (old, paths.as_deref()) {
                    (Some(r), Some(keys))
                        if r.evidence.is_none() && r.outputs.get(path) == Some(hash) =>
                    {
                        expanded_coverage(path, r, keys, inputs, expected)?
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
        known.insert(
            path.clone(),
            Evidence::Product {
                hash: hash.clone(),
                dependencies,
            },
        );
    }
    Ok(known)
}

pub fn build(
    cfg: &Recipe,
    opts: &Options,
    old: Option<&Receipt>,
    inputs: &mut Hashes,
    outputs: &mut Hashes,
    consumers: &mut Consumers,
    attempt: &mut Attempt,
) -> Result<Products> {
    #[cfg(target_os = "macos")]
    let installed = app::reuse::select(cfg, opts, old, inputs, consumers, attempt)?;
    #[cfg(not(target_os = "macos"))]
    let installed = Products::default();
    let mut products = Products::default();
    let mut cached = Vec::new();
    let changes = report::dependency_changes(old, inputs);
    let started = std::time::SystemTime::now();
    // Commit each verified Cargo step independently. A later cdylib failure
    // must not leave stale cache evidence for freshly rebuilt executables.
    let cache = Path::new(STATE).join("cargo.json");
    let mut record =
        |files: Hashes, library: bool, cached: &[PathBuf], attempt: &mut Attempt| -> Result<()> {
            attempt.phase("verification");
            let known = check_reuse(&cache, old, inputs, &files, cached, consumers, started)
                .context(Blocked("cargo_reuse"))?;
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
        collect(&mut cmd, cfg, false, &mut products, &mut cached, attempt)?;
        ensure!(
            !products.bins.is_empty()
                && needed.iter().all(|b| products.bins.contains_key(*b))
                && products
                    .bins
                    .keys()
                    .all(|name| !installed.bins.contains_key(name)),
            "missing binary targets"
        );
        record(
            snapshot(products.paths().cloned())?,
            false,
            &cached,
            attempt,
        )?;
    }
    if let Some(package) = &cfg.cdylib
        && installed.library.is_none()
    {
        cached.clear();
        attempt.phase("cargo_library");
        collect(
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
        let lib = products
            .library
            .as_ref()
            .with_context(|| format!("Cargo produced no cdylib for {package}"))?;
        record(snapshot([lib.clone()])?, true, &cached, attempt)?;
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
