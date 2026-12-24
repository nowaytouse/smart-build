//! Forecast only. Execution checks freshness, signatures and receipt evidence again.
use super::*;
use std::collections::BTreeSet;

fn swift_key(p: &Path) -> bool {
    p == Path::new("<swift-host>") || p.to_string_lossy().starts_with("<swift-helper:")
}

pub(super) fn impacts(cfg: &Recipe, old: Option<&Receipt>, inputs: &Hashes) -> Consumers {
    let Some(old) = old else {
        return Consumers::new();
    };
    let mut changes = Consumers::new();
    for path in inputs
        .keys()
        .chain(old.inputs.keys().filter(|p| !inputs.contains_key(*p)))
    {
        if inputs.get(path) == old.inputs.get(path) {
            continue;
        }
        let mut names = old.consumers.get(path).cloned().unwrap_or_default();
        if swift_key(path) {
            names.push(path.to_string_lossy().into_owned());
        }
        if let Some(app) = &cfg.app {
            if app.swift.contains(path) {
                names.push("<swift-host>".into());
            }
            #[cfg(target_os = "macos")]
            names.extend(
                app.macos
                    .helpers
                    .iter()
                    .filter(|h| h.swift.contains(path))
                    .map(native::Helper::key),
            );
        }
        changes.insert(path.clone(), names);
    }
    changes
}

#[derive(Default, Serialize)]
pub(super) struct Decision {
    pub action: &'static str,
    pub reason: String,
    pub cargo_check: BTreeSet<String>,
    pub reuse: BTreeSet<String>,
    pub swift_compile: BTreeSet<String>,
    pub sign: bool,
    pub self_test: bool,
    pub deploy: bool,
}

impl Decision {
    pub fn describe(&self, impact: &Consumers) -> Result<()> {
        reportln!(
            "Expected: {}. {}",
            self.action.replace('_', " ").to_uppercase(),
            self.reason
        );
        for (path, names) in impact.iter().take(8) {
            let detail = if names.is_empty() {
                "no per-product evidence".into()
            } else {
                names.join(", ")
            };
            reportln!("  {} -> {detail}", path.display());
        }
        if impact.len() > 8 {
            reportln!(
                "  {} more changes. Use --plan --json for the complete list.",
                impact.len() - 8
            );
        }
        for (label, items) in [
            ("Expected reuse", &self.reuse),
            ("Cargo decides", &self.cargo_check),
            (
                "Swift compile unless checkpoint matches",
                &self.swift_compile,
            ),
        ] {
            if !items.is_empty() {
                reportln!(
                    "  {label} ({}): {}",
                    items.len(),
                    items.iter().cloned().collect::<Vec<_>>().join(", ")
                );
            }
        }
        if self.deploy || self.action == "up_to_date" {
            let step = |yes| if yes { "expected" } else { "not needed" };
            reportln!(
                "  Signing: {}. Self-test: {}. Deployment: {}.",
                step(self.sign),
                step(self.self_test),
                step(self.deploy)
            );
        }
        Ok(())
    }
}

pub(super) fn decide(
    cfg: &Recipe,
    old: Option<&Receipt>,
    inputs: &Hashes,
    products: Option<&inspection::Products>,
    state: &str,
    tools_match: bool,
) -> Decision {
    let mut plan = Decision {
        action: "build",
        cargo_check: cfg.bins.iter().cloned().collect(),
        ..Default::default()
    };
    let Some(app) = cfg.app.as_ref() else {
        if cfg.swift_package.is_some() {
            plan.action = "check_with_swiftpm";
            plan.reason = "SwiftPM decides which sources need compilation".into();
        } else if cfg.external.is_some() {
            plan.reason = "External builder determines freshness".into();
        } else {
            plan.action = "check_with_cargo";
            plan.reason = "Cargo decides which targets need compilation".into();
        }
        return plan;
    };
    plan.deploy = true;
    plan.sign = true;
    plan.self_test = !app.self_test.is_empty();
    if let Some(lib) = &cfg.cdylib {
        plan.cargo_check.insert(lib.clone());
    }
    let Some((r, raw)) = old.zip(products) else {
        plan.reason = "No previous receipt".into();
        plan.swift_compile.extend(
            inputs
                .keys()
                .filter(|p| swift_key(p))
                .map(|p| p.to_string_lossy().into_owned()),
        );
        return plan;
    };
    if state == "delivery_mismatch" {
        return Decision {
            action: "check_destination",
            reason: "Cannot verify installed bundle or prove reuse".into(),
            ..Default::default()
        };
    }
    #[cfg(target_os = "macos")]
    let rust: BTreeSet<String> = r
        .outputs
        .keys()
        .filter(|p| p.is_absolute())
        .filter_map(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    let proven = raw.issues.is_empty() && tools_match;
    if !tools_match {
        plan.reason = "Toolchain or SDK changed or unconfirmed".into();
    } else if !raw.issues.is_empty() {
        plan.reason = "Build products require rechecking".into();
    }
    #[cfg(target_os = "macos")]
    let proven = if app::reuse::automatic(app, r) {
        match app::reuse::plan(cfg, app, r, inputs, true) {
            Ok(rebuild) => {
                plan.reuse = rust.difference(&rebuild).cloned().collect();
                plan.cargo_check = rebuild;
                plan.reason = "Verified installed products available".into();
                true
            }
            Err(e) => {
                plan.reason = format!("Installed reuse unavailable: {e}");
                false
            }
        }
    } else {
        proven
    };
    if state == "verified" && proven {
        plan.action = "up_to_date";
        plan.reason = "Inputs and delivery match. Freshness will be checked again".into();
        plan.sign = false;
        plan.self_test = false;
        plan.deploy = false;
    } else if plan.reason.is_empty() {
        plan.reason = "Changed inputs. Cargo checks freshness before packaging".into();
    }
    for (p, stamp) in inputs {
        if swift_key(p) {
            let target = if r.inputs.get(p) == Some(stamp) {
                &mut plan.reuse
            } else {
                &mut plan.swift_compile
            };
            target.insert(p.to_string_lossy().into_owned());
        }
    }
    plan
}
