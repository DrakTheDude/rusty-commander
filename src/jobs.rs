//! Background jobs: slow work (copies, service starts) runs on a worker thread and reports
//! progress over a channel; the UI stays live, the row stays busy, and Ctrl+C can cancel.
//!
//! A job's closure owns everything it needs (paths, unit names). It never touches a provider,
//! so providers do not need to be `Send`. It ends with a verdict the job itself checked
//! (state after, not exit code), or with a request to finish in the user's terminal.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::Result;

/// Runs right after a terminal round-trip and says what is now true.
pub type Verify = Box<dyn FnOnce() -> Result<String> + Send>;

/// A command to run in the person's own terminal, outside the TUI.
pub struct TerminalRun {
    pub cmd: String,
    pub cwd: PathBuf,
    /// Says what is actually true afterwards (never blindly trust an exit code).
    pub verify: Option<Verify>,
    /// Wait for Enter before coming back, so the output can be read. A full-screen program
    /// (editor, pager) has nothing left to read; a failure pauses regardless.
    pub pause: bool,
    /// Not a command: the person's own interactive shell (Ctrl+O). No header, no exit line,
    /// no pause; they leave it with `exit` or Ctrl+D.
    pub own_shell: bool,
}

impl TerminalRun {
    pub fn new(cmd: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            cmd: cmd.into(),
            cwd: cwd.into(),
            verify: None,
            pause: true,
            own_shell: false,
        }
    }

    /// Ctrl+O: hide the panels and hand over the terminal to an interactive shell in `cwd`.
    pub fn own_shell(cwd: impl Into<PathBuf>) -> Self {
        Self {
            own_shell: true,
            pause: false,
            ..Self::new("", cwd)
        }
    }
    pub fn verify(mut self, v: Verify) -> Self {
        self.verify = Some(v);
        self
    }
    pub fn full_screen(mut self) -> Self {
        self.pause = false;
        self
    }
}

pub enum JobEnd {
    Done(String),
    /// Needs a password or a human: finish in the terminal, then run `verify`.
    Terminal(TerminalRun),
    /// A recursive delete was measured: show the cost and ask (the app opens the dialog).
    AskDelete(Box<crate::rmtree::Plan>),
}

pub type Work = Box<dyn FnOnce(&JobCtx) -> Result<JobEnd> + Send>;

pub struct JobSpec {
    /// Shown in the news bar: "Copying photos → /mnt/backup".
    pub label: String,
    /// The item keys this job works on; those rows are busy until it lands.
    pub busy_keys: Vec<String>,
    pub work: Work,
}

impl JobSpec {
    pub fn new(
        label: impl Into<String>,
        busy_key: Option<String>,
        work: impl FnOnce(&JobCtx) -> Result<JobEnd> + Send + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            busy_keys: busy_key.into_iter().collect(),
            work: Box::new(work),
        }
    }

    /// Several rows at once (a job on marked items).
    pub fn busy_all(mut self, keys: Vec<String>) -> Self {
        self.busy_keys = keys;
        self
    }
}

enum Msg {
    Progress {
        id: u64,
        done: u64,
        total: Option<u64>,
    },
    Finished {
        id: u64,
        result: Result<JobEnd>,
    },
}

/// Handed to the worker: report progress, check for cancellation.
pub struct JobCtx {
    id: u64,
    tx: Sender<Msg>,
    /// Optional direct progress sink used by detached `--run-job` workers.
    worker_tx: Option<Sender<(u64, Option<u64>)>>,
    cancel: Arc<AtomicBool>,
    /// Tests: request cancel once progress reaches this many units, so "cancelled midway"
    /// is deterministic instead of a race against a fast disk.
    cancel_at: Option<u64>,
}

impl JobCtx {
    pub fn progress(&self, done: u64, total: Option<u64>) {
        if self.cancel_at.is_some_and(|at| done >= at) {
            self.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(wtx) = &self.worker_tx {
            let _ = wtx.send((done, total));
            return;
        }
        let _ = self.tx.send(Msg::Progress {
            id: self.id,
            done,
            total,
        });
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Bail out of the job if cancelled. Call between units of work.
    pub fn check(&self) -> Result<()> {
        if self.cancelled() {
            anyhow::bail!("cancelled");
        }
        Ok(())
    }
}

impl JobCtx {
    /// A context outside any `Jobs`, for driving a job body directly.
    pub fn detached(cancel_at: Option<u64>) -> Self {
        let (tx, _rx) = channel();
        Self {
            id: 0,
            tx,
            worker_tx: None,
            cancel: Arc::default(),
            cancel_at,
        }
    }

    /// A context for a detached durable worker (`--run-job`) streaming progress out-of-process.
    pub(crate) fn for_worker(
        cancel: Arc<AtomicBool>,
        worker_tx: Sender<(u64, Option<u64>)>,
    ) -> Self {
        let (tx, _rx) = channel();
        Self {
            id: 0,
            tx,
            worker_tx: Some(worker_tx),
            cancel,
            cancel_at: None,
        }
    }
}

pub struct Job {
    pub id: u64,
    pub label: String,
    pub side: usize,
    pub busy_keys: Vec<String>,
    pub done: u64,
    pub total: Option<u64>,
    pub started: Instant,
    cancel: Arc<AtomicBool>,
}

impl Job {
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Estimated time left, once there is enough progress to say.
    pub fn eta(&self) -> Option<Duration> {
        let total = self.total?;
        let elapsed = self.started.elapsed().as_secs_f64();
        if self.done == 0 || elapsed < 1.0 || self.done >= total {
            return None;
        }
        let rate = self.done as f64 / elapsed;
        Some(Duration::from_secs_f64((total - self.done) as f64 / rate))
    }
}

/// A finished job's verdict, shown in the news bar for a while.
pub struct Verdict {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

pub const VERDICT_TTL: Duration = Duration::from_secs(8);

/// What a finished job leaves for the app to act on.
pub enum Landed {
    Verdict,
    Terminal(TerminalRun),
    /// The measured plan, with the side of the panel it came from.
    AskDelete(Box<crate::rmtree::Plan>),
}

pub struct Jobs {
    next_id: u64,
    pub running: Vec<Job>,
    pub verdict: Option<Verdict>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

impl Default for Jobs {
    fn default() -> Self {
        let (tx, rx) = channel();
        Self {
            next_id: 1,
            running: Vec::new(),
            verdict: None,
            tx,
            rx,
        }
    }
}

impl Jobs {
    pub fn spawn(&mut self, side: usize, spec: JobSpec) {
        let id = self.next_id;
        self.next_id += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = JobCtx {
            id,
            tx: self.tx.clone(),
            worker_tx: None,
            cancel: cancel.clone(),
            cancel_at: None,
        };
        let work = spec.work;
        std::thread::spawn(move || {
            // A panic in a job must not leave its row busy forever.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&ctx)))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("job crashed")));
            let _ = ctx.tx.send(Msg::Finished { id, result });
        });
        self.running.push(Job {
            id,
            label: spec.label,
            side,
            busy_keys: spec.busy_keys,
            done: 0,
            total: None,
            started: Instant::now(),
            cancel,
        });
    }

    pub fn is_busy(&self, side: usize, key: &str) -> Option<&Job> {
        self.running
            .iter()
            .find(|j| j.side == side && j.busy_keys.iter().any(|k| k == key))
    }

    /// Ask every job to stop (quitting): each cleans up after itself as on Ctrl+C.
    pub fn cancel_all(&mut self) {
        for j in &self.running {
            j.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Ask the newest job to stop. It stops at its next check and cleans up after itself.
    pub fn cancel_newest(&mut self) -> Option<&str> {
        let job = self.running.iter().rev().find(|j| !j.cancel_requested())?;
        job.cancel.store(true, Ordering::Relaxed);
        Some(&job.label)
    }

    /// Drain worker messages. Returns what landed, in order, for the app to act on.
    pub fn pump(&mut self) -> Vec<Landed> {
        let mut landed = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Progress { id, done, total } => {
                    if let Some(j) = self.running.iter_mut().find(|j| j.id == id) {
                        j.done = done;
                        j.total = total;
                    }
                }
                Msg::Finished { id, result } => {
                    let Some(pos) = self.running.iter().position(|j| j.id == id) else {
                        continue;
                    };
                    let job = self.running.remove(pos);
                    match result {
                        Ok(JobEnd::Done(text)) => {
                            self.verdict = Some(Verdict {
                                text,
                                error: false,
                                at: Instant::now(),
                            });
                            landed.push(Landed::Verdict);
                        }
                        Ok(JobEnd::Terminal(run)) => landed.push(Landed::Terminal(run)),
                        Ok(JobEnd::AskDelete(mut plan)) => {
                            plan.side = job.side;
                            landed.push(Landed::AskDelete(plan));
                        }
                        Err(e) => {
                            // On cancel, the outermost context says what was cleaned up
                            // ("partial copy removed"); the inner "cancelled" is implied.
                            let text = if job.cancel_requested() {
                                match e.to_string().as_str() {
                                    "cancelled" => format!("{}: cancelled", job.label),
                                    outer => format!("{}: cancelled, {outer}", job.label),
                                }
                            } else {
                                format!("{}: {e:#}", job.label)
                            };
                            self.verdict = Some(Verdict {
                                text,
                                error: true,
                                at: Instant::now(),
                            });
                            landed.push(Landed::Verdict);
                        }
                    }
                }
            }
        }
        if self
            .verdict
            .as_ref()
            .is_some_and(|v| v.at.elapsed() > VERDICT_TTL)
        {
            self.verdict = None;
        }
        landed
    }

    /// The news bar has something to say.
    pub fn visible(&self) -> bool {
        !self.running.is_empty() || self.verdict.is_some()
    }
}

pub fn human_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

pub fn human_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}
