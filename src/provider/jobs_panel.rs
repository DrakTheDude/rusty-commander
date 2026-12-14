//! `Jobs` panel (`F2 → Jobs`): live monitor & manager for durable background jobs that survive
//! quitting `rusty-commander`, closing the terminal, or SSH disconnects.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use ratatui::layout::Constraint;

use crate::durable_jobs::{self, DurableJob, DurableSpec, DurableStatus};
use crate::jobs::{human_bytes, human_duration};
use crate::provider::{ActionCtx, ActionDef, Column, Item, ItemKind, Nav, Outcome, Provider, Source, sanitize};

const METER_CELLS: usize = 8;
const EMPTY_KEY: &str = "__no_durable_jobs__";

pub struct JobsProvider {
    dir: PathBuf,
    jobs: Vec<DurableJob>,
    items: Vec<Item>,
}

impl JobsProvider {
    pub fn with_dir(dir: PathBuf) -> Result<Self> {
        let mut p = Self {
            dir,
            jobs: Vec::new(),
            items: Vec::new(),
        };
        p.refresh()?;
        Ok(p)
    }

    fn selected(&self, idx: usize) -> Option<&DurableJob> {
        self.jobs.get(idx)
    }

    fn has_finished(&self) -> bool {
        self.jobs.iter().any(|j| !j.status.is_active())
    }
}

fn meter(fraction: Option<f64>, status: DurableStatus) -> String {
    let frac = match status {
        DurableStatus::Done => 1.0,
        DurableStatus::Running | DurableStatus::Queued => fraction.unwrap_or(0.0),
        DurableStatus::Failed | DurableStatus::Cancelled => fraction.unwrap_or(0.0),
    };
    let filled = (frac.clamp(0.0, 1.0) * METER_CELLS as f64).round() as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(METER_CELLS - filled))
}

fn status_col(job: &DurableJob) -> String {
    match job.status {
        DurableStatus::Queued => "queued…".into(),
        DurableStatus::Running => {
            if let Some(frac) = job.fraction() {
                let pct = (frac * 100.0).round() as u64;
                if let Some(r) = job.rate_bps.filter(|&r| r > 0.0 && job.unit == "bytes") {
                    if let Some(eta) = job.eta() {
                        return format!(
                            "{pct}% {}/s {}",
                            human_bytes(r as u64),
                            human_duration(eta)
                        );
                    }
                    return format!("{pct}% {}/s", human_bytes(r as u64));
                }
                return format!("{pct}%");
            }
            if job.unit == "lines" && job.done > 0 {
                return format!("{} lines", job.done);
            }
            human_duration(Duration::from_secs(job.elapsed_secs()))
        }
        DurableStatus::Done => {
            let dur = human_duration(Duration::from_secs(job.elapsed_secs()));
            if job.unit == "bytes" && job.done > 0 {
                format!("done {} ({dur})", human_bytes(job.done))
            } else {
                format!("done ({dur})")
            }
        }
        DurableStatus::Failed => "failed".into(),
        DurableStatus::Cancelled => "cancelled".into(),
    }
}

fn item_kind(status: DurableStatus) -> ItemKind {
    match status {
        DurableStatus::Done => ItemKind::Ok,
        DurableStatus::Queued | DurableStatus::Running | DurableStatus::Cancelled => ItemKind::Warn,
        DurableStatus::Failed => ItemKind::Bad,
    }
}

fn format_epoch(epoch: u64) -> String {
    use chrono::{Local, TimeZone};
    Local
        .timestamp_opt(epoch as i64, 0)
        .single()
        .map_or_else(|| epoch.to_string(), |dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
}

impl Provider for JobsProvider {
    fn source(&self) -> Source {
        Source::Jobs
    }

    fn title(&self) -> String {
        let active = self.jobs.iter().filter(|j| j.status.is_active()).count();
        if active > 0 {
            format!("Jobs ({active} running)")
        } else if !self.jobs.is_empty() {
            format!("Jobs ({})", self.jobs.len())
        } else {
            "Jobs".into()
        }
    }

    fn columns(&self) -> Vec<Column> {
        vec![
            Column::new("Job", Constraint::Fill(1)),
            Column::new("Progress", Constraint::Length(METER_CELLS as u16)).gauge(),
            Column::new("Status", Constraint::Length(22)).right(),
        ]
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    fn refresh(&mut self) -> Result<()> {
        self.jobs = durable_jobs::list_jobs(&self.dir);
        if self.jobs.is_empty() {
            self.items = vec![Item {
                key: EMPTY_KEY.into(),
                name: "No durable jobs — F5/F6/F8 or type `bg <cmd>`".into(),
                cols: vec![String::new(), String::new()],
                kind: ItemKind::Dim,
            }];
            return Ok(());
        }
        self.items = self
            .jobs
            .iter()
            .map(|j| Item {
                key: j.id.clone(),
                name: format!("[{}] {}", j.kind, sanitize(&j.label)),
                cols: vec![meter(j.fraction(), j.status), status_col(j)],
                kind: item_kind(j.status),
            })
            .collect();
        Ok(())
    }

    fn status(&self, idx: usize) -> String {
        let Some(job) = self.selected(idx) else {
            return "Durable jobs survive quitting Rusty & SSH disconnects".into();
        };
        if !job.verdict.is_empty() {
            return sanitize(&job.verdict);
        }
        format!(
            "{} · {} · {}",
            job.id,
            job.status.label(),
            job.progress_summary()
        )
    }

    fn activate(&mut self, idx: usize) -> Result<Nav> {
        let Some(job) = self.selected(idx) else {
            return Ok(Nav::Stay);
        };
        match &job.spec {
            DurableSpec::Copy { pairs, .. } | DurableSpec::Move { pairs, .. } => {
                if let Some((_, dst)) = pairs.first() {
                    if dst.is_dir() {
                        return Ok(Nav::OpenFiles {
                            dir: dst.clone(),
                            select: None,
                        });
                    }
                    if let Some(parent) = dst.parent().filter(|p| p.is_dir()) {
                        let select = dst
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned());
                        return Ok(Nav::OpenFiles {
                            dir: parent.to_path_buf(),
                            select,
                        });
                    }
                }
            }
            DurableSpec::Delete { roots, .. } => {
                if let Some(parent) = roots.first().and_then(|r| r.parent()).filter(|p| p.is_dir())
                {
                    return Ok(Nav::OpenFiles {
                        dir: parent.to_path_buf(),
                        select: None,
                    });
                }
            }
            DurableSpec::Shell { .. } => {}
        }
        let mut rows = self.details(idx);
        rows.extend(self.extra_details(idx));
        Ok(Nav::Outcome(Outcome::Info {
            title: sanitize(&job.label),
            rows,
        }))
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        let job = self.selected(idx);
        Some(match key {
            7 => ActionDef::new("Clear done")
                .withheld_if(!self.has_finished(), "no finished jobs to clear"),
            8 => match job {
                Some(j) if j.status.is_active() => ActionDef::new("Cancel").destructive(),
                Some(_) => ActionDef::new("Remove"),
                None => ActionDef::new("Cancel").withheld_if(true, "no job selected"),
            },
            _ => return None,
        })
    }

    fn perform(&mut self, key: u8, idx: usize, _ctx: &ActionCtx) -> Result<Outcome> {
        match key {
            7 => {
                let n = durable_jobs::clear_finished(&self.dir);
                self.refresh()?;
                Ok(Outcome::Done(format!("Cleared {n} finished job(s)")))
            }
            8 => {
                let Some(job) = self.selected(idx).cloned() else {
                    bail!("no job selected");
                };
                let msg = if job.status.is_active() {
                    durable_jobs::cancel_job(&self.dir, &job.id)?
                } else {
                    durable_jobs::remove_job(&self.dir, &job.id)?
                };
                self.refresh()?;
                Ok(Outcome::Done(msg))
            }
            _ => bail!("F{key} does nothing here"),
        }
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(job) = self.selected(idx) else {
            return vec![
                ("Store".into(), sanitize(&self.dir.display().to_string())),
                (
                    "Note".into(),
                    "Durable jobs run as detached workers and survive Ctrl+Q & SSH disconnects."
                        .into(),
                ),
            ];
        };
        let mut rows = vec![
            ("Job ID".into(), job.id.clone()),
            ("Label".into(), sanitize(&job.label)),
            ("Kind".into(), job.kind.clone()),
            ("Status".into(), job.status.label().into()),
            (
                "Worker PID".into(),
                job.pid
                    .map_or_else(|| "—".into(), |p| p.to_string()),
            ),
            ("Progress".into(), job.progress_summary()),
            ("Started".into(), format_epoch(job.started_epoch)),
            (
                "Elapsed".into(),
                human_duration(Duration::from_secs(job.elapsed_secs())),
            ),
        ];
        if let Some(fin) = job.finished_epoch {
            rows.push(("Finished".into(), format_epoch(fin)));
        }
        match &job.spec {
            DurableSpec::Copy { pairs, .. } | DurableSpec::Move { pairs, .. } => {
                if let Some((src, dst)) = pairs.first() {
                    rows.push(("Source".into(), sanitize(&src.display().to_string())));
                    rows.push(("Destination".into(), sanitize(&dst.display().to_string())));
                }
                if pairs.len() > 1 {
                    rows.push(("Items".into(), format!("{} total", pairs.len())));
                }
            }
            DurableSpec::Delete { roots, .. } => {
                if let Some(first) = roots.first() {
                    rows.push(("Target".into(), sanitize(&first.display().to_string())));
                }
                if roots.len() > 1 {
                    rows.push(("Targets".into(), format!("{} roots", roots.len())));
                }
            }
            DurableSpec::Shell { cmd, cwd } => {
                rows.push(("Command".into(), sanitize(cmd)));
                rows.push(("Folder".into(), sanitize(&cwd.display().to_string())));
            }
        }
        if !job.verdict.is_empty() {
            rows.push(("Verdict".into(), sanitize(&job.verdict)));
        }
        if let Some(log) = &job.log_path {
            rows.push(("Log".into(), sanitize(&log.display().to_string())));
            let tail = durable_jobs::tail_log(job, 6);
            for (i, line) in tail.into_iter().enumerate() {
                rows.push((
                    if i == 0 {
                        "Output".into()
                    } else {
                        String::new()
                    },
                    line,
                ));
            }
        }
        rows
    }

    fn extra_details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(job) = self.selected(idx) else {
            return Vec::new();
        };
        if job.log_path.is_none() {
            return Vec::new();
        }
        let tail = durable_jobs::tail_log(job, 24);
        if tail.len() <= 6 {
            return Vec::new();
        }
        let mut rows = vec![("Log tail".into(), format!("last {} lines", tail.len()))];
        for line in tail {
            rows.push((String::new(), line));
        }
        rows
    }

    fn viewable_path(&self, idx: usize) -> Option<PathBuf> {
        let job = self.selected(idx)?;
        let p = job.log_path.as_ref()?;
        p.is_file().then(|| p.clone())
    }

    fn refresh_every(&self) -> Option<Duration> {
        Some(Duration::from_secs(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable_jobs::{DurableJob, save_atomic};

    fn dummy_job(id: &str, status: DurableStatus, log: Option<PathBuf>) -> DurableJob {
        DurableJob {
            id: id.into(),
            label: format!("Copy {id}"),
            kind: "copy".into(),
            status,
            pid: (status == DurableStatus::Running).then_some(std::process::id()),
            pid_start: None,
            done: 50,
            total: Some(100),
            unit: "bytes".into(),
            rate_bps: Some(10_000_000.0),
            started_epoch: durable_jobs::now_epoch(),
            updated_epoch: durable_jobs::now_epoch(),
            finished_epoch: (!status.is_active()).then_some(durable_jobs::now_epoch()),
            verdict: if status == DurableStatus::Done {
                "Copied OK".into()
            } else {
                String::new()
            },
            spec: DurableSpec::Copy {
                pairs: vec![],
                overwrite: false,
            },
            log_path: log,
        }
    }

    #[test]
    fn empty_store_shows_friendly_hint_and_withholds_actions() {
        let dir = tempfile::tempdir().unwrap();
        let p = JobsProvider::with_dir(dir.path().to_path_buf()).unwrap();
        assert_eq!(p.items().len(), 1);
        assert_eq!(p.items()[0].kind, ItemKind::Dim);
        assert!(p.action(7, 0).unwrap().withheld.is_some());
        assert!(p.action(8, 0).unwrap().withheld.is_some());
    }

    #[test]
    fn lists_jobs_clears_finished_and_removes_one() {
        let dir = tempfile::tempdir().unwrap();
        let j1 = dummy_job("job-running", DurableStatus::Running, None);
        let j2 = dummy_job("job-done", DurableStatus::Done, None);
        save_atomic(&dir.path().join("job-running.json"), &j1).unwrap();
        save_atomic(&dir.path().join("job-done.json"), &j2).unwrap();

        let mut p = JobsProvider::with_dir(dir.path().to_path_buf()).unwrap();
        assert_eq!(p.items().len(), 2);
        // Active first!
        assert_eq!(p.items()[0].key, "job-running");
        assert_eq!(p.items()[1].key, "job-done");
        assert!(p.title().contains("1 running"));

        // F8 on active is destructive ("Cancel"), on finished is constructive ("Remove").
        let a_run = p.action(8, 0).unwrap();
        assert_eq!(a_run.label, "Cancel");
        assert_eq!(a_run.verb, crate::provider::Verb::Destructive);
        let a_done = p.action(8, 1).unwrap();
        assert_eq!(a_done.label, "Remove");
        assert_eq!(a_done.verb, crate::provider::Verb::Constructive);

        // F7 clears only the finished job.
        let ctx = ActionCtx {
            target_dir: None,
            input: None,
            dest: None,
            overwrite: false,
        };
        let out = p.perform(7, 0, &ctx).unwrap();
        assert!(matches!(out, Outcome::Done(s) if s.contains("Cleared 1")));
        assert_eq!(p.items().len(), 1);
        assert_eq!(p.items()[0].key, "job-running");
    }
}
