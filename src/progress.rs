//! Separate event stream so compiler and application logs cannot corrupt JSONL.
use super::*;
use std::{
    sync::mpsc::{self, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};

pub type Events = Sender<(&'static str, String)>;

pub fn monitor(
    path: Option<&Path>,
    mut estimate: Option<report::Estimate>,
    build: impl FnOnce(Events) -> Result<()>,
) -> Result<()> {
    let mut file = if let Some(path) = path {
        let mut create = fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            create.mode(0o600);
        }
        Some(
            create
                .write(true)
                .create_new(true)
                .open(path)
                .context("create a new events file")?,
        )
    } else {
        None
    };
    let (tx, rx) = mpsc::channel::<(&'static str, String)>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let start = Instant::now();
            if let Some(expected) = estimate {
                eprintln!("[smart-build] {expected}");
            }
            let mut last = start;
            let mut phase = "build".to_owned();
            loop {
                let (event, detail) = match rx.recv_timeout(Duration::from_secs(15)) {
                    Ok((kind, detail)) => {
                        last = Instant::now();
                        if kind == "phase" {
                            phase.clone_from(&detail);
                        }
                        (kind, Some(detail))
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        let eta = estimate.map_or_else(String::new, |expected| {
                            let elapsed=start.elapsed().as_millis() as u64;
                            if elapsed>=expected.max_ms {" Past the observed range.".into()} else {
                                format!(" Observed range: {} to {}s remaining ({} confidence).", expected.min_ms.saturating_sub(elapsed)/1000,(expected.max_ms-elapsed).div_ceil(1000),expected.confidence)
                            }
                        });
                        eprintln!("[smart-build] {phase}, {}s elapsed, {}s since last event. Still waiting.{eta}",
                            start.elapsed().as_secs(), last.elapsed().as_secs());
                        ("heartbeat", None)
                    }
                };
                if let Some(expected) = estimate
                    && (phase == "publication_retry"
                        || (expected.built == 0 && (event == "cargo_built" || phase == "swift")))
                {
                    estimate = None;
                    eprintln!("[smart-build] Build path changed, withdrawing time estimate.");
                }
                if let Some(out) = &mut file {
                    let elapsed = start.elapsed().as_millis() as u64;
                    let remaining = estimate.and_then(|e| e.median_ms.checked_sub(elapsed))
                        .filter(|ms| *ms > 0 && event != "finish");
                    let row = serde_json::json!({"schema":1,"event":event,"phase":phase,
                        "detail":detail,"elapsed_ms":elapsed,"quiet_ms":last.elapsed().as_millis(),
                        "remaining_ms":remaining,"estimate":estimate.filter(|e| elapsed<e.max_ms && event!="finish")});
                    if let Err(error) = writeln!(out, "{row}") {
                        eprintln!("Warning: event log stopped: {error}");
                        file = None;
                    }
                }
            }
        });
        build(tx)
    })
}
