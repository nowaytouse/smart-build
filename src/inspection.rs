//! Keep a delivered app's evidence independent of the local packaging inputs.
use super::*;

#[derive(Debug, Serialize)]
pub struct Issue {
    pub component: String,
    pub reason: &'static str,
}

impl std::fmt::Display for Issue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.component, self.reason)
    }
}

impl std::error::Error for Issue {}

#[derive(Serialize)]
pub struct Products {
    pub state: &'static str,
    pub total: usize,
    pub verified: usize,
    pub missing: usize,
    pub issues: Vec<Issue>,
    #[serde(skip)]
    pub bundle_files: usize,
}

impl Products {
    pub fn inspect(old: &Receipt, app: &Bundle) -> Self {
        let dest = app.destination();
        let mut result = Self {
            state: "not_required",
            total: 0,
            verified: 0,
            missing: 0,
            issues: Vec::new(),
            bundle_files: 0,
        };
        for (path, expected) in &old.outputs {
            if path.starts_with(&dest) {
                result.bundle_files += 1;
                continue;
            }
            result.total += 1;
            let reason = match path.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    result.missing += 1;
                    "missing"
                }
                Err(_) => "unreadable",
                Ok(meta) if !meta.is_file() => "not_file",
                Ok(_) if old.executables.contains(path) && check_executable(path).is_err() => {
                    "not_executable"
                }
                Ok(_) => match hash_file(path) {
                    Ok(hash) if &hash == expected => {
                        result.verified += 1;
                        continue;
                    }
                    Ok(_) => "changed",
                    Err(_) => "unreadable",
                },
            };
            result.issues.push(Issue {
                component: path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                reason,
            });
        }
        result.state = if result.total == 0 {
            "not_required"
        } else if result.issues.is_empty() {
            "verified"
        } else if result.issues.len() > result.missing {
            "invalid"
        } else if result.missing == result.total {
            "missing"
        } else {
            "partial"
        };
        result
    }

    pub fn describe(&self) {
        if self.total != 0 {
            println!(
                "Build products: {}/{} verified. State: {}",
                self.verified, self.total, self.state
            );
        }
        for issue in &self.issues {
            println!("  {}: {}", issue.component, issue.reason);
        }
        if self.missing != 0 {
            println!("Missing build products will be rebuilt when needed for packaging.");
        }
    }
}
