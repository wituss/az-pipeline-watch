use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use crate::{
    azure::Api,
    model::{Build, Record, approval_stages},
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) stage: String,
    record_id: String,
    attempt: u64,
    approvals: BTreeSet<String>,
}

pub(crate) fn candidates(
    api: &impl Api,
    build: &Build,
    records: &[Record],
    stopped: &AtomicBool,
) -> Result<Vec<Candidate>> {
    if !matches!(
        build.status.as_str(),
        "completed" | "inProgress" | "notStarted"
    ) || matches!(build.result.as_deref(), Some("canceled"))
    {
        return Ok(Vec::new());
    }
    let mappings = approval_stages(records, true)?;
    let mut stages: Vec<_> = records.iter().filter(|r| r.kind == "Stage").collect();
    stages.sort_by_key(|r| r.order);
    let mut result = Vec::new();
    for stage in stages {
        if stopped.load(Ordering::Relaxed) {
            break;
        }
        if stage.state != "completed"
            || !matches!(stage.result.as_deref(), Some("skipped" | "failed"))
        {
            continue;
        }
        let stage_id = stage.stage_id()?;
        let mut approvals = BTreeSet::new();
        let mut blocked = false;
        for (id, _) in mappings
            .iter()
            .filter(|(_, owner)| owner.as_str() == stage_id)
        {
            if stopped.load(Ordering::Relaxed) {
                return Ok(Vec::new());
            }
            let approval = api.approval(id)?;
            if approval.status == "timedOut" {
                approvals.insert(id.clone());
            }
            blocked |= !matches!(
                approval.status.as_str(),
                "timedOut" | "approved" | "skipped"
            );
        }
        for record in records.iter().filter(|r| {
            matches!(r.result.as_deref(), Some("failed" | "canceled"))
                && !matches!(
                    r.kind.as_str(),
                    "Stage" | "Checkpoint" | "Checkpoint.Approval"
                )
        }) {
            let mut parent = record.parent_id.as_deref();
            let mut visited = BTreeSet::new();
            while let Some(id) = parent {
                ensure!(visited.insert(id), "Cycle in timeline parents");
                if id == stage.id {
                    blocked = true;
                    break;
                }
                parent = records
                    .iter()
                    .find(|r| r.id == id)
                    .context("Failed record references missing timeline parent")?
                    .parent_id
                    .as_deref();
            }
        }
        if !blocked && !approvals.is_empty() {
            let attempt = stage.attempt.with_context(|| {
                format!("Cannot safely retry {stage_id}: stage attempt is missing")
            })?;
            ensure!(attempt > 0, "Invalid attempt for stage {stage_id}");
            ensure!(
                stage.order.is_some(),
                "Cannot safely retry {stage_id}: stage order is missing"
            );
            result.push(Candidate {
                stage: stage_id.to_owned(),
                record_id: stage.id.clone(),
                attempt,
                approvals,
            });
        }
    }
    Ok(result)
}

#[derive(Default)]
pub(crate) struct RetryState {
    counts: BTreeMap<String, u64>,
    submitted: BTreeSet<(String, u64)>,
    transition_deadline: Option<Instant>,
}

#[derive(Debug)]
pub(crate) struct RetryReport {
    pub(crate) output: String,
    pub(crate) keep_monitoring: bool,
}

impl RetryState {
    pub(crate) fn process(
        &mut self,
        api: &impl Api,
        limit: u64,
        dry_run: bool,
        timeout: Duration,
        stopped: &AtomicBool,
    ) -> Result<RetryReport> {
        let mut report = RetryReport {
            output: format!("Retry approval timeouts: enabled; limit {limit} per stage/session\n"),
            keep_monitoring: false,
        };
        if stopped.load(Ordering::Relaxed) {
            return Ok(report);
        }
        let build = api.build()?;
        // A later monitor snapshot may complete after this scan. Scan that
        // completion next cycle rather than exiting before inspecting its timeouts.
        report.keep_monitoring = build.status != "completed";
        if stopped.load(Ordering::Relaxed) {
            return Ok(report);
        }
        let records = api.timeline()?;
        let planned = candidates(api, &build, &records, stopped)?;
        if planned.is_empty() {
            writeln!(
                report.output,
                "  No stages eligible for approval-timeout retry."
            )?;
        }
        for candidate in planned {
            if stopped.load(Ordering::Relaxed) {
                break;
            }
            let count = self.counts.get(&candidate.stage).copied().unwrap_or(0);
            writeln!(
                report.output,
                "  Approval timedOut: {} attempt {}; retries {count}/{limit}",
                candidate.stage, candidate.attempt
            )?;
            if !dry_run {
                let current_build = api.build()?;
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                let current = api.timeline()?;
                if !candidates(api, &current_build, &current, stopped)?.contains(&candidate) {
                    writeln!(
                        report.output,
                        "  Retry/build changed; leaving {} untouched.",
                        candidate.stage
                    )?;
                    continue;
                }
            }
            ensure!(
                count < limit,
                "Stage {} reached retry limit {limit}; approval timed out again",
                candidate.stage
            );
            ensure!(
                !self
                    .submitted
                    .contains(&(candidate.stage.clone(), candidate.attempt)),
                "Stage {} attempt {} was already retried; refusing another PATCH",
                candidate.stage,
                candidate.attempt
            );
            if dry_run {
                writeln!(report.output, "  DRY RUN: would retry {}", candidate.stage)?;
                continue;
            }
            if stopped.load(Ordering::Relaxed) {
                break;
            }
            self.submitted
                .insert((candidate.stage.clone(), candidate.attempt));
            self.counts.insert(candidate.stage.clone(), count + 1);
            api.retry_stage(&candidate.stage).with_context(|| {
                format!(
                    "Build {} stage {} attempt {} retry write failed or uncertain; inspect Azure DevOps (no automatic retry)",
                    build.id, candidate.stage, candidate.attempt
                )
            })?;
            writeln!(report.output, "  Retry submitted for {}", candidate.stage)?;
            let deadline = Instant::now() + timeout;
            loop {
                let updated = api.timeline().with_context(|| {
                    format!(
                        "Cannot verify retry for {}; inspect Azure DevOps (no automatic retry)",
                        candidate.stage
                    )
                })?;
                // Validate the timeline before accepting a new attempt.
                approval_stages(&updated, true)?;
                if updated.iter().any(|r| {
                    r.kind == "Stage"
                        && r.identifier.as_deref() == Some(&candidate.stage)
                        && r.attempt.is_some_and(|attempt| attempt > candidate.attempt)
                }) {
                    writeln!(
                        report.output,
                        "  Confirmed new attempt for {}",
                        candidate.stage
                    )?;
                    self.transition_deadline = Some(Instant::now() + timeout);
                    break;
                }
                ensure!(
                    Instant::now() < deadline,
                    "Retry for {} was not confirmed; inspect Azure DevOps (no automatic retry)",
                    candidate.stage
                );
                thread::sleep(
                    Duration::from_millis(100)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        }
        if self.transition_deadline.is_some() && !stopped.load(Ordering::Relaxed) {
            let current_build = api.build()?;
            if current_build.status == "completed" {
                let records = api.timeline()?;
                report.keep_monitoring = records.iter().any(|r| {
                    r.kind == "Stage"
                        && r.state != "completed"
                        && r.resumed()
                        && r.identifier
                            .as_ref()
                            .is_some_and(|id| self.counts.contains_key(id))
                });
                ensure!(
                    !report.keep_monitoring
                        || self
                            .transition_deadline
                            .is_some_and(|deadline| Instant::now() < deadline),
                    "Build status did not change after confirmed stage retry; inspect Azure DevOps"
                );
            } else {
                report.keep_monitoring = true;
                self.transition_deadline = None;
            }
        }
        Ok(report)
    }
}
