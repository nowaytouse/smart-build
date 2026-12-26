//! Observations describe the build, never authorize skipping a compiler.
use super::*;

#[derive(Serialize, Deserialize)]
pub struct Origin {
    builder: String,
    builder_revision: String,
    pub git: Option<Worktree>,
    rustc: Option<String>,
    cargo: Option<String>,
    #[serde(default)]
    pub sdk_build: Option<String>,
    #[serde(default)]
    pub architecture: Option<String>,
    input_digest: String,
}

#[derive(Serialize, Deserialize)]
pub struct Worktree {
    head: String,
    changed_inputs: usize,
    pub other_tracked_changes: usize,
    #[serde(skip)]
    pub outside: Vec<PathBuf>,
    cargo_lock_modified: bool,
}

impl Worktree {
    pub fn read(inputs: &Hashes, config: &Path) -> Option<Self> {
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("--no-optional-locks")
                .args(args)
                .output()
                .ok()?;
            out.status.success().then_some(out.stdout)
        };
        let info =
            String::from_utf8(git(&["rev-parse", "--show-prefix", "--verify", "HEAD"])?).ok()?;
        let (prefix, head) = info.split_once('\n')?;
        let bytes = git(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=normal",
            "--",
            ".",
        ])?;
        let mut state = Self {
            head: head.trim().into(),
            changed_inputs: 0,
            other_tracked_changes: 0,
            outside: Vec::new(),
            cargo_lock_modified: false,
        };
        let root = std::env::current_dir().ok()?;
        for row in bytes.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let name = std::str::from_utf8(row.get(3..)?)
                .ok()?
                .strip_prefix(prefix)?;
            let path = Path::new(name);
            let affects = inputs.contains_key(path)
                || config == root.join(path)
                || (name.ends_with('/') && inputs.keys().any(|key| key.starts_with(path)));
            if affects {
                state.changed_inputs += 1;
                state.cargo_lock_modified |= path == Path::new("Cargo.lock");
            } else if !row.starts_with(b"?? ") {
                state.other_tracked_changes += 1;
                if state.outside.len() < 8 {
                    state.outside.push(path.to_owned());
                }
            }
        }
        Some(state)
    }

    pub fn describe(&self, label: &str) -> String {
        format!(
            "{label} {}: {} uncommitted inputs, {} other tracked changes{}",
            self.head,
            self.changed_inputs,
            self.other_tracked_changes,
            if self.cargo_lock_modified {
                ", Cargo.lock modified"
            } else {
                ""
            }
        )
    }
}

fn version(tool: &str) -> Option<String> {
    version_output(tool, "--version")
}

pub fn nightly_cargo() -> bool {
    version("cargo").is_some_and(|line| {
        line.split_whitespace()
            .nth(1)
            .is_some_and(|v| v.ends_with("-nightly"))
    })
}

pub fn sdk_build() -> Option<String> {
    if cfg!(target_os = "macos") {
        version_output("/usr/bin/xcrun", "--show-sdk-build-version")
    } else {
        None
    }
}

fn version_output(tool: &str, arg: &str) -> Option<String> {
    let out = Command::new(tool).arg(arg).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(std::str::from_utf8(&out.stdout).ok()?.trim().to_owned())
}

impl Origin {
    pub fn refresh_inputs(&mut self, inputs: &Hashes, config: &Path) -> Result<()> {
        self.input_digest = blake3::hash(&serde_json::to_vec(inputs)?).to_string();
        self.git = Worktree::read(inputs, config);
        Ok(())
    }

    /// Planning advice only. An already delivered App does not require a compiler.
    pub fn toolchain_changes(&self) -> Option<Vec<&'static str>> {
        let mut changed = Vec::new();
        for (tool, saved) in [
            ("rustc", self.rustc.as_ref()?),
            ("cargo", self.cargo.as_ref()?),
        ] {
            if version(tool)? != *saved {
                changed.push(tool);
            }
        }
        Some(changed)
    }

    #[cfg(target_os = "macos")]
    pub fn supports_retry(&self, has_cargo: bool) -> bool {
        self.sdk_build.is_some() && (!has_cargo || (self.rustc.is_some() && self.cargo.is_some()))
    }

    pub fn capture(cfg: &Recipe, inputs: &Hashes, config: &Path) -> Result<Self> {
        let rust = cfg.cargo_bins() || cfg.cdylib.is_some();
        let mut origin = Self {
            builder: env!("CARGO_PKG_VERSION").into(),
            sdk_build: sdk_build(),
            architecture: Some(std::env::consts::ARCH.into()),
            builder_revision: env!("SMART_BUILD_REVISION").into(),
            git: None,
            rustc: if rust { version("rustc") } else { None },
            cargo: if rust { version("cargo") } else { None },
            input_digest: String::new(),
        };
        origin.refresh_inputs(inputs, config)?;
        if let Some(state) = &origin.git {
            buildln!("{}", state.describe("Build source"));
        }
        Ok(origin)
    }
}
