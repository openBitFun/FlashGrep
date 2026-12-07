//! Phase timing for the daemon's request paths, off unless a log path is set.
//!
//! The daemon spawns with its stderr detached, so a measurement that has to come out of a
//! running daemon writes to a file named by `FLASHGREP_PHASE_LOG` instead. One line per
//! instrumented operation, marks as offsets from its start:
//!
//! ```text
//! op=search seq=7 total_us=38104 observe_head_us=27 scope_us=41 status_us=2 overlay_us=310 base_open_us=37402 view_us=118 search_us=196
//! ```
//!
//! The marks are absent, not zero, when the operation returns early, so a line also says
//! which path the request took. The `seq` is per-process: `seq=1` is the first request the
//! daemon served, which is the one that pays for opens nobody has warmed yet.

use std::{
    env,
    fs::OpenOptions,
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::Instant,
};

static LOG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn log_path() -> Option<&'static PathBuf> {
    LOG_PATH
        .get_or_init(|| env::var_os("FLASHGREP_PHASE_LOG").map(PathBuf::from))
        .as_ref()
}

pub(super) struct PhaseMarks {
    enabled: bool,
    operation: &'static str,
    sequence: u64,
    started: Instant,
    marks: Vec<(&'static str, u128)>,
}

impl PhaseMarks {
    pub(super) fn start(operation: &'static str) -> Self {
        let enabled = log_path().is_some();
        Self {
            enabled,
            operation,
            sequence: if enabled {
                SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1
            } else {
                0
            },
            started: Instant::now(),
            marks: Vec::new(),
        }
    }

    /// Time since the operation started, in microseconds, for a caller that wants to wrap
    /// work the marks do not cover.
    pub(super) fn mark(&mut self, name: &'static str) {
        if !self.enabled {
            return;
        }
        let elapsed = self.started.elapsed().as_micros();
        self.marks.push((name, elapsed));
    }

    pub(super) fn finish(self) {
        if !self.enabled {
            return;
        }
        let Some(path) = log_path() else {
            return;
        };
        let total = self.started.elapsed().as_micros();
        let mut line = format!(
            "op={} seq={} total_us={total}",
            self.operation, self.sequence
        );
        let mut previous = 0;
        for (name, at) in &self.marks {
            line.push_str(&format!(" {name}_us={}", at.saturating_sub(previous)));
            previous = *at;
        }
        if previous < total {
            line.push_str(&format!(" tail_us={}", total - previous));
        }
        line.push('\n');
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = file.write_all(line.as_bytes());
        }
    }
}
