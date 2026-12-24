//! A bounded view of existing diagnostics. No recipe, helper or VCS command is run.
use super::*;
use serde_json::{Value, json};

pub fn reason(error: &anyhow::Error) -> &'static str {
    if let Some(block) = error.downcast_ref::<Blocked>() {
        return block.0;
    }
    if let Some(fs::TryLockError::WouldBlock) = error.downcast_ref::<fs::TryLockError>() {
        return "build_active";
    }
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return match io.kind() {
            std::io::ErrorKind::NotFound => "missing_file",
            std::io::ErrorKind::PermissionDenied => "permission_denied",
            std::io::ErrorKind::StorageFull => "storage_full",
            _ => "io",
        };
    }
    "step_failed"
}

#[derive(Serialize, Deserialize)]
pub struct Run {
    #[serde(skip_serializing_if = "Option::is_none")]
    started_unix_ms: Option<u64>,
    builder_version: Option<String>,
    pub outcome: String,
    phase: String,
    reason: Option<String>,
    child: Option<progress::Exit>,
    cargo_finished: Option<bool>,
    cargo_lock_observed: bool,
    budgets: Vec<(String, progress::Budget)>,
    phase_ms: BTreeMap<String, u64>,
    built: usize,
    reused: usize,
    changed_inputs: usize,
    self_test_passed: Option<bool>,
    publication_resumed: bool,
}

impl From<&report::Summary> for Run {
    fn from(s: &report::Summary) -> Self {
        Self {
            started_unix_ms: s.started_unix_ms,
            builder_version: s.builder_version.clone(),
            outcome: s.outcome.clone(),
            phase: s.phase.clone(),
            reason: s.reason.clone(),
            child: s.child,
            cargo_finished: s.cargo_finished,
            cargo_lock_observed: s.cargo_lock_observed,
            budgets: s.budgets.clone(),
            phase_ms: s.phase_ms.clone(),
            built: s.built,
            reused: s.reused,
            changed_inputs: s
                .input_changes
                .values()
                .fold(0usize, |n, v| n.saturating_add(*v)),
            self_test_passed: s.self_test_passed,
            publication_resumed: s.publication_resumed,
        }
    }
}

// Treat even a local log as untrusted. Only known labels and typed metrics can leave it.
impl Run {
    fn redact(&mut self) {
        self.started_unix_ms = None;
        self.builder_version = self.builder_version.take().filter(|v| {
            v.len() <= 24
                && v.split('.').count() == 3
                && v.split('.').all(|s| s.parse::<u32>().is_ok())
        });
        fn phase(s: &str) -> bool {
            matches!(
                s,
                "build"
                    | "coordination"
                    | "swiftpm"
                    | "external"
                    | "verification"
                    | "cargo"
                    | "cargo_library"
                    | "installed_verification"
                    | "signing"
                    | "packaging"
                    | "self_test"
                    | "swift"
                    | "publication_retry"
                    | "waiting_for_app"
                    | "publication"
            )
        }
        if !phase(&self.phase) {
            self.phase = "other".into()
        }
        self.phase_ms.retain(|k, _| phase(k));
        self.budgets.retain(|(k, _)| phase(k));
        if !matches!(
            self.outcome.as_str(),
            "failed" | "verified" | "deployed" | "staged" | "unfinished" | "unchanged"
        ) {
            self.outcome = "other".into();
        }
        if let Some(r) = &mut self.reason
            && !matches!(
                r.as_str(),
                "cargo_start"
                    | "cargo_build"
                    | "cargo_stream"
                    | "cargo_incomplete"
                    | "cargo_reuse"
                    | "child_exit"
                    | "child_signal"
                    | "app_coordination"
                    | "missing_file"
                    | "permission_denied"
                    | "storage_full"
                    | "io"
                    | "step_failed"
                    | "build_active"
                    | "inputs"
                    | "receipt"
                    | "publication_recovery"
            )
        {
            *r = "other".into();
        }
    }
}

fn collect(root: &Path) -> Result<(usize, Vec<Value>, usize)> {
    ensure!(root.is_dir(), "missing project");
    let state = root.join(STATE);
    match state.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, Vec::new(), 0)),
        meta => ensure!(meta?.is_dir(), "invalid state directory"),
    }
    let _lock = project_lock(&state, true)?;
    let mut paths = Vec::new();
    let mut receipts = 0;
    for entry in fs::read_dir(state)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".last.json") {
            ensure!(paths.len() < 128, "too many local build logs");
            paths.push(entry.path());
        } else if name.ends_with(".json")
            && (matches!(
                &*name,
                "receipt.json" | "swift-package.json" | "external.json"
            ) || ["app-", "receipt-", "dev-"]
                .iter()
                .any(|p| name.starts_with(p)))
            && entry.file_type()?.is_file()
        {
            receipts += 1;
        }
    }
    paths.sort();
    let mut reports = Vec::new();
    let mut remaining = report::HISTORY_BYTES;
    let mut unreadable = 0;
    for path in paths {
        let Ok(Some(mut last)) = report::Summary::read(&path, &mut remaining) else {
            unreadable += 1;
            continue;
        };
        let mut runs = std::mem::take(&mut last.prior_attempts);
        runs.insert(0, Run::from(&last));
        for run in &mut runs {
            run.redact()
        }
        let failures = runs.iter().filter(|r| r.outcome == "failed").count();
        let unfinished = runs.iter().filter(|r| r.outcome == "unfinished").count();
        let throttled = runs
            .iter()
            .filter(|r| r.budgets.iter().any(|(_, b)| b.effective != b.requested))
            .count();
        let name = path.file_name().unwrap().to_string_lossy();
        let scope = if name.starts_with("app-") {
            "managed_app"
        } else if name == "swift-package.last.json" {
            "swiftpm"
        } else if name == "external.last.json" {
            "external"
        } else {
            "cargo"
        };
        reports.push(
            json!({"scope":scope,"failed":failures,"unfinished":unfinished,"throttled":throttled,
            "successful_timing_samples":last.samples.len(), "timings_by_kind":report::timing_groups(&last.samples), "attempts":runs}),
        );
    }
    Ok((receipts, reports, unreadable))
}

#[test]
fn export_filters_untrusted_labels_and_limits_the_attempt_window() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join(STATE);
    fs::create_dir(&state).unwrap();
    let mut input = json!(report::Summary::default());
    for key in ["builder_version", "outcome", "phase", "reason"] {
        input[key] = json!("private_canary");
    }
    input["phase_ms"] = json!({"private_canary":1,"cargo":2});
    let mut s: report::Summary = serde_json::from_value(input).unwrap();
    s.prior_attempts = (0..40).map(|_| Run::from(&s)).collect();
    fs::write(
        state.join("private_canary.last.json"),
        serde_json::to_vec(&s).unwrap(),
    )
    .unwrap();
    let (count, list, unreadable) = collect(tmp.path()).unwrap();
    assert_eq!(unreadable, 0);
    assert_eq!(count, 0);
    assert!(!json!(list).to_string().contains("private_canary"));
    assert_eq!(list[0]["attempts"].as_array().unwrap().len(), 30);
    assert_eq!(list[0]["attempts"][0]["phase_ms"]["cargo"], 2);
}

pub fn show(projects: &[PathBuf]) -> Result<bool> {
    let current = [PathBuf::from(".")];
    let roots = if projects.is_empty() {
        &current[..]
    } else {
        projects
    };
    let mut ok = true;
    let mut rows = Vec::new();
    for (i, root) in roots.iter().enumerate() {
        rows.push(match collect(root) {
            Ok((receipts, logs, unreadable)) => {
                let status = if unreadable > 0 {
                    ok = false;
                    if logs.is_empty() {
                        "unreadable"
                    } else {
                        "partial"
                    }
                } else if logs.is_empty() && receipts > 0 {
                    "receipt_only"
                } else if logs.is_empty() {
                    "no_history"
                } else {
                    "recorded"
                };
                json!({"project": i+1, "status": status,"receipt_files":receipts,
                    "unreadable_targets":unreadable, "targets": logs})
            }
            Err(e) => {
                ok = false;
                let status = if reason(&e) == "build_active" {
                    "build_active"
                } else {
                    "unreadable"
                };
                json!({"project": i+1, "status": status})
            }
        });
    }
    reportln!(
        "{}",
        json!({"schema":1,"reader_version":env!("CARGO_PKG_VERSION"),"projects":rows})
    );
    Ok(ok)
}
