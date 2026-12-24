//! Separate event stream so compiler and application logs cannot corrupt JSONL.
use super::*;
use std::{
    sync::mpsc::{self, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    None,
    SharedSlotUnavailable,
    MemoryPressure,
}

impl std::fmt::Display for Limit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::None => "no limit applied by Smart Build",
            Self::SharedSlotUnavailable => "shared compiler slot unavailable",
            Self::MemoryPressure => "memory pressure",
        })
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
pub struct Budget {
    pub requested: Option<std::num::NonZeroUsize>,
    pub effective: Option<std::num::NonZeroUsize>,
    pub reason: Limit,
}

#[derive(Clone, Copy, Serialize, Deserialize, Default)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

pub enum Event {
    Note(&'static str, String),
    Budget(Budget),
    Finish {
        outcome: String,
        reason: Option<String>,
        exit: Option<Exit>,
        cargo_finished: Option<bool>,
    },
}

pub type Events = Sender<Event>;

// Forward stderr verbatim. Only pass observed Cargo status categories to the log.
pub fn cargo_diagnostics(input: impl std::io::Read, events: &Events) -> std::io::Result<bool> {
    use std::io::Read;
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    let mut last = "";
    let mut blocked = false;
    let mut at_start = true;
    while input.by_ref().take(8192).read_until(b'\n', &mut line)? != 0 {
        let _ = std::io::stderr().write_all(&line);
        let first = std::mem::replace(&mut at_start, line.ends_with(b"\n"));
        if !first {
            line.clear();
            continue;
        }
        let text = line.trim_ascii_start();
        let activity = if text.starts_with(b"Blocking waiting for file lock") {
            blocked = true;
            "lock_wait"
        } else if text.starts_with(b"Compiling ") {
            "compiling"
        } else if text.starts_with(b"Linking ") {
            "linking"
        } else {
            line.clear();
            continue;
        };
        if last != activity {
            let _ = events.send(Event::Note("cargo_activity", activity.into()));
            last = activity;
        }
        line.clear();
    }
    Ok(blocked)
}

fn create_log(path: &Path) -> Result<fs::File> {
    // Preflight failures use this same writer, sometimes before a receipt exists.
    let parent = path
        .parent()
        .context("missing event log directory")?
        .canonicalize()?;
    for dir in parent.ancestors() {
        ensure!(
            !dir.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app")),
            "choose an event log outside the app bundle"
        );
        if dir
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(STATE))
        {
            ensure!(
                dir == parent
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl")),
                "use a new .jsonl file in {STATE} or log outside the build state directory"
            );
        }
    }
    let mut create = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create.mode(0o600);
    }
    create
        .write(true)
        .create_new(true)
        .open(parent.join(path.file_name().context("missing event log name")?))
        .context("create a new events file")
}

pub fn preflight_error(path: &Path, error: &anyhow::Error) -> Result<()> {
    let row = serde_json::json!({"schema":1,"event":"finish","phase":"preflight",
        "detail":"failed","reason":feedback::reason(error)});
    writeln!(create_log(path)?, "{row}")?;
    Ok(())
}

pub fn monitor(
    path: Option<&Path>,
    mut estimate: Option<report::Estimate>,
    build: impl FnOnce(Events) -> Result<()>,
) -> Result<()> {
    let mut file = path.map(create_log).transpose()?;
    let (tx, rx) = mpsc::channel::<Event>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let start = Instant::now();
            if let Some(expected) = estimate {
                diagnostic!("[smart-build] {expected}");
            }
            let mut last = start;
            let mut phase = "build".to_owned();
            let mut product = None;
            let mut activity = None;
            loop {
                let mut budget = None;
                let mut failure = None;
                let mut child = None;
                let mut completion = None;
                let (event, detail) = match rx.recv_timeout(Duration::from_secs(15)) {
                    Ok(Event::Note(kind, detail)) => {
                        last = Instant::now();
                        if kind == "phase" {
                            phase.clone_from(&detail);
                            activity = None;
                        } else if kind == "cargo_activity" {
                            activity = Some(detail.clone());
                        } else if matches!(kind, "cargo_built" | "cargo_fresh") {
                            product = Some(detail.clone());
                            activity = None;
                        }
                        (kind, Some(detail))
                    }
                    Ok(Event::Budget(current)) => {
                        budget = Some(current);
                        ("budget", None)
                    }
                    Ok(Event::Finish { outcome, reason, exit, cargo_finished }) => {
                        failure = reason;
                        child = exit;
                        completion = cargo_finished;
                        ("finish", Some(outcome))
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        let eta = estimate.map_or_else(String::new, |expected| {
                            let elapsed=start.elapsed().as_millis() as u64;
                            if elapsed>=expected.max_ms {" Past the observed range.".into()} else {
                                format!(" Observed range: {} to {}s remaining ({} confidence).", expected.min_ms.saturating_sub(elapsed)/1000,(expected.max_ms-elapsed).div_ceil(1000),expected.confidence)
                            }
                        });
                        let observed = activity.as_deref().map(|s|format!(" Last Cargo status: {s}.")).unwrap_or_default();
                        let completed = product.as_deref().map(|s|format!(" Last Cargo artifact: {s}.")).unwrap_or_default();
                        diagnostic!("[smart-build] {phase}, {}s elapsed, {}s since last event.{observed}{completed}{eta}",
                            start.elapsed().as_secs(), last.elapsed().as_secs());
                        ("heartbeat", None)
                    }
                };
                if let Some(expected) = estimate
                    && (phase == "publication_retry"
                        || budget.is_some_and(|b| b.requested != b.effective)
                        || (expected.built == 0 && (event == "cargo_built" || phase == "swift")))
                {
                    estimate = None;
                    diagnostic!("[smart-build] Build path changed, withdrawing time estimate.");
                }
                if let Some(out) = &mut file {
                    let elapsed = start.elapsed().as_millis() as u64;
                    let remaining = estimate.and_then(|e| e.median_ms.checked_sub(elapsed))
                        .filter(|ms| *ms > 0 && event != "finish");
                    let row = serde_json::json!({"schema":1,"event":event,"phase":phase,
                        "builder_version":env!("CARGO_PKG_VERSION"),
                        "budget":budget, "reason":failure,"child":child,"cargo_finished":completion,
                        "last_cargo_artifact":product,"last_cargo_activity":activity,
                        "detail":detail,"elapsed_ms":elapsed,"quiet_ms":last.elapsed().as_millis(),
                        "remaining_ms":remaining,"estimate":estimate.filter(|e| elapsed<e.max_ms && event!="finish")});
                    if let Err(error) = writeln!(out, "{row}") {
                        diagnostic!("Warning: event log stopped: {error}");
                        file = None;
                    }
                }
            }
        });
        build(tx)
    })
}
