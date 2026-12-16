//! Separate event stream so compiler and application logs cannot corrupt JSONL.
use super::*;
use std::{
    sync::mpsc::{self, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};

pub type Events = Sender<(&'static str, String)>;

pub fn monitor(path: Option<&Path>, build: impl FnOnce(Events) -> Result<()>) -> Result<()> {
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
                        eprintln!("[smart-build] {phase}, {}s elapsed, {}s since last event. Still waiting.",
                            start.elapsed().as_secs(), last.elapsed().as_secs());
                        ("heartbeat", None)
                    }
                };
                if let Some(out) = &mut file {
                    let row = serde_json::json!({"schema":1,"event":event,"phase":phase,
                        "detail":detail,"elapsed_ms":start.elapsed().as_millis(),"quiet_ms":last.elapsed().as_millis()});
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
