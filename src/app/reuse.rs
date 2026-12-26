//! Reuse only independently proven components. Signed copies stay outside Cargo's target tree.
use super::*;
use std::collections::BTreeSet;

type Names = BTreeSet<String>;

pub(crate) fn automatic(a: &Bundle, old: &Receipt) -> bool {
    a.destination().is_dir() && old.outputs.keys().any(|p| p.is_absolute() && !p.exists())
}

pub(crate) fn select(
    cfg: &Recipe,
    opts: &Options,
    old: Option<&Receipt>,
    inputs: &Hashes,
    consumers: &mut Consumers,
    attempt: &mut Attempt,
) -> Result<cargo::Products> {
    let Some(a) = &cfg.app else {
        return Ok(Default::default());
    };
    let Some(old) = old else {
        ensure!(opts.from_installed.is_none(), "no installed build receipt");
        return Ok(Default::default());
    };
    let by_default = opts.from_installed.is_none();
    if by_default && (opts.force || opts.adopt || opts.stage || !automatic(a, old)) {
        return Ok(Default::default());
    }
    let rebuild = if opts.from_installed == Some(Installed::All) {
        ensure!(
            old.evidence.is_some() || !(cfg.cargo_bins() || cfg.cdylib.is_some()),
            "run a normal build once to record Cargo dependencies before repackaging"
        );
        ensure!(
            old.inputs == *inputs,
            "inputs changed since installation. Run a normal build first"
        );
        Names::new()
    } else {
        let plan = plan(cfg, a, old, inputs, by_default);
        match plan {
            Ok(names) => names,
            Err(err) if by_default => {
                diagnostic!("Checking all products with Cargo: {err:#}");
                return Ok(Default::default());
            }
            Err(err) => return Err(err),
        }
    };
    attempt.phase("installed_verification");
    let dest = a.destination();
    verify_at(a, old, &dest)?;
    let contents = dest.join("Contents");
    let mut products = cargo::Products::default();
    for name in &cfg.bins {
        if rebuild.contains(name) {
            continue;
        }
        let path = if a.swift.is_empty() && (cfg.bins.len() == 1 || name == a.executable()) {
            contents.join("MacOS").join(a.executable())
        } else {
            worker_path(a, &contents, name)
        };
        check_executable(&path)?;
        image::verify(&path, image::HOST, false)?;
        products.bins.insert(name.clone(), path);
        attempt.cargo_product(Path::new(name), "installed");
    }
    if cfg.cdylib.is_some() {
        let dir = contents.join("Frameworks");
        let mut libs = old
            .outputs
            .keys()
            .filter(|p| p.parent() == Some(&dir) && p.extension().is_some_and(|e| e == "dylib"));
        let lib = libs.next().context("missing installed cdylib")?;
        ensure!(libs.next().is_none(), "ambiguous installed cdylib");
        image::verify(lib, image::HOST, true)?;
        products.library = Some(lib.clone());
        attempt.cargo_product(lib, "installed");
    }

    if by_default {
        for (path, hash) in &old.outputs {
            if !path.starts_with(&dest)
                && !rebuild
                    .iter()
                    .any(|name| path.file_name() == Some(name.as_ref()))
            {
                products.inherited.insert(path.clone(), hash.clone());
            }
        }
    }
    for (p, names) in &old.consumers {
        let keep: Vec<_> = names
            .iter()
            .filter(|n| !rebuild.contains(*n))
            .cloned()
            .collect();
        if !keep.is_empty() {
            consumers.insert(p.clone(), keep);
        }
    }
    buildln!("Reusing installed components from {}", dest.display());
    Ok(products)
}

pub(crate) fn plan(
    cfg: &Recipe,
    a: &Bundle,
    old: &Receipt,
    inputs: &Hashes,
    automatic: bool,
) -> Result<Names> {
    ensure!(
        old.evidence.is_some(),
        "run a normal build once to record Cargo dependencies"
    );
    ensure!(
        !cfg.inputs.is_empty()
            && (cfg.cargo_bins() || cfg.cdylib.is_some())
            && inputs.contains_key(Path::new("Cargo.toml"))
            && inputs.contains_key(Path::new("Cargo.lock")),
        "installed Rust reuse requires explicit Cargo inputs and products"
    );
    let origin = old.origin.as_ref().context("no recorded toolchain")?;
    ensure!(
        origin.toolchain_changes().is_some_and(|t| t.is_empty())
            && origin.architecture.as_deref() == Some(std::env::consts::ARCH)
            && origin.sdk_build.is_some()
            && origin.sdk_build == provenance::sdk_build(),
        "Rust toolchain, architecture or SDK changed or unavailable"
    );
    let dest = a.destination();
    let raw = old
        .outputs
        .keys()
        .filter(|p| !p.starts_with(&dest))
        .collect::<Vec<_>>();
    ensure!(
        raw.len() == cfg.bins.len() + usize::from(cfg.cdylib.is_some())
            && raw.iter().all(|p| p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| old.consumers.values().flatten().any(|n| n == name))),
        "incomplete Cargo dependency evidence"
    );

    let metadata = cargo::metadata(cfg)?;
    let policy = &metadata["metadata"]["smart-build"];
    if automatic {
        ensure!(
            policy["reuse-after-clean"] == true,
            "workspace has not enabled installed reuse"
        );
    }
    let root = std::env::current_dir()?;
    let target = match &cfg.target_dir {
        Some(dir) => root.join(dir),
        None => PathBuf::from(
            metadata["target_directory"]
                .as_str()
                .context("missing Cargo target directory")?,
        ),
    };
    ensure!(
        raw.iter().all(|p| p.starts_with(&target))
            && cfg
                .bins
                .iter()
                .all(|name| raw.iter().any(|p| p.file_name() == Some(name.as_ref()))),
        "Cargo output locations changed"
    );
    let sources = target_sources(cfg, old, inputs, &metadata, &root)?;
    let mut rebuild = Names::new();
    let mac = &a.macos;
    for p in inputs
        .keys()
        .chain(old.inputs.keys().filter(|p| !inputs.contains_key(*p)))
    {
        if inputs.get(p) == old.inputs.get(p) {
            continue;
        }
        if p == Path::new("<revision>")
            && policy["bundle-only-revision"] == true
            && mac.revision_key.is_some()
            && old.inputs.contains_key(p)
            && inputs.contains_key(p)
        {
            continue;
        }
        // Only existing modules with a complete, named set of binary consumers.
        if let Some(names) = old.consumers.get(p)
            && inputs.contains_key(p)
            && old.inputs.contains_key(p)
            && names.iter().all(|n| sources.contains_key(n.as_str()))
            && names.iter().any(|n| p.starts_with(&sources[n.as_str()]))
            && !p.ends_with("build.rs")
            && p.extension().is_some_and(|s| s == "rs")
        {
            rebuild.extend(names.iter().cloned());
            continue;
        }
        let native = a.swift.contains(p)
            || (p == Path::new("<swift-host>") && !a.swift.is_empty())
            || mac
                .helpers
                .iter()
                .any(|h| h.swift.contains(p) || p == Path::new(&h.key()))
            || a.resources
                .iter()
                .chain(&mac.resource_dirs)
                .any(|d| p.starts_with(d))
            || mac
                .catalogs
                .values()
                .chain(mac.resource_map.values())
                .chain(&mac.icon_png)
                .any(|f| f == p);
        ensure!(
            native
                && !old.consumers.contains_key(p)
                && !cfg.inputs.iter().any(|dir| p.starts_with(dir)),
            "input cannot be isolated from Rust: {}",
            p.display()
        );
    }

    ensure!(
        rebuild.len() < raw.len(),
        "input cannot be isolated from Rust: no independent product remains"
    );
    if automatic {
        ensure!(
            inspection::Products::inspect(old, a)
                .issues
                .iter()
                .all(|issue| issue.reason == "missing"
                    || (issue.reason == "changed" && rebuild.contains(&issue.component))),
            "a retained product has changed"
        );
    }
    cargo::confirm_installed(
        old,
        raw.into_iter().filter(|p| {
            !rebuild
                .iter()
                .any(|name| p.file_name() == Some(name.as_ref()))
        }),
    )?;
    Ok(rebuild)
}

fn target_sources<'a>(
    cfg: &Recipe,
    old: &Receipt,
    inputs: &Hashes,
    metadata: &'a serde_json::Value,
    root: &Path,
) -> Result<BTreeMap<&'a str, PathBuf>> {
    let mut sources = BTreeMap::new();
    for package in metadata["packages"]
        .as_array()
        .context("missing workspace members")?
    {
        let manifest = Path::new(
            package["manifest_path"]
                .as_str()
                .context("missing manifest")?,
        );
        for target in package["targets"].as_array().context("missing targets")? {
            if target["kind"][0] != "bin" {
                continue;
            }
            let name = target["name"].as_str().context("missing target name")?;
            if !cfg.bins.iter().any(|b| b == name) {
                continue;
            }
            let path = Path::new(
                target["src_path"]
                    .as_str()
                    .context("missing target source")?,
            )
            .strip_prefix(root)?;
            ensure!(
                inputs.contains_key(manifest.strip_prefix(root)?)
                    && old
                        .consumers
                        .get(path)
                        .is_some_and(|c| c.iter().any(|n| n == name))
                    && sources
                        .insert(
                            name,
                            manifest
                                .strip_prefix(root)?
                                .parent()
                                .context("no crate root")?
                                .join("src")
                        )
                        .is_none(),
                "unproven binary target {name}"
            );
        }
    }
    ensure!(
        sources.len() == cfg.bins.len()
            && cfg.bins.iter().all(|b| sources.contains_key(b.as_str())),
        "ambiguous or missing binary target"
    );
    Ok(sources)
}
