use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    time::{Duration, SystemTime},
};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Build {
    pub(crate) id: u64,
    pub(crate) status: String,
    pub(crate) result: Option<String>,
    pub(crate) start_time: Option<DateTime<Utc>>,
    pub(crate) finish_time: Option<DateTime<Utc>>,
    pub(crate) build_number: Option<String>,
    pub(crate) definition: Option<BuildDefinition>,
    pub(crate) repository: Option<BuildRepository>,
    pub(crate) source_version: Option<String>,
    #[serde(default)]
    pub(crate) trigger_info: BTreeMap<String, String>,
    #[serde(skip)]
    pub(crate) source_change: Option<BuildChange>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct BuildChange {
    pub(crate) id: String,
    pub(crate) message: Option<String>,
    pub(crate) author: Option<BuildIdentity>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct BuildDefinition {
    pub(crate) name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct BuildRepository {
    pub(crate) name: Option<String>,
    pub(crate) id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BuildIdentity {
    pub(crate) display_name: Option<String>,
}

impl Build {
    pub(crate) fn duration_at(&self, now: SystemTime) -> Result<Option<Duration>> {
        let Some(start) = self.start_time else {
            return Ok(None);
        };
        let end = match self.finish_time {
            Some(finish) => finish,
            None if self.status == "completed" => return Ok(None),
            None => now.into(),
        };
        Ok(Some((end - start).to_std().context(
            "Pipeline end time precedes its start time; check timestamps and local clock",
        )?))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    pub(crate) id: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) identifier: Option<String>,
    pub(crate) name: String,
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) state: String,
    pub(crate) result: Option<String>,
    pub(crate) order: Option<u64>,
    pub(crate) task: Option<Task>,
    pub(crate) attempt: Option<u64>,
    #[serde(default)]
    pub(crate) previous_attempts: Vec<PreviousAttempt>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreviousAttempt {
    pub(crate) attempt: u64,
    pub(crate) record_id: String,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Task {
    pub(crate) name: String,
}

impl Record {
    pub(crate) fn stage_id(&self) -> Result<&str> {
        self.identifier
            .as_deref()
            .context("Stage record has no identifier")
    }

    pub(crate) fn resumed(&self) -> bool {
        self.attempt.is_some_and(|attempt| attempt > 1) || !self.previous_attempts.is_empty()
    }
}

pub(crate) fn can_approve(build: &Build, records: &[Record], approval_id: &str) -> Result<bool> {
    let mapping = approval_stages(records, false)?;
    let Some(stage_id) = mapping.get(approval_id) else {
        return Ok(false);
    };
    let stage = records
        .iter()
        .find(|r| r.kind == "Stage" && r.identifier.as_ref() == Some(stage_id))
        .context("Approval stage disappeared")?;
    if !matches!(stage.state.as_str(), "pending" | "inProgress") {
        return Ok(false);
    }
    if build.status == "inProgress" {
        return Ok(true);
    }
    if build.status != "notStarted" || !stage.resumed() {
        return Ok(false);
    }
    let approval = records
        .iter()
        .find(|r| r.id == approval_id)
        .context("Missing approval")?;
    Ok(approval.state == "inProgress"
        && records.iter().any(|r| {
            Some(&r.id) == approval.parent_id.as_ref()
                && r.kind == "Checkpoint"
                && r.state == "inProgress"
                && r.parent_id.as_ref() == Some(&stage.id)
        }))
}

#[derive(Deserialize)]
pub(crate) struct Timeline {
    pub(crate) records: Vec<Record>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Approval {
    pub(crate) id: String,
    pub(crate) status: String,
    pub(crate) permissions: Option<String>,
    #[serde(default)]
    pub(crate) steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Step {
    pub(crate) status: String,
    pub(crate) comment: Option<String>,
    pub(crate) permissions: Option<String>,
}

fn can_update(permissions: Option<&str>) -> bool {
    permissions.is_some_and(|s| {
        s.split(',')
            .any(|p| p.trim().eq_ignore_ascii_case("update"))
    })
}

impl Approval {
    pub(crate) fn actionable(&self) -> bool {
        self.status == "pending"
            && (can_update(self.permissions.as_deref())
                || self
                    .steps
                    .iter()
                    .any(|s| s.status == "pending" && can_update(s.permissions.as_deref())))
    }
}

pub(crate) fn approval_stages(
    records: &[Record],
    include_completed: bool,
) -> Result<BTreeMap<String, String>> {
    let mut by_id = BTreeMap::new();
    for record in records {
        ensure!(
            by_id.insert(record.id.as_str(), record).is_none(),
            "Duplicate timeline ID {}; refusing ambiguous approval mapping",
            record.id
        );
    }
    let mut approvals = BTreeMap::new();
    let mut stage_ids = HashSet::new();
    for stage in records.iter().filter(|r| r.kind == "Stage") {
        ensure!(
            stage_ids.insert(stage.stage_id()?),
            "Duplicate stage IDs in this build's timeline"
        );
    }
    for record in records.iter().filter(|r| {
        r.kind == "Checkpoint.Approval" && (include_completed || r.state != "completed")
    }) {
        let mut current = record;
        let mut visited = HashSet::new();
        let mut completed_parent = false;
        while current.kind != "Stage" {
            ensure!(visited.insert(&current.id), "Cycle in timeline parents");
            current = by_id
                .get(
                    current
                        .parent_id
                        .as_deref()
                        .context("Approval has no stage ancestor")?,
                )
                .context("Approval references missing timeline parent")?;
            completed_parent |= current.state == "completed";
        }
        let historical = records.iter().any(|stage| {
            stage.kind == "Stage"
                && stage.previous_attempts.iter().any(|previous| {
                    previous.record_id == current.id
                        && current
                            .attempt
                            .is_some_and(|attempt| attempt <= previous.attempt)
                })
        });
        if !historical && (include_completed || !completed_parent) {
            approvals.insert(record.id.clone(), current.stage_id()?.to_owned());
        }
    }
    Ok(approvals)
}
