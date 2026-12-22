//! A small diagnostic for the last attempt. It never authorizes reuse or deployment.
use super::*;
use std::time::Instant;
mod plan;

#[derive(Debug)]
pub struct Blocked(pub &'static str);

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            "child_signal" => f.write_str("child process interrupted"),
            "child_exit" => f.write_str("child process exited unsuccessfully"),
            "cargo_build" => f.write_str("build failed"),
            "cargo_incomplete" | "cargo_stream" => f.write_str("incomplete Cargo evidence"),
            _ => write!(f, "cannot validate {}", self.0),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Summary {
    #[serde(default)]
    pub builder_version: Option<String>,
    #[serde(default)]
    pub started_unix_ms: Option<u64>,
    #[serde(default)]
    pub budgets: Vec<(String, progress::Budget)>,
    #[serde(default)]
    pub child: Option<progress::Exit>,
    #[serde(default)]
    pub cargo_finished: Option<bool>,
    #[serde(default)]
    pub cargo_lock_observed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_attempts: Vec<feedback::Run>,
    pub outcome: String,
    pub reason: Option<String>,
    pub phase: String,
    pub built: usize,
    pub reused: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cargo_products: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cargo_rebuild_dependency_changes: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub swift_products: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub self_test_ms: BTreeMap<String, u64>,
    #[serde(default)]
    profile: String,
    pub self_test_passed: Option<bool>,
    #[serde(default)]
    pub publication_resumed: bool,
    pub phase_ms: BTreeMap<String, u64>,
    pub input_changes: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub samples: Vec<Sample>,
}

#[derive(Serialize, Deserialize)]
pub struct Sample {
    #[serde(default)]
    profile: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    components: BTreeMap<String, String>,
    elapsed_ms: u64,
    cargo_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    phase_ms: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    input_changes: BTreeMap<String, usize>,
    built: usize,
    reused: usize,
    #[serde(default)]
    publication_resumed: bool,
    #[serde(default)]
    cargo_built: Option<bool>,
}

impl Sample {
    fn kind(&self) -> &'static str {
        if self.publication_resumed {
            return "publication_retry";
        }
        if self.phase_ms.is_empty() && self.input_changes.is_empty() {
            return "unclassified";
        }
        if self.input_changes.len() == 1 && self.input_changes.contains_key("revision") {
            return if self.built == 0 {
                "revision_only"
            } else {
                "revision_rebuilt"
            };
        }
        if self.phase_ms.contains_key("external") {
            return "external";
        }
        if self.phase_ms.contains_key("swiftpm") {
            return "swiftpm";
        }
        if self.built == 0 {
            return if self.input_changes.is_empty() {
                "cached"
            } else {
                "repackaged"
            };
        }
        if self.reused == 0 {
            return "full";
        }
        match (self.phase_ms.contains_key("swift"), self.cargo_built) {
            (true, Some(true)) => "mixed",
            (true, Some(false)) => "swift_incremental",
            (true, None) => "unclassified",
            (false, _) => "rust_incremental",
        }
    }
}

#[derive(Clone, Copy, Serialize)]
pub struct Estimate {
    pub kind: &'static str,
    pub sample_count: usize,
    pub median_ms: u64,
    pub min_ms: u64,
    pub max_ms: u64,
    pub confidence: &'static str,
    #[serde(skip)]
    pub built: usize,
}

impl std::fmt::Display for Estimate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Estimated {:.1}s from {} comparable {} builds (median, observed {:.1} to {:.1}s, {} confidence)",
            self.median_ms as f64 / 1000.,
            self.sample_count,
            self.kind,
            self.min_ms as f64 / 1000.,
            self.max_ms as f64 / 1000.,
            self.confidence
        )
    }
}

pub fn prior(receipt: &Path) -> Summary {
    let mut next = Summary::default();
    if let Some(mut last) = Summary::load(&receipt.with_extension("last.json")) {
        next.samples = std::mem::take(&mut last.samples);
        next.prior_attempts = std::mem::take(&mut last.prior_attempts);
        next.prior_attempts.truncate(28);
        next.prior_attempts.insert(0, feedback::Run::from(&last));
    }
    next
}

// Group by the actual builder, test inputs, affected components and availability
// of previous build products. The digest is diagnostic and grants no reuse.
pub fn profile(cfg: &Recipe, old: Option<&Receipt>, inputs: &Hashes) -> String {
    let impact = plan::impacts(cfg, old, inputs);
    let affected: std::collections::BTreeSet<_> = impact.values().flatten().collect();
    let unknown: Vec<_> = impact
        .iter()
        .filter(|(p, n)| n.is_empty() && p.extension().is_some_and(|e| e == "rs"))
        .map(|(p, _)| p)
        .collect();
    let missing: Vec<_> = old
        .into_iter()
        .flat_map(|r| r.outputs.keys())
        .filter(|p| p.is_absolute() && !p.is_file())
        .map(|p| p.file_name())
        .collect();
    let tests: Hashes = inputs
        .iter()
        .filter(|(p, _)| *p == Path::new("<recipe>") || p.to_string_lossy().starts_with("<swift-"))
        .map(|(p, v)| (p.clone(), v.clone()))
        .collect();
    let key = (
        env!("CARGO_PKG_VERSION"),
        env!("SMART_BUILD_REVISION"),
        cfg.jobs,
        old.is_some(),
        missing,
        affected,
        unknown,
        tests,
    );
    serde_json::to_vec(&key)
        .map(|bytes| blake3::hash(&bytes).to_string())
        .unwrap_or_default()
}

pub fn estimate(
    samples: &[Sample],
    changes: &BTreeMap<String, usize>,
    profile: &str,
) -> Result<Estimate, &'static str> {
    if changes.is_empty() {
        return Err("no recorded input changes");
    }
    if profile.is_empty() {
        return Err("no comparable build profile");
    }
    let mut comparable = samples.iter().filter(|s| {
        !s.publication_resumed
            && s.elapsed_ms > 0
            && s.input_changes == *changes
            && s.profile == profile
    });
    let first = comparable
        .next()
        .ok_or("no matching profile and input changes")?;
    let kind = first.kind();
    let mut times = vec![first.elapsed_ms];
    for s in comparable {
        if kind == "unclassified"
            || s.kind() != kind
            || s.components != first.components
            || (s.built, s.reused) != (first.built, first.reused)
        {
            return Err("matching builds performed different work");
        }
        times.push(s.elapsed_ms);
    }
    if times.len() < 2 {
        return Err("only one comparable success, need two");
    }
    let min_ms = *times.iter().min().unwrap();
    let max_ms = *times.iter().max().unwrap();
    Ok(Estimate {
        kind,
        sample_count: times.len(),
        confidence: if times.len() < 5 || max_ms > min_ms.saturating_mul(2) {
            "low"
        } else {
            "moderate"
        },
        min_ms,
        max_ms,
        median_ms: median(times),
        built: first.built,
    })
}

#[derive(Serialize)]
struct Group {
    sample_count: usize,
    median_ms: u64,
}

#[derive(Serialize)]
struct History {
    components: BTreeMap<String, BTreeMap<String, usize>>,
    latest_kind: &'static str,
    groups: BTreeMap<&'static str, Group>,
    sample_count: usize,
    median_ms: u64,
    median_phase_ms: BTreeMap<String, u64>,
    latest_delta_ms: Option<i128>,
    latest_cargo_percent: Option<f64>,
}

fn median(mut times: Vec<u64>) -> u64 {
    times.sort_unstable();
    let n = times.len();
    times[n / 2].midpoint(times[(n - 1) / 2])
}

pub fn timing_groups(samples: &[Sample]) -> serde_json::Value {
    serde_json::json!(history(samples).map(|h| h.groups))
}

fn history(samples: &[Sample]) -> Option<History> {
    let latest = samples.first()?;
    let latest_kind = latest.kind();
    let mut groups = BTreeMap::<_, Vec<u64>>::new();
    let mut phases = BTreeMap::<String, Vec<u64>>::new();
    let mut components = BTreeMap::<String, BTreeMap<String, usize>>::new();
    for sample in samples {
        for (name, source) in &sample.components {
            *components
                .entry(name.clone())
                .or_default()
                .entry(source.clone())
                .or_default() += 1;
        }
        let kind = sample.kind();
        groups.entry(kind).or_default().push(sample.elapsed_ms);
        if kind != latest_kind {
            continue;
        }
        // Older receipts only retained the aggregate Cargo time.
        if sample.cargo_ms > 0 || sample.phase_ms.contains_key("cargo") {
            phases
                .entry("cargo".into())
                .or_default()
                .push(sample.cargo_ms);
        }
        for (phase, &ms) in &sample.phase_ms {
            if phase != "cargo" && phase != "cargo_library" {
                phases.entry(phase.clone()).or_default().push(ms);
            }
        }
    }
    let prior = &groups[latest_kind][1..];
    let latest_delta_ms = (!prior.is_empty() && latest_kind != "unclassified")
        .then(|| i128::from(latest.elapsed_ms) - i128::from(median(prior.to_vec())));
    Some(History {
        components,
        latest_kind,
        groups: groups
            .into_iter()
            .map(|(kind, times)| {
                (
                    kind,
                    Group {
                        sample_count: times.len(),
                        median_ms: median(times),
                    },
                )
            })
            .collect(),
        sample_count: samples.len(),
        median_ms: median(samples.iter().map(|s| s.elapsed_ms).collect()),
        median_phase_ms: phases.into_iter().map(|(k, v)| (k, median(v))).collect(),
        latest_delta_ms,
        latest_cargo_percent: if latest.elapsed_ms != 0
            && (latest.cargo_ms > 0 || latest.phase_ms.contains_key("cargo"))
        {
            Some(latest.cargo_ms as f64 * 100.0 / latest.elapsed_ms as f64)
        } else {
            None
        },
    })
}

#[test]
fn history_combines_cargo_steps_without_inventing_missing_timings() {
    let mut summary = Summary {
        outcome: "deployed".into(),
        reused: 2,
        input_changes: [("revision".into(), 1)].into(),
        phase_ms: [
            ("cargo".into(), 3),
            ("cargo_library".into(), 5),
            ("signing".into(), 2),
        ]
        .into(),
        samples: serde_json::from_str(r#"[{"elapsed_ms":20,"cargo_ms":16,"input_changes":{"revision":1},"built":0,"reused":2},
                {"elapsed_ms":900,"cargo_ms":800,"input_changes":{"revision":1},"built":10,"reused":2},
                {"elapsed_ms":400,"cargo_ms":300,"built":2,"reused":0}]"#)
            .unwrap(),
        ..Summary::default()
    };
    summary.record();
    let stats = history(&summary.samples).unwrap();
    let changes = &summary.input_changes;
    assert!(estimate(&summary.samples, changes, "new").is_err());
    for sample in &mut summary.samples {
        sample.profile = "new".into();
    }
    assert!(estimate(&summary.samples[..1], changes, "new").is_err());
    assert!(estimate(&summary.samples, changes, "new").is_err());
    assert!(estimate(&summary.samples, &BTreeMap::new(), "new").is_err());
    let expected = estimate(&summary.samples[..2], changes, "new").unwrap();
    assert_eq!(
        (expected.min_ms, expected.max_ms, expected.confidence),
        (10, 20, "low")
    );
    summary.samples[1]
        .components
        .insert("other".into(), "built".into());
    assert!(estimate(&summary.samples[..2], changes, "new").is_err());
    assert_eq!(
        (expected.kind, expected.sample_count, expected.median_ms),
        ("revision_only", 2, 15)
    );
    assert_eq!(stats.median_phase_ms["cargo"], 12);
    assert_eq!(stats.median_phase_ms["signing"], 2);
    assert_eq!(stats.latest_delta_ms, Some(-10));
    assert_eq!(stats.groups["revision_only"].median_ms, 15);
    assert_eq!(stats.groups["revision_rebuilt"].sample_count, 1);
    assert_eq!(stats.groups["unclassified"].sample_count, 1);
    assert_eq!(stats.latest_cargo_percent, Some(80.0));
    summary.profile = "full_budget".into();
    summary.budgets.push((
        "cargo".into(),
        progress::Budget {
            requested: std::num::NonZeroUsize::new(4),
            effective: std::num::NonZeroUsize::new(2),
            reason: progress::Limit::MemoryPressure,
        },
    ));
    summary.record();
    assert!(summary.samples[0].profile.is_empty());
}

impl Summary {
    fn load(file: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(file).ok()?).ok()
    }

    fn record(&mut self) {
        if !matches!(self.outcome.as_str(), "verified" | "deployed") {
            return;
        }
        self.samples.truncate(29);
        self.samples.insert(
            0,
            Sample {
                profile: if self.budgets.iter().any(|(_, b)| b.requested != b.effective) {
                    String::new()
                } else {
                    self.profile.clone()
                },
                components: self
                    .cargo_products
                    .iter()
                    .chain(&self.swift_products)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                elapsed_ms: self.phase_ms.values().sum(),
                cargo_ms: ["cargo", "cargo_library"]
                    .iter()
                    .filter_map(|k| self.phase_ms.get(*k))
                    .sum(),
                phase_ms: self.phase_ms.clone(),
                input_changes: self.input_changes.clone(),
                publication_resumed: self.publication_resumed,
                cargo_built: Some(self.cargo_products.values().any(|value| value == "built")),
                built: self.built,
                reused: self.reused,
            },
        );
    }
}

pub struct Attempt {
    file: PathBuf,
    pub data: Summary,
    since: Instant,
    pub events: progress::Events,
}

impl Attempt {
    pub fn compiler_jobs(
        &mut self,
        requested: Option<std::num::NonZeroUsize>,
    ) -> (Option<std::num::NonZeroUsize>, Vec<fs::File>) {
        #[cfg(target_os = "macos")]
        let (budget, slot) = guard::compiler_jobs(requested);
        #[cfg(not(target_os = "macos"))]
        let (budget, slot) = (
            progress::Budget {
                requested,
                effective: requested,
                reason: progress::Limit::None,
            },
            Vec::new(),
        );
        let observed = (self.data.phase.clone(), budget);
        if self.data.budgets.last() != Some(&observed) {
            self.data.budgets.push(observed);
            self.checkpoint();
            let _ = self.events.send(progress::Event::Budget(budget));
        }
        (budget.effective, slot)
    }

    pub fn child_status(&mut self, status: std::process::ExitStatus, tool: &str) -> Result<()> {
        if status.success() {
            return Ok(());
        }
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal = None;
        self.data.child = Some(progress::Exit {
            code: status.code(),
            signal,
        });
        Err(anyhow::anyhow!("{tool} failed ({status})")).context(Blocked(if signal.is_some() {
            "child_signal"
        } else {
            "child_exit"
        }))
    }

    fn checkpoint(&self) {
        if let Err(error) = persist(&self.file, &self.data) {
            eprintln!("Warning: could not record current build phase: {error}");
        }
    }

    pub fn cargo_product(&mut self, path: &Path, source: &str) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        self.data
            .cargo_products
            .insert(name.into_owned(), source.into());
        if source == "built" {
            self.data.built += 1;
        } else {
            self.data.reused += 1;
        }
    }

    pub fn phase(&mut self, next: &str) {
        let now = Instant::now();
        let old = std::mem::replace(&mut self.data.phase, next.to_owned());
        let changed = old != next;
        *self.data.phase_ms.entry(old).or_default() +=
            now.duration_since(self.since).as_millis() as u64;
        self.since = now;
        if changed {
            // A crash must leave a useful phase, never a successful delivery claim.
            self.checkpoint();
            let _ = self
                .events
                .send(progress::Event::Note("phase", next.to_owned()));
        }
    }

    pub fn run(
        receipt: &Path,
        input_changes: BTreeMap<String, usize>,
        events: progress::Events,
        prior: Summary,
        profile: String,
        build: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let file = receipt.with_extension("last.json");
        let _ = events.send(progress::Event::Note("phase", "build".into()));
        let mut attempt = Self {
            file: file.clone(),
            events,
            data: Summary {
                builder_version: Some(env!("CARGO_PKG_VERSION").into()),
                started_unix_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_millis() as u64),
                profile,
                input_changes,
                outcome: "unfinished".into(),
                phase: "build".into(),
                ..prior
            },
            since: Instant::now(),
        };
        let result = persist(&file, &attempt.data).and_then(|_| build(&mut attempt));
        let phase = attempt.data.phase.clone();
        attempt.phase(&phase);
        let data = &mut attempt.data;
        if let Err(error) = &result {
            data.outcome = "failed".into();
            data.reason = Some(feedback::reason(error).into());
        } else if data.outcome == "unfinished" {
            data.outcome = "verified".into();
        }
        data.record();
        let _ = attempt.events.send(progress::Event::Finish {
            outcome: data.outcome.clone(),
            reason: data.reason.clone(),
            exit: data.child,
            cargo_finished: data.cargo_finished,
        });
        // Never report a verified publication as failed just because diagnostics failed.
        if let Err(e) = persist(&file, data) {
            eprintln!("Warning: could not finalize build diagnostics: {e}");
        }
        result
    }
}

pub fn changes(
    old: Option<&Receipt>,
    new: &Hashes,
    mut emit: impl FnMut(std::fmt::Arguments<'_>) -> Result<()>,
) -> Result<BTreeMap<String, usize>> {
    let mut counts = BTreeMap::new();
    let Some(old) = old.map(|r| &r.inputs) else {
        return Ok(counts);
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
            _ if path.ends_with("build.rs") => "build_script",
            _ if path.ends_with("Cargo.lock") => "dependency_lock",
            _ if path.ends_with("Cargo.toml") => "manifest",
            _ if path.ends_with("rust-toolchain.toml") || path.ends_with("rust-toolchain") => {
                "toolchain"
            }
            s if s.ends_with(".rs") => "rust",
            s if s.ends_with(".swift") => "swift",
            _ => "other_files",
        };
        *counts.entry(category.into()).or_insert(0) += 1;
        total += 1;
        if total <= 8 {
            emit(format_args!("input changed: {}", path.display()))?;
        }
    }
    if total > 8 {
        emit(format_args!("... {} more input changes", total - 8))?;
    }
    Ok(counts)
}

fn describe(cfg: &Recipe, opts: &Options, previous: Option<&Receipt>) -> Result<()> {
    if previous.is_none() {
        reportln!("No prior build receipt");
    }
    if let Some(package) = &cfg.swift_package {
        reportln!(
            "SwiftPM release: {} ({} resources)",
            package.product,
            package.resources.len()
        );
    } else if let Some(e) = &cfg.external {
        reportln!(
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
        reportln!("Cargo {profile} --locked: {targets} (Cargo decides freshness)");
        if !cfg.features.is_empty() || cfg.no_default_features || cfg.offline || cfg.jobs.is_some()
        {
            reportln!(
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
            reportln!("Cargo target: {target}");
        }
    }
    if let Some(lib) = &cfg.cdylib {
        reportln!("Cargo cdylib: {lib}");
    }
    if let Some(a) = &cfg.app {
        #[cfg(target_os = "macos")]
        a.macos.describe()?;
        if !a.self_test.is_empty() {
            reportln!("Run app self-test before deployment");
        }
        reportln!(
            "{} Swift sources, sign and verify {}.app",
            a.swift.len(),
            a.name
        );
    }

    Ok(())
}

// A zero count requires prior dependency evidence. Missing evidence stays absent.
pub fn dependency_changes<'a>(
    old: Option<&'a Receipt>,
    inputs: &Hashes,
) -> BTreeMap<&'a str, usize> {
    let mut counts = BTreeMap::<&str, usize>::new();
    if let Some(r) = old {
        for (path, products) in &r.consumers {
            let changed = inputs.get(path) != r.inputs.get(path);
            for name in products {
                *counts.entry(name).or_default() += usize::from(changed);
            }
        }
    }
    counts
}

pub fn inspect(
    cfg: &Recipe,
    opts: &Options,
    receipt: &Path,
    old: Option<&Receipt>,
    inputs: &Hashes,
    config: &Path,
) -> Result<bool> {
    let worktree = provenance::Worktree::read(inputs, config);
    let origin = old.and_then(|r| r.origin.as_ref());
    let tools = origin
        .filter(|_| opts.plan)
        .and_then(provenance::Origin::toolchain_changes);
    let sdk_build = opts.plan.then(provenance::sdk_build).flatten();
    let sdk_changed = sdk_build
        .as_ref()
        .zip(origin.and_then(|o| o.sdk_build.as_ref()))
        .map(|(now, saved)| now != saved);
    let changes = changes(old, inputs, |line| {
        if !opts.json {
            report_line(line)?;
        }
        Ok(())
    })?;
    let mut affected = dependency_changes(old, inputs);
    affected.retain(|_, count| *count > 0);
    let products = old
        .zip(cfg.app.as_ref())
        .map(|(r, a)| inspection::Products::inspect(r, a));
    let raw = old
        .filter(|_| cfg.app.is_none())
        .map(|r| verify_outputs(r, cfg, opts));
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
    } else if matches!(&raw, Some(Err(_)))
        || (opts.installed.is_none() && products.as_ref().is_some_and(|p| p.state == "invalid"))
    {
        "artifact_mismatch"
    } else if !changes.is_empty() {
        "inputs_changed"
    } else {
        "verified"
    };
    let bundle_files = products
        .as_ref()
        .filter(|_| matches!(bundle, Some(Ok(_))))
        .map(|p| p.bundle_files);
    let mut last = Summary::load(&receipt.with_extension("last.json"));
    let samples = last
        .as_mut()
        .map(|s| std::mem::take(&mut s.samples))
        .unwrap_or_default();
    let forecast = opts
        .plan
        .then(|| estimate(&samples, &changes, &profile(cfg, old, inputs)));
    let estimate = forecast.and_then(Result::ok);
    let gap = forecast.and_then(Result::err);
    let decision = opts.plan.then(|| {
        plan::decide(
            cfg,
            old,
            inputs,
            products.as_ref(),
            state,
            tools.as_ref().is_some_and(Vec::is_empty) && sdk_changed == Some(false),
        )
    });
    let impact = opts.plan.then(|| plan::impacts(cfg, old, inputs));
    let installed = bundle
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .and_then(|s| s.as_deref());
    let scope = match backend {
        "cargo" => "Cargo artifacts only. External packaging and installation are unchecked.",
        "swiftpm" => "SwiftPM product and declared resources only. Installation is unchecked.",
        "managed_app" => {
            "Managed app and recorded products. A running process may still use an older image."
        }
        _ => "External builder outputs.",
    };
    if opts.json {
        reportln!(
            "{}",
            serde_json::json!({
                "verification_scope":scope,
                "schema": 1, "status": state, "backend":backend, "builder":env!("SMART_BUILD_REVISION"),
                "builder_version": env!("CARGO_PKG_VERSION"), "builder_source":versions::source(),
                "builder_policy": {"minimum":cfg.minimum_smart_build,"pinned":inputs.contains_key(Path::new("<builder>"))},
                "target": if backend=="cargo" { Some(image::cargo_target(opts.target.as_deref())?) }
                    else if cfg.external.is_some() {None} else {Some(image::HOST.into())},
                "inspection": if opts.installed.is_some() {"selected_copy"} else {"project"},
                "plan": opts.plan.then(|| serde_json::json!({
                    "decision":decision, "impact":impact,
                    "tracked_outside_snapshot": worktree.as_ref().map(|w| &w.outside),
                    "cargo_bins":cfg.cargo_bins(), "cdylib":cfg.cdylib.is_some(),
                    "managed_app":cfg.app.is_some(),
                    "changed_rust_tools":tools, "sdk_build":sdk_build, "sdk_changed":sdk_changed,
                    "swift_host":cfg.app.as_ref().is_some_and(|a| !a.swift.is_empty()),
                    "self_test_configured":cfg.app.as_ref().is_some_and(|a| !a.self_test.is_empty()),
                    "estimate": estimate, "estimate_unavailable":gap, "jobs": cfg.jobs
                })),
                "inputs_match": old.map(|_| changes.is_empty()), "worktree":worktree, "built_from":origin,
                "profile": if opts.debug {"dev"} else {"release"},
                "input_changes": changes, "source_revision": source_revision,
                "changed_dependencies_by_product":affected,
                "artifacts_verified": raw.as_ref().map(Result::is_ok).or_else(|| products.as_ref().filter(|p| p.total>0).map(|p| p.issues.is_empty())),
                "artifacts":products, "bundle_files_verified":bundle_files,
                "bundle_verified": bundle.as_ref().map(Result::is_ok),
                "bundle_issue": bundle.as_ref().and_then(|r|r.as_ref().err()).and_then(|e|e.downcast_ref::<inspection::Issue>()),
                "installed_revision":installed, "runtime":process, "last_attempt":last, "recent_builds":samples, "history":history(&samples)
            })
        );
    } else {
        if opts.status || opts.plan {
            let minimum = cfg
                .minimum_smart_build
                .as_deref()
                .map(|m| format!(" (minimum {m})"))
                .unwrap_or_default();
            reportln!(
                "Smart Build {}{minimum} via {} ({})",
                env!("CARGO_PKG_VERSION"),
                versions::source(),
                env!("SMART_BUILD_REVISION")
            );
        }
        reportln!("Scope: {scope}");
        if state == "no_receipt" {
            reportln!(
                "No receipt for this configuration. Check the target and profile. Use --feedback to list recorded attempts."
            );
        }
        if let Some(current) = worktree {
            reportln!("{}", current.describe("Current Git"));
            if current.other_tracked_changes > 0 {
                reportln!(
                    "Other tracked changes fall outside the current input snapshot. Declare any embedded files in recipe inputs."
                );
                if opts.plan {
                    for path in current.outside {
                        reportln!("  Outside snapshot: {path:?}");
                    }
                }
            }
        }
        if opts.status
            && let Some(built) = origin.and_then(|source| source.git.as_ref())
        {
            reportln!("{}", built.describe("Built from Git"));
        }
        if (opts.status || opts.plan) && versions::path_differs() {
            reportln!(
                "PATH selects another smart-build. Run this CLI with --versions to compare installations."
            );
        }
        if let (Some(decision), Some(impact)) = (decision, impact) {
            if cfg.app.is_some() {
                let rust = match &tools {
                    None => "unconfirmed".to_owned(),
                    Some(names) if names.is_empty() => "unchanged".to_owned(),
                    Some(names) => format!("changed ({})", names.join(", ")),
                };
                let sdk = match sdk_changed {
                    None => "unconfirmed",
                    Some(true) => "changed",
                    Some(false) => "unchanged",
                };
                reportln!(
                    "Rust tools {rust}. SDK {sdk}. Cargo to check: {}. Expected reuse: {} ({} Swift).",
                    decision.cargo_check.len(),
                    decision.reuse.len(),
                    decision
                        .reuse
                        .iter()
                        .filter(|n| n.starts_with("<swift-"))
                        .count()
                );
            }
            decision.describe(&impact)?;
            if decision.action != "up_to_date" {
                reportln!("Configured recipe (conditional):");
                describe(cfg, opts, old)?;
            }
            if let Some(estimate) = estimate {
                reportln!("{estimate}");
            }
            if let Some(reason) = gap {
                reportln!("No estimate: {reason}.");
            }
            if let Some(tools) = tools.filter(|names| cfg.app.is_none() && !names.is_empty()) {
                reportln!(
                    "Tool versions changed since the last build: {}",
                    tools.join(", ")
                );
            }
            if !affected.is_empty() {
                reportln!(
                    "Changed dependencies per product from the last Cargo build (Cargo decides what to rebuild):"
                );
                for (name, count) in affected {
                    reportln!("  {name}: {count}");
                }
            }
        }
        if old.is_some() && changes.is_empty() && opts.plan {
            reportln!("Declared inputs unchanged");
        }
        if let Some(n) = bundle_files {
            reportln!("Installed app: verified signature, identity and all {n} files.");
            if state == "inputs_changed" {
                reportln!(
                    "This verified copy differs from the current inputs. Build to deliver the changes."
                );
            }
        }
        if let Some(products) = products {
            products.describe()?;
        }
        if let Some(Err(e)) = &bundle {
            reportln!("Delivery needs attention: {e:#}");
        } else if let Some(Err(e)) = &raw {
            reportln!("Output needs attention: {e:#}");
        }
        if opts.status || opts.check && state != "verified" {
            reportln!("Current {backend} status: {state}");
        }
        if opts.status {
            if let Some(revision) = source_revision {
                reportln!(
                    "Source revision: {revision}, verified installed revision: {}",
                    installed.unwrap_or("not verified")
                );
            }
            if let Some(activity) = process {
                reportln!("Bundle processes: {activity} (loaded version not established)");
            }
            if let Some(stats) = history(&samples) {
                reportln!(
                    "Last {} successful builds by type (excluding staged and unchanged apps):",
                    stats.sample_count
                );
                for (kind, group) in stats.groups {
                    reportln!(
                        "  {kind}: {} samples, median {} ms",
                        group.sample_count,
                        group.median_ms
                    );
                }
                for (name, counts) in stats.components {
                    reportln!(
                        "  {name}: {}",
                        counts
                            .iter()
                            .map(|(source, n)| format!("{source} {n}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                reportln!("Latest successful build: {}", stats.latest_kind);
                if let Some(delta) = stats.latest_delta_ms {
                    reportln!("  Change vs prior median of this type: {delta:+} ms");
                }
                if let Some(share) = stats.latest_cargo_percent {
                    reportln!("  Cargo share of latest successful build: {share:.1}%");
                }
                for (name, ms) in stats.median_phase_ms {
                    if ms > 0 {
                        reportln!("  Median {name}: {ms} ms");
                    }
                }
            }
            if let Some(summary) = last {
                reportln!("Last attempt: {} at {}.", summary.outcome, summary.phase);
                if matches!(backend, "cargo" | "managed_app") {
                    reportln!(
                        "Components built: {}, reused: {}.",
                        summary.built,
                        summary.reused
                    );
                }
                if let Some(reason) = &summary.reason {
                    reportln!("  Failure: {reason}.");
                }
                if let Some(child) = summary.child {
                    if let Some(sig) = child.signal {
                        reportln!("  Child terminated by signal {sig}.");
                    }
                    if let Some(code) = child.code {
                        reportln!("  Child exited with code {code}.");
                    }
                }
                for (phase, budget) in &summary.budgets {
                    let jobs = |n: Option<std::num::NonZeroUsize>| {
                        n.map_or_else(|| "auto".to_owned(), |x| x.to_string())
                    };
                    reportln!(
                        "  {phase} jobs: requested {}, effective {} ({})",
                        jobs(budget.requested),
                        jobs(budget.effective),
                        budget.reason
                    );
                }
                for action in ["built", "reused", "installed"] {
                    let names: Vec<_> = summary
                        .cargo_products
                        .iter()
                        .filter_map(|(name, state)| (state == action).then_some(name.as_str()))
                        .collect();
                    if !names.is_empty() {
                        reportln!("  Rust products ({action}): {}", names.join(", "));
                    }
                }
                let unexplained: Vec<_> = summary
                    .cargo_rebuild_dependency_changes
                    .iter()
                    .filter_map(|(name, &count)| (count == 0).then_some(name.as_str()))
                    .collect();
                if !unexplained.is_empty() {
                    reportln!(
                        "  Cargo rebuilt with no recorded dependency changes: {}. Check build scripts, environment, toolchain and cache state.",
                        unexplained.join(", ")
                    );
                }
                if !summary.self_test_ms.is_empty() {
                    reportln!("  Self-test details (overlapping timings, not additive):");
                    for (name, ms) in &summary.self_test_ms {
                        reportln!("    {name}: {ms} ms");
                    }
                }
                if summary.outcome == "unfinished" {
                    reportln!(
                        "Build interrupted. Run a normal build to recheck the last completed work."
                    );
                }
                if summary.reason.as_deref() == Some("cargo_reuse") {
                    reportln!(
                        "Could not confirm a Cargo cache hit. Retry with a fresh target directory."
                    );
                }
                if summary.input_changes.len() == 1
                    && summary.input_changes.contains_key("revision")
                    && summary.built > 0
                {
                    reportln!(
                        "Only the declared revision changed. Check whether build scripts embed it in shared code."
                    );
                } else {
                    for (reason, count) in summary.input_changes {
                        reportln!("  {reason}: {count} changed");
                    }
                }
                if summary.publication_resumed {
                    reportln!("  Resumed publication of a verified candidate.");
                }
                for (step, ms) in summary.phase_ms {
                    reportln!("  {step}: {ms} ms");
                }
            }
        }
        if opts.check && state == "verified" {
            if cfg.app.is_some() {
                reportln!(
                    "Declared inputs and installed app match. No rebuild required to use this app."
                );
            } else {
                reportln!("Declared inputs and recorded outputs match.");
            }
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
