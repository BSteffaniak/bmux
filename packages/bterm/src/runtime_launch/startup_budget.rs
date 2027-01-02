//! How long a companion may take to become ready.
//!
//! A first start hashes and copies an executable that can exceed a gigabyte, so its length
//! depends on the build and the disk. What tells a slow start from a stuck one is progress:
//! time counts against the start only while none is seen. A limit on the whole start ends
//! one that looks busy forever.
use std::{
    future::Future,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use bmux_error::{Result, bail};

use super::{RuntimeLaunchSpec, RuntimeProbe, process_activity};

/// Processor time a companion must use for it to count as working. What an idle server's
/// timers use between two looks stays far below it.
const WORKING: Duration = Duration::from_millis(250);

pub(super) struct StartupBudget {
    started: Instant,
    last_progress: Instant,
    stall: Duration,
    limit: Duration,
    diagnostic_file: PathBuf,
    ownership_file: PathBuf,
    /// The companion last looked at, and its processor time when it last counted as working.
    worked: Option<(u32, Duration)>,
    diagnostics: Option<u64>,
    starting: bool,
}

impl StartupBudget {
    pub(super) fn new(spec: &RuntimeLaunchSpec) -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_progress: now,
            stall: spec.timeout,
            limit: spec.limit,
            diagnostics: written(&spec.diagnostic_file),
            diagnostic_file: spec.diagnostic_file.clone(),
            ownership_file: spec.ownership_file.clone(),
            worked: None,
            starting: false,
        }
    }

    /// When the start fails unless progress is seen first.
    pub(super) fn deadline(&self) -> Instant {
        (self.last_progress + self.stall).min(self.started + self.limit)
    }

    /// Look for progress: the server claimed its runtime, wrote diagnostics, or its process
    /// (`child`, else the one another window started) did some work.
    pub(super) fn observe(&mut self, state: Option<&RuntimeProbe>, child: Option<u32>) {
        let mut progress = false;
        if state == Some(&RuntimeProbe::Starting) && !self.starting {
            self.starting = true;
            progress = true;
        }
        let diagnostics = written(&self.diagnostic_file);
        if diagnostics != self.diagnostics {
            self.diagnostics = diagnostics;
            progress = true;
        }
        if let Some(pid) = child.or_else(|| self.launched_elsewhere())
            && let Some(used) = process_activity::cpu_time(pid)
        {
            let since = match self.worked {
                Some((known, before)) if known == pid => before + WORKING,
                _ => Duration::ZERO,
            };
            if used >= since {
                self.worked = Some((pid, used));
                progress = true;
            }
        }
        if progress {
            self.last_progress = Instant::now();
        }
    }

    /// `future`'s output, unless the start's time runs out first.
    pub(super) async fn bound<F: Future>(&self, future: F) -> Result<F::Output> {
        let remaining = self.deadline().saturating_duration_since(Instant::now());
        match switchy_async::time::timeout(remaining, future).await {
            Ok(output) => Ok(output),
            Err(_) => self
                .check()
                .and_then(|()| bail!("companion startup timed out")),
        }
    }

    /// Wait `interval`, or until the time runs out.
    pub(super) async fn pause(&self, interval: Duration) -> Result<()> {
        self.check()?;
        let remaining = self.deadline().saturating_duration_since(Instant::now());
        switchy_async::time::sleep(interval.min(remaining)).await;
        Ok(())
    }

    /// # Errors
    /// The time ran out: why, and where to look.
    pub(super) fn check(&self) -> Result<()> {
        let now = Instant::now();
        if now < self.deadline() {
            return Ok(());
        }
        let diagnostics = self.diagnostic_file.display();
        if now >= self.started + self.limit {
            bail!(
                "companion startup timed out: still not ready after {:?}; it was left running; \
                 diagnostics: {diagnostics}",
                self.limit
            );
        }
        bail!(
            "companion startup timed out: no progress for {:?}; it was left running; \
             diagnostics: {diagnostics}",
            self.stall
        );
    }

    /// The process the window holding the startup claim wrote down. Only ever looked at
    /// for its processor time, so a stale number can do no more than delay the timeout.
    fn launched_elsewhere(&self) -> Option<u32> {
        std::fs::read_to_string(launched_file(&self.ownership_file))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

/// Where the process to watch is written: into the claim itself, or beside it on Windows,
/// where nobody else can read a claim that is held.
fn launched_file(claim: &Path) -> std::borrow::Cow<'_, Path> {
    if cfg!(windows) {
        claim.with_extension("pid").into()
    } else {
        claim.into()
    }
}

/// Tell windows waiting for `claim`, the open file at `path`, which process to watch.
pub(super) fn record_launched(path: &Path, claim: &std::fs::File, pid: u32) -> std::io::Result<()> {
    use std::io::{Seek as _, SeekFrom, Write as _};
    if cfg!(windows) {
        return std::fs::write(launched_file(path), format!("{pid}\n"));
    }
    let mut claim = claim;
    claim.set_len(0)?;
    claim.seek(SeekFrom::Start(0))?;
    writeln!(claim, "{pid}")
}

fn written(diagnostics: &std::path::Path) -> Option<u64> {
    std::fs::metadata(diagnostics)
        .ok()
        .map(|metadata| metadata.len())
}
