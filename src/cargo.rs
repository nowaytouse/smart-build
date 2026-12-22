use super::*;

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
            let target = &msg["target"];
            let kind = &target["kind"][0];
            let name = target["name"].as_str().context("missing target name")?;
            if msg["fresh"] != true || kind == "bin" || kind == "cdylib" {
                let event = if msg["fresh"] == true {
                    "cargo_fresh"
                } else {
                    "cargo_built"
                };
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
                    libs.next().is_none() && products.library.replace(path.clone()).is_none(),
                    "ambiguous cdylib, expected one dynamic library"
                );
                path
            } else if !library
                && kind == "bin"
                && (cfg.bins.is_empty() || cfg.bins.iter().any(|bin| bin == name))
            {
                component(name)?;
                let path = PathBuf::from(msg["executable"].as_str().context("missing executable")?);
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
            if msg["fresh"] == true {
                println!("cached: {name}");
                cached.push(path);
            } else {
                println!("built: {name}");
            }
        }
        Ok(())
    })();
    let status = child.wait()?;
    match diagnostics.join() {
        Ok(Ok(blocked)) => attempt.data.cargo_lock_observed |= blocked,
        _ => eprintln!("Warning: could not forward all Cargo diagnostics"),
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
// Only compare declared inputs Cargo actually lists for this particular target.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Evidence {
    Legacy(String),
    Product {
        hash: String,
        dependencies: Option<String>,
    },
}

fn dependency_hash(
    path: &Path,
    inputs: &Hashes,
    consumers: Option<&mut Consumers>,
) -> Result<Option<String>> {
    let dep = path.with_extension("d");
    match dep.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(m) => ensure!(m.is_file(), "invalid Cargo dependency file"),
    }
    let raw = fs::read_to_string(&dep)?;
    let (_, deps) = raw
        .lines()
        .next()
        .and_then(|line| line.split_once(": "))
        .context("invalid Cargo dependency list")?;
    let root = std::env::current_dir()?;
    let mut relevant = BTreeMap::new();
    for escaped in deps.replace("\\ ", "\0").split(' ') {
        let file = PathBuf::from(escaped.replace('\0', " "));
        let key = file.strip_prefix(&root).unwrap_or(&file);
        if let Some(hash) = inputs.get(key) {
            relevant.insert(key.to_owned(), hash);
        }
    }
    if let Some(map) = consumers {
        let component = path
            .file_name()
            .context("missing product name")?
            .to_string_lossy();
        for key in relevant.keys() {
            map.entry(key.clone())
                .or_default()
                .push(component.to_string());
        }
    }
    Ok(Some(
        blake3::hash(&serde_json::to_vec(&relevant)?)
            .to_hex()
            .to_string(),
    ))
}

// Check that the receipt's consumer map still covers every retained Cargo fingerprint.
#[cfg(target_os = "macos")]
pub fn confirm_installed<'a>(
    old: &Receipt,
    paths: impl Iterator<Item = &'a PathBuf>,
) -> Result<()> {
    let known: BTreeMap<PathBuf, Evidence> = serde_json::from_slice(
        &fs::read(Path::new(STATE).join("cargo.json")).context("missing Cargo fingerprints")?,
    )?;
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
        let deps: BTreeMap<_, _> = old
            .inputs
            .iter()
            .filter(|(p, _)| {
                old.consumers
                    .get(*p)
                    .is_some_and(|list| list.iter().any(|n| n == &name))
            })
            .collect();
        ensure!(
            !deps.is_empty()
                && old.outputs.get(path) == Some(hash)
                && blake3::hash(&serde_json::to_vec(&deps)?).to_hex().as_str() == digest,
            "inconsistent dependency evidence for {name}"
        );
    }
    Ok(())
}

fn check_reuse(
    cache: &Path,
    old: Option<&Receipt>,
    inputs: &Hashes,
    outputs: &Hashes,
    cached: &[PathBuf],
    consumers: &mut Consumers,
) -> Result<BTreeMap<PathBuf, Evidence>> {
    let mut known: BTreeMap<PathBuf, Evidence> = if cache.try_exists()? {
        serde_json::from_slice(&fs::read(cache)?)?
    } else {
        BTreeMap::new()
    };
    for (path, hash) in outputs.iter() {
        let dependencies = dependency_hash(path, inputs, Some(consumers))?;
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
            let expected = match proof {
                None if prior.is_some()
                    && old.is_some_and(|r| r.outputs.get(path) == Some(hash)) =>
                {
                    dependency_hash(path, &old.context("missing prior receipt")?.inputs, None)?
                }
                other => other,
            };
            ensure!(
                expected.is_none() || expected == dependencies,
                "Cargo reported a cache hit with changed dependencies for {}. Rebuild this target in a fresh target directory before publishing.",
                path.display()
            );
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
    inputs: &Hashes,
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
    // Commit each verified Cargo step independently. A later cdylib failure
    // must not leave stale cache evidence for freshly rebuilt executables.
    let cache = Path::new(STATE).join("cargo.json");
    let mut record =
        |files: Hashes, library: bool, cached: &[PathBuf], attempt: &mut Attempt| -> Result<()> {
            attempt.phase("verification");
            let known = check_reuse(&cache, old, inputs, &files, cached, consumers)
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
