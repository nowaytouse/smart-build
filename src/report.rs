//! A small diagnostic for the last attempt. It never authorizes reuse or deployment.
use super::*;
use std::time::Instant;

#[derive(Debug)]
pub struct Blocked(pub &'static str);

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot validate {}", self.0)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Summary {
    pub outcome: String,
    pub reason: Option<String>,
    pub phase: String,
    pub built: usize,
    pub reused: usize,
    pub self_test_passed: Option<bool>,
    pub phase_ms: BTreeMap<String, u64>,
    pub input_changes: BTreeMap<String, usize>,
}

pub struct Attempt {
    pub data: Summary,
    since: Instant,
}

impl Attempt {
    pub fn phase(&mut self, next: &str) {
        let now = Instant::now();
        let old = std::mem::replace(&mut self.data.phase, next.to_owned());
        *self.data.phase_ms.entry(old).or_default() +=
            now.duration_since(self.since).as_millis() as u64;
        self.since = now;
    }

    pub fn run(
        receipt: &Path,
        input_changes: BTreeMap<String, usize>,
        build: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let file = receipt.with_extension("last.json");
        let mut attempt = Self {
            data: Summary {
                input_changes,
                outcome: "unfinished".into(),
                phase: "build".into(),
                ..Summary::default()
            },
            since: Instant::now(),
        };
        persist(&file, &attempt.data)?;
        let result = build(&mut attempt);
        let phase = attempt.data.phase.clone();
        attempt.phase(&phase);
        let data = &mut attempt.data;
        if let Err(error) = &result {
            data.outcome = "failed".into();
            data.reason = error.downcast_ref::<Blocked>().map(|b| b.0.to_owned());
        } else if data.outcome == "unfinished" {
            data.outcome = "verified".into();
        }
        // Never report a verified publication as failed just because diagnostics failed.
        if let Err(e) = persist(&file, data) {
            eprintln!("Warning: could not finalize build diagnostics: {e}");
        }
        result
    }
}

pub fn changes(old: Option<&Receipt>, new: &Hashes, verbose: bool) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let Some(old) = old.map(|r| &r.inputs) else {
        return counts;
    };
    let mut total = 0;
    for path in old
        .keys()
        .chain(new.keys().filter(|p| !old.contains_key(*p)))
    {
        if old.get(path) == new.get(path) {
            continue;
        }
        let category = match path.to_str().unwrap_or_default() {
            "<revision>" => "revision",
            "<signing>" => "signing",
            "<recipe>" | "<builder>" | "SmartBuild.lock" => "configuration",
            "<swift-toolchain>" | "<macos-target>" => "toolchain",
            s if s.starts_with("<swift-") => "swift_components",
            s if s.starts_with("<env:") => "environment",
            s if s.ends_with(".rs") || s.ends_with("Cargo.toml") || s.ends_with("Cargo.lock") => {
                "rust"
            }
            s if s.ends_with(".swift") => "swift",
            _ => "other_files",
        };
        *counts.entry(category.into()).or_insert(0) += 1;
        total += 1;
        if verbose && total <= 8 {
            println!("input changed: {}", path.display());
        }
    }
    if verbose && total > 8 {
        println!("... {} more input changes", total - 8)
    }
    counts
}

fn describe(cfg: &Recipe, opts: &Options, previous: Option<&Receipt>) -> Result<()> {
    if previous.is_none() {
        println!("No prior build receipt");
    }
    if let Some(package) = &cfg.swift_package {
        println!(
            "SwiftPM release: {} ({} resources)",
            package.product,
            package.resources.len()
        );
    } else if let Some(e) = &cfg.external {
        println!(
            "Project builder: {} then verify {} images",
            e.command[0],
            e.images.len()
        );
    } else if cfg.cargo_bins() {
        let targets = if cfg.bins.is_empty() {
            if cfg.packages.is_empty() {
                "all default package binaries".into()
            } else {
                format!("all binaries in {}", cfg.packages.join(", "))
            }
        } else {
            cfg.bins.join(", ")
        };
        let profile = if opts.debug { "dev" } else { "release" };
        println!("Cargo {profile} --locked: {targets} (Cargo decides freshness)");
        if !cfg.features.is_empty() || cfg.no_default_features || cfg.offline || cfg.jobs.is_some()
        {
            println!(
                "features: {} | defaults: {} | offline: {} | jobs: {}",
                if cfg.features.is_empty() {
                    "none requested".into()
                } else {
                    cfg.features.join(",")
                },
                !cfg.no_default_features,
                cfg.offline,
                cfg.jobs.map_or_else(|| "Cargo".into(), |n| n.to_string())
            );
        }
        if let Some(target) = &opts.target {
            println!("Cargo target: {target}");
        }
    }
    if let Some(lib) = &cfg.cdylib {
        println!("Cargo cdylib: {lib}");
    }
    if let Some(a) = &cfg.app {
        #[cfg(target_os = "macos")]
        a.macos.describe()?;
        if !a.self_test.is_empty() {
            println!("Run app self-test before deployment");
        }
        println!(
            "{} Swift sources, sign and verify {}.app",
            a.swift.len(),
            a.name
        );
    }

    Ok(())
}

pub fn inspect(
    cfg: &Recipe,
    opts: &Options,
    receipt: &Path,
    old: Option<&Receipt>,
    inputs: &Hashes,
) -> Result<bool> {
    let changes = changes(old, inputs, !opts.json);
    let raw = old.map(|r| verify_outputs(r, cfg, opts));
    let source_revision = inputs.get(Path::new("<revision>"));
    let backend = if cfg.swift_package.is_some() {
        "swiftpm"
    } else if cfg.external.is_some() {
        "external"
    } else if cfg.app.is_some() {
        "managed_app"
    } else {
        "cargo"
    };
    let (bundle, process) = installation(cfg, opts, old);
    let state = if old.is_none() {
        "no_receipt"
    } else if matches!(&bundle, Some(Err(_))) {
        "delivery_mismatch"
    } else if matches!(&raw, Some(Err(_))) {
        "artifact_mismatch"
    } else if !changes.is_empty() {
        "inputs_changed"
    } else {
        "verified"
    };
    let last = fs::read(receipt.with_extension("last.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Summary>(&b).ok());
    let installed = bundle
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .and_then(|s| s.as_deref());
    if opts.json {
        println!(
            "{}",
            serde_json::json!({
                "schema": 1, "status": state, "backend":backend, "builder":env!("SMART_BUILD_REVISION"),
                "target": if backend=="cargo" { Some(image::cargo_target(opts.target.as_deref())?) }
                    else if cfg.external.is_some() {None} else {Some(image::HOST.into())},
                "inspection": if opts.installed.is_some() {"selected_copy"} else {"project"},
                "plan": opts.plan.then(|| serde_json::json!({
                    "cargo_bins":cfg.cargo_bins(), "cdylib":cfg.cdylib.is_some(),
                    "managed_app":cfg.app.is_some(),
                    "swift_host":cfg.app.as_ref().is_some_and(|a| !a.swift.is_empty()),
                    "self_test_configured":cfg.app.as_ref().is_some_and(|a| !a.self_test.is_empty()),
                    "jobs": cfg.jobs
                })),
                "inputs_match": old.map(|_| changes.is_empty()),
                "profile": if opts.debug {"dev"} else {"release"},
                "input_changes": changes, "source_revision": source_revision,
                "artifacts_verified": raw.as_ref().map(Result::is_ok),
                "bundle_verified": bundle.as_ref().map(Result::is_ok),
                "installed_revision":installed, "runtime":process, "last_attempt":last
            })
        );
    } else {
        if opts.plan {
            describe(cfg, opts, old)?;
        }
        if old.is_some() && changes.is_empty() && opts.plan {
            println!("Declared inputs unchanged");
        }
        if let Some(Err(e)) = &bundle {
            println!("Delivery needs attention: {e:#}");
        } else if let Some(Err(e)) = &raw {
            println!("Output needs attention: {e:#}");
        }
        if opts.status || opts.check && state != "verified" {
            println!("Current {backend} status: {state}");
        }
        if opts.status {
            if let Some(revision) = source_revision {
                println!(
                    "Source revision: {revision}, verified installed revision: {}",
                    installed.unwrap_or("not verified")
                );
            }
            if let Some(activity) = process {
                println!("Bundle processes: {activity} (loaded version not established)");
            }
            if let Some(summary) = last {
                println!(
                    "Last attempt: {} at {}. Components built: {}, reused: {}.",
                    summary.outcome, summary.phase, summary.built, summary.reused
                );
                if summary.reason.as_deref() == Some("cargo_reuse") {
                    println!(
                        "Could not confirm a Cargo cache hit. Retry with a fresh target directory."
                    );
                }
                if summary.input_changes.len() == 1
                    && summary.input_changes.contains_key("revision")
                    && summary.built > 0
                {
                    println!(
                        "Only the declared revision changed. Check whether build scripts embed it in shared code."
                    );
                } else {
                    for (reason, count) in summary.input_changes {
                        println!("  {reason}: {count} changed");
                    }
                }
                for (step, ms) in summary.phase_ms {
                    println!("  {step}: {ms} ms");
                }
            }
        }
        if opts.check && state == "verified" {
            println!("Declared inputs and recorded outputs match.");
        }
    }
    Ok(!opts.check || state == "verified")
}

type Installation = (Option<Result<Option<String>>>, Option<&'static str>);

#[cfg(target_os = "macos")]
fn installation(cfg: &Recipe, opts: &Options, old: Option<&Receipt>) -> Installation {
    let Some(old) = old else { return (None, None) };
    if let Some(a) = &cfg.app {
        let dest = a.destination();
        let path = opts.installed.as_deref().unwrap_or(&dest);
        let bundle = app::verify_at(a, old, path);
        let activity = bundle
            .is_ok()
            .then(|| guard::visibility(path).unwrap_or("unavailable"));
        (Some(bundle), activity)
    } else {
        (
            cfg.external.as_ref().map(|e| app::audit(e).map(|_| None)),
            None,
        )
    }
}

#[cfg(not(target_os = "macos"))]
fn installation(cfg: &Recipe, _opts: &Options, _old: Option<&Receipt>) -> Installation {
    (
        (cfg.app.is_some() || cfg.external.is_some())
            .then(|| Err(anyhow::anyhow!("bundle verification requires macOS"))),
        None,
    )
}
