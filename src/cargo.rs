use super::*;

#[derive(Default)]
pub struct Products {
    pub bins: BTreeMap<String, PathBuf>,
    pub library: Option<PathBuf>,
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
) -> Result<()> {
    cmd.args(["--locked", "--message-format=json-render-diagnostics"]);
    if cfg.offline {
        cmd.arg("--offline");
    }
    if let Some(jobs) = cfg.jobs {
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
    let mut child = cmd.stdout(Stdio::piped()).spawn().context("start Cargo")?;
    let stdout = child.stdout.take().context("missing Cargo output")?;
    let read = (|| -> Result<()> {
        let mut finished = false;
        for line in BufReader::new(stdout).lines() {
            let msg: serde_json::Value =
                serde_json::from_str(&line?).context("read Cargo artifact message")?;
            if msg["reason"] == "build-finished" {
                finished = msg["success"] == true;
            }
            if msg["reason"] != "compiler-artifact" {
                continue;
            }
            let target = &msg["target"];
            let kind = &target["kind"][0];
            let name = target["name"].as_str().context("missing target name")?;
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
        ensure!(finished, "Cargo did not finish successfully");
        Ok(())
    })();
    let status = child.wait()?;
    read?;
    ensure!(status.success(), "Cargo failed: {status}");
    Ok(())
}

pub fn build(
    cfg: &Recipe,
    opts: &Options,
    old: Option<&Receipt>,
    outputs: &mut Hashes,
) -> Result<Products> {
    let mut products = Products::default();
    let mut cached = Vec::new();
    if cfg.app.as_ref().is_none_or(|a| a.swift.is_empty()) || !cfg.bins.is_empty() {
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
        for bin in &cfg.bins {
            cmd.arg("--bin").arg(bin);
        }
        collect(&mut cmd, cfg, false, &mut products, &mut cached)?;
        ensure!(
            !products.bins.is_empty() && cfg.bins.iter().all(|b| products.bins.contains_key(b)),
            "missing binary targets"
        );
    }
    if let Some(package) = &cfg.cdylib {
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
        )?;
        ensure!(
            products.library.is_some(),
            "Cargo produced no cdylib for {package}"
        );
    }
    if products.paths().next().is_none() {
        return Ok(products);
    }
    let cache = Path::new(STATE).join("cargo.json");
    let mut known: Hashes = if cache.try_exists()? {
        serde_json::from_slice(&fs::read(&cache)?)?
    } else {
        Hashes::new()
    };
    outputs.extend(snapshot(products.paths().cloned())?);
    for path in cached {
        if let Some(hash) = known
            .get(&path)
            .or_else(|| old.and_then(|r| r.outputs.get(&path)))
        {
            ensure!(
                outputs.get(&path) == Some(hash),
                "Cargo reused a changed artifact: {}. Another build may have replaced it. Rebuild the affected package before deploying.",
                path.display()
            );
        }
    }
    let target = if cfg.app.is_some() {
        image::HOST.to_owned()
    } else {
        image::cargo_target(opts.target.as_deref())?
    };
    for binary in products.bins.values() {
        image::verify(binary, &target, false)?;
    }
    if let Some(lib) = &products.library {
        image::verify(lib, &target, true)?;
    }
    known.extend(outputs.clone());
    persist(&cache, &known)?;
    Ok(products)
}
