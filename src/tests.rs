use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::json;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::atomic::AtomicBool,
    time::{Duration, Instant, SystemTime},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    args::{Args, Target},
    azure::Api,
    controls::adjust_interval,
    display::{
        StageRow, WatchDisplay, format_duration, list_stages, pipeline_info, render_frame,
        section_with_width, sections_with_width, timer_line,
    },
    model::{Approval, Build, Record, Step, approval_stages},
    policy::Policy,
    watch::cycle,
};

fn compact(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_whitespace())
        .collect()
}

fn approval_text(frame: &str) -> String {
    compact(
        &frame
            .lines()
            .filter_map(|line| {
                line.strip_prefix("| ")?
                    .strip_suffix(" |")?
                    .split(" | ")
                    .nth(3)
            })
            .collect::<String>(),
    )
}

fn through(name: &str) -> Policy {
    Policy::Through(name.to_owned())
}

#[test]
fn approve_through_selects_pipeline_order_and_validates_target() {
    let selected = through("UAT").selected_stages(&records()).unwrap();
    assert_eq!(
        selected,
        BTreeSet::from(["Build".into(), "Dev".into(), "QA".into(), "UAT".into()])
    );
    assert!(through("Missing").selected_stages(&records()).is_err());
}

#[test]
fn selected_policy_only_approves_selected_stages_and_rejects_stale_selection() {
    let selected = BTreeSet::from(["QA".to_owned()]);
    assert_eq!(
        Policy::Selected(selected.clone())
            .selected_stages(&records())
            .unwrap(),
        selected
    );
    assert!(
        Policy::Selected(BTreeSet::from(["Removed".to_owned()]))
            .selected_stages(&records())
            .is_err()
    );
}

#[test]
fn cli_defaults_to_no_approvals_and_rejects_conflicting_flags() {
    let url = "https://dev.azure.com/org/project/_build/results?buildId=1";
    assert!(Args::try_parse_from(["watch"]).unwrap().url.is_none());
    let args = Args::try_parse_from(["watch", url]).unwrap();
    assert!(matches!(Policy::from_args(&args), Policy::None));
    assert!(!args.autoapprove);
    assert!(
        Args::try_parse_from(["watch", "--autoapprove"])
            .unwrap()
            .autoapprove
    );
    for conflicting in [
        vec!["watch", url, "--autoapprove"],
        vec!["watch", "--autoapprove", "--approve-all"],
        vec!["watch", "--autoapprove", "--approve-through", "UAT"],
        vec!["watch", "--autoapprove", "--list-stages"],
    ] {
        assert!(Args::try_parse_from(conflicting).is_err());
    }
    let through_args = Args::try_parse_from(["watch", url, "--approve-through", "UAT"]).unwrap();
    assert!(matches!(Policy::from_args(&through_args), Policy::Through(stage) if stage == "UAT"));
    assert!(
        Args::try_parse_from(["watch", url, "--approve-through", "UAT", "--approve-all"]).is_err()
    );
    assert!(Args::try_parse_from(["watch", url, "--pipeline-yaml", "file"]).is_err());
    assert!(Args::try_parse_from(["watch", url, "--interval", "0"]).is_err());
    assert!(
        Args::try_parse_from(["watch", url, "--list-stages"])
            .unwrap()
            .list_stages
    );
    assert!(Args::try_parse_from(["watch", url, "--list-stages", "--approve-all"]).is_err());
    assert!(
        Args::try_parse_from(["watch", url, "--list-stages", "--approve-through", "UAT",]).is_err()
    );
}

#[test]
fn pipeline_metadata_uses_azure_fields_and_handles_missing_metadata() {
    let build: Build = serde_json::from_value(json!({
        "id": 42, "status": "inProgress", "buildNumber": "20261104.1",
        "definition": {"name": "Deploy service"},
        "repository": {"name": "service"},
        "requestedFor": {"displayName": "Test Author"}
    }))
    .unwrap();
    assert_eq!(
        pipeline_info(&build),
        "Pipeline: Deploy service | Run: 20261104.1\nTitle: -\nRepository: service | Commit author: -\n"
    );
    let build = Fake::default().build().unwrap();
    assert_eq!(
        pipeline_info(&build),
        "Pipeline: - | Run: -\nTitle: -\nRepository: - | Commit author: -\n"
    );
}

#[test]
fn github_metadata_uses_trigger_title_repository_id_and_source_commit_author() {
    let mut build: Build = serde_json::from_value(json!({
        "id": 42, "status": "inProgress",
        "repository": {"id": "org/service", "type": "GitHub"},
        "requestedFor": {"displayName": "Build Service"},
        "triggerInfo": {"ci.message": "Merge feature\nExtra details"}
    }))
    .unwrap();
    build.source_change = Some(
        serde_json::from_value(json!({
            "id": "source-sha", "message": "Commit title",
            "author": {"displayName": "Commit Author"}
        }))
        .unwrap(),
    );
    let info = pipeline_info(&build);
    assert!(info.contains("Title: Merge feature\n"));
    assert!(info.contains("Repository: org/service | Commit author: Commit Author\n"));
    assert!(!info.contains("Requested for"));
    build.trigger_info.clear();
    assert!(pipeline_info(&build).contains("Title: Commit title\n"));
    build
        .trigger_info
        .insert("ci.triggerRepository".into(), "org/trigger".into());
    assert!(pipeline_info(&build).contains("Repository: org/trigger |"));
}

#[test]
fn terminal_refresh_clears_screen_but_logs_remain_plain_text() {
    let mut terminal = Vec::new();
    render_frame(&mut terminal, "pipeline status\n", true).unwrap();
    assert_eq!(&terminal, b"\x1b[2J\x1b[1;1Hpipeline status\n");

    let mut log = Vec::new();
    render_frame(&mut log, "pipeline status\n", false).unwrap();
    assert_eq!(&log, b"pipeline status\n");
}

#[test]
fn section_frames_wrap_long_lines_and_preserve_unicode_display_width() {
    let frame = section_with_width("Timers", "1234567890123456789012345\n🟣 test", 24);
    for line in frame.lines() {
        assert_eq!(unicode_width::UnicodeWidthStr::width(line), 24);
    }
    assert!(frame.starts_with("+-- Timers "));
    assert!(frame.contains("| 12345678901234567890 |\n| 12345"));
    assert!(frame.contains("| 🟣 test"));
}

#[test]
fn adaptive_frames_share_content_width_and_reflow_without_losing_source_data() {
    let sections = [
        ("Info", "Short"),
        ("Stages", "Stage_qa #3  pending  Deployment to QA"),
    ];
    let wide = sections_with_width("", &sections, 200);
    let width = wide.lines().next().unwrap().width();
    assert_eq!(width, sections[1].1.width() + 4);
    assert!(wide.lines().all(|line| line.width() == width));
    let narrow = sections_with_width("", &sections, 24);
    assert!(narrow.lines().all(|line| line.width() == 24));
    assert_eq!(sections_with_width("", &sections, 200), wide);
    assert!(wide.contains(sections[1].1));
    assert!(!narrow.contains(sections[1].1));
}

#[test]
fn adaptive_frames_wrap_long_titles_and_unicode_without_overflow_or_truncation() {
    let title = "ExtremelyLongPipelineSectionTitle";
    let body = "界e\u{301}🙂pipelinevalue";
    for width in [6, 12, 20] {
        let frame = section_with_width(title, body, width);
        assert!(frame.lines().all(|line| line.width() == width));
        let content: String = frame
            .lines()
            .filter_map(|line| {
                line.strip_prefix("| ")
                    .and_then(|line| line.strip_suffix(" |"))
                    .map(str::trim_end)
            })
            .collect();
        assert_eq!(content, format!("{title}{body}"));
    }
    for width in 0..6 {
        let frame = section_with_width(title, "value", width);
        assert!(frame.lines().all(|line| line.width() <= width.max(1)));
        assert_eq!(frame.lines().collect::<String>(), format!("{title}value"));
    }
    assert!(section_with_width("T", "界", 1).contains('界'));
}

#[test]
fn adaptive_selector_prefix_and_empty_sections_use_the_same_width_limit() {
    let prefix = "Long selector instructions";
    let sections = [("Info", ""), ("Stages", "")];
    let wide = sections_with_width(prefix, &sections, 200);
    assert!(wide.lines().all(|line| line.width() == prefix.width()));
    let narrow = sections_with_width(prefix, &sections, 10);
    assert!(narrow.lines().all(|line| line.width() <= 10));
    assert!(narrow.starts_with("Long selec\ntor instru\nctions\n"));
}

#[test]
fn compact_stage_rows_show_only_repeated_attempts_inline_in_monitor_and_listing() {
    for (attempt, result, expected_label, expected_status) in [
        (None, None, "Stage_qa", "pending"),
        (
            Some(1),
            Some("succeeded"),
            "Stage_qa",
            "completed/succeeded",
        ),
        (Some(3), None, "Stage_qa #3", "pending"),
    ] {
        let api = Fake {
            timeline: serde_json::from_value(json!([{
                "id":"qa", "identifier":"Stage_qa", "name":"Deployment to QA", "type":"Stage",
                "state":if result.is_some() {"completed"} else {"pending"},
                "result":result, "attempt":attempt, "order":1
            }]))
            .unwrap(),
            ..Fake::default()
        };
        let (_, display) = cycle(
            &api,
            &Policy::None,
            false,
            None,
            false,
            Instant::now(),
            &mut HashSet::new(),
            "test",
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(display.notes.is_empty());
        assert_eq!(display.stages[0].label, expected_label);
        assert_eq!(display.stages[0].status, expected_status);
        let frame = display.frame_with_width(80);
        assert!(frame.contains(expected_label));
        assert!(frame.contains(expected_status));
        assert!(frame.contains("Deployment to QA"));
        assert!(frame.contains("Not loaded"));
        let mut listing = Vec::new();
        list_stages(&api, &mut listing).unwrap();
        let listing = String::from_utf8(listing).unwrap();
        assert!(listing.contains(expected_label));
        assert!(listing.contains(expected_status));
        assert!(listing.contains("Deployment to QA"));
        assert!(!listing.contains("Attempt:"));
        assert!(api.writes.borrow().is_empty());
    }
}

#[test]
fn controls_and_exit_messages_do_not_add_empty_framed_rows() {
    for (escape_pending, exit_pending, stopping, message) in [
        (true, false, false, "Press Esc again"),
        (false, true, false, "Are you sure you want to exit?"),
        (false, false, true, "Stopping monitoring; waiting"),
    ] {
        let frame = WatchDisplay {
            info: "Pipeline: example".into(),
            stages: vec![
                StageRow::new(
                    &serde_json::from_value(json!({
                        "id":"qa", "identifier":"Stage_qa", "name":"Deployment to QA",
                        "type":"Stage", "state":"pending", "attempt":3
                    }))
                    .unwrap(),
                )
                .unwrap(),
            ],
            notes: String::new(),
            timers: "Watcher: 00:00:01 | Next refresh: 30s | Pipeline: 00:01:00".into(),
            controls_interval: Some(30),
            escape_pending,
            exit_pending,
            stopping,
        }
        .frame();
        assert!(frame.contains(message));
        assert_eq!(frame.matches("+-- ").count(), 3);
        assert!(!frame.lines().any(|line| {
            line.strip_prefix('|')
                .and_then(|line| line.strip_suffix('|'))
                .is_some_and(|body| body.trim().is_empty())
        }));
    }
}

#[test]
fn timers_show_now_while_refreshing() {
    let build = Fake::default().build().unwrap();
    assert!(
        timer_line(
            &build,
            Duration::from_secs(2),
            Some(Duration::ZERO),
            SystemTime::now(),
        )
        .unwrap()
        .contains("Watcher: 00:00:02 | Next refresh: now")
    );
}

#[test]
fn timers_use_build_timestamps_and_keep_completed_duration_fixed() {
    let start: SystemTime = "2026-11-04T08:00:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap()
        .into();
    let mut build: Build = serde_json::from_value(json!({
        "id": 42, "status": "inProgress",
        "startTime": "2026-11-04T09:00:00.5000000+01:00"
    }))
    .unwrap();
    let now = start + Duration::from_secs(3662);
    assert_eq!(
        timer_line(
            &build,
            Duration::from_secs(62),
            Some(Duration::from_millis(2100)),
            now
        )
        .unwrap(),
        "Watcher: 00:01:02 | Next refresh: 3s | Pipeline: 01:01:01"
    );
    build.status = "completed".into();
    build.finish_time = Some("2026-11-04T08:01:00.500Z".parse().unwrap());
    for now in [now, now + Duration::from_secs(600)] {
        assert_eq!(
            timer_line(
                &build,
                Duration::from_secs(90),
                Some(Duration::from_secs(30)),
                now
            )
            .unwrap(),
            "Watcher: 00:01:30 | Next refresh: - | Pipeline: 00:01:00"
        );
    }
    assert_eq!(format_duration(Duration::from_secs(90061)), "25:01:01");
}

#[test]
fn timers_handle_missing_timestamps_and_reject_invalid_ones() {
    let mut build: Build =
        serde_json::from_value(json!({"id": 42, "status": "notStarted"})).unwrap();
    assert_eq!(
        timer_line(&build, Duration::ZERO, None, SystemTime::now()).unwrap(),
        "Watcher: 00:00:00 | Next refresh: - | Pipeline: -"
    );
    build.status = "completed".into();
    build.start_time = Some("2026-11-04T08:00:00Z".parse().unwrap());
    assert_eq!(build.duration_at(SystemTime::now()).unwrap(), None);
    build.finish_time = Some("2026-11-04T07:59:59Z".parse().unwrap());
    assert!(build.duration_at(SystemTime::now()).is_err());
    assert!(
        serde_json::from_value::<Build>(json!({
            "id": 42, "status": "inProgress", "startTime": "invalid"
        }))
        .is_err()
    );
}

#[test]
fn keyboard_changes_refresh_interval_in_five_second_steps() {
    assert_eq!(adjust_interval(30, b'+'), Some(25));
    assert_eq!(adjust_interval(30, b'='), Some(25));
    assert_eq!(adjust_interval(30, b'-'), Some(35));
    assert_eq!(adjust_interval(3, b'+'), Some(1));
    assert_eq!(adjust_interval(3600, b'-'), Some(3600));
    assert_eq!(adjust_interval(30, b'r'), None);
}

#[test]
fn target_requires_one_build_and_decodes_project() {
    let target = Target::parse(
        "https://dev.azure.com/org/Project%20One/_build/results?buildId=42&view=results",
    )
    .unwrap();
    assert_eq!(target.project, "Project One");
    assert_eq!(target.build_id, 42);
    for url in [
        "http://dev.azure.com/org/p/_build/results?buildId=1",
        "https://evil.test/org/p/_build/results?buildId=1",
        "https://dev.azure.com/org/p/_build/results?buildId=1&buildId=2",
        "https://dev.azure.com/org/p/_build/results?buildId=0",
    ] {
        assert!(Target::parse(url).is_err());
    }
}

fn records() -> Vec<Record> {
    let mut records = Vec::new();
    for (order, name) in ["Build", "Dev", "QA", "UAT", "PRD", "Scan"]
        .iter()
        .enumerate()
    {
        records.push(json!({
            "id": name, "identifier": name, "name": name, "type": "Stage",
            "state": "pending", "order": order
        }));
        records.push(json!({
            "id": format!("{name}-checkpoint"), "parentId": name, "name": "Checkpoint",
            "type": "Checkpoint", "state": "inProgress"
        }));
        records.push(json!({
            "id": format!("{name}-approval"), "parentId": format!("{name}-checkpoint"),
            "name": "Checkpoint.Approval", "type": "Checkpoint.Approval", "state": "inProgress"
        }));
    }
    serde_json::from_value(json!(records)).unwrap()
}

struct Fake {
    writes: RefCell<BTreeMap<String, String>>,
    permission: &'static str,
    completed: bool,
    verify: bool,
    timeline: Vec<Record>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            writes: RefCell::new(BTreeMap::new()),
            permission: "view, update",
            completed: false,
            verify: true,
            timeline: records(),
        }
    }
}

impl Api for Fake {
    fn build(&self) -> Result<Build> {
        Ok(Build {
            id: 42,
            status: if self.completed {
                "completed"
            } else {
                "inProgress"
            }
            .into(),
            result: self.completed.then(|| "succeeded".into()),
            start_time: None,
            finish_time: None,
            build_number: None,
            definition: None,
            repository: None,
            source_version: None,
            trigger_info: BTreeMap::new(),
            source_change: None,
        })
    }

    fn timeline(&self) -> Result<Vec<Record>> {
        Ok(self.timeline.clone())
    }

    fn approval(&self, id: &str) -> Result<Approval> {
        let comment = self
            .writes
            .borrow()
            .get(id)
            .cloned()
            .filter(|_| self.verify);
        Ok(Approval {
            id: id.into(),
            status: "pending".into(),
            permissions: Some(self.permission.into()),
            steps: comment
                .into_iter()
                .map(|comment| Step {
                    status: "approved".into(),
                    comment: Some(comment),
                    permissions: None,
                })
                .collect(),
        })
    }

    fn approve(&self, id: &str, comment: &str) -> Result<()> {
        ensure!(
            !self.writes.borrow().contains_key(id),
            "Duplicate approval submission"
        );
        self.writes.borrow_mut().insert(id.into(), comment.into());
        Ok(())
    }

    fn retry_stage(&self, _stage: &str) -> Result<()> {
        anyhow::bail!("Unexpected retry")
    }
}

fn tick(
    api: &Fake,
    policy: &Policy,
    dry_run: bool,
    submitted: &mut HashSet<String>,
) -> Result<Build> {
    cycle(
        api,
        policy,
        dry_run,
        Some(30),
        false,
        Instant::now(),
        submitted,
        "test",
        &AtomicBool::new(false),
    )
    .map(|(build, _)| build)
}

#[test]
fn default_dry_run_no_permission_and_completed_build_never_write() {
    for (policy, dry_run, permission, completed) in [
        (Policy::None, false, "view, update", false),
        (Policy::All, true, "view, update", false),
        (Policy::All, false, "view", false),
        (Policy::All, false, "view, update", true),
    ] {
        let api = Fake {
            permission,
            completed,
            ..Fake::default()
        };
        tick(&api, &policy, dry_run, &mut HashSet::new()).unwrap();
        assert!(api.writes.borrow().is_empty());
    }
}

#[test]
fn through_writes_stages_in_order_and_verifies_vote_without_repeating() {
    let api = Fake::default();
    let mut submitted = HashSet::new();
    tick(&api, &through("UAT"), false, &mut submitted).unwrap();
    tick(&api, &through("UAT"), false, &mut submitted).unwrap();
    let keys: Vec<_> = api.writes.borrow().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "Build-approval",
            "Dev-approval",
            "QA-approval",
            "UAT-approval"
        ]
    );
    assert_eq!(submitted.len(), 4);
}

#[test]
fn selected_policy_writes_only_selected_stage_approvals() {
    let api = Fake::default();
    let mut submitted = HashSet::new();
    tick(
        &api,
        &Policy::Selected(BTreeSet::from(["QA".to_owned()])),
        false,
        &mut submitted,
    )
    .unwrap();
    assert_eq!(
        api.writes.borrow().keys().cloned().collect::<Vec<_>>(),
        ["QA-approval"]
    );
}

#[test]
fn all_can_include_production_but_stopping_prevents_writes() {
    let api = Fake::default();
    tick(&api, &Policy::All, false, &mut HashSet::new()).unwrap();
    assert_eq!(api.writes.borrow().len(), 6);
    let api = Fake::default();
    cycle(
        &api,
        &Policy::All,
        false,
        Some(30),
        false,
        Instant::now(),
        &mut HashSet::new(),
        "test",
        &AtomicBool::new(true),
    )
    .unwrap();
    assert!(api.writes.borrow().is_empty());
}

#[test]
fn missing_target_and_broken_parent_chain_fail_before_writing() {
    let mut api = Fake::default();
    assert!(tick(&api, &through("Missing"), false, &mut HashSet::new()).is_err());
    assert!(api.writes.borrow().is_empty());
    api.timeline.retain(|r| r.id != "Scan");
    assert!(tick(&api, &through("UAT"), false, &mut HashSet::new()).is_err());
    assert!(api.writes.borrow().is_empty());
    let mut api = Fake::default();
    api.timeline
        .iter_mut()
        .find(|r| r.id == "QA-checkpoint")
        .unwrap()
        .parent_id = Some("missing".into());
    assert!(tick(&api, &Policy::All, false, &mut HashSet::new()).is_err());
    assert!(api.writes.borrow().is_empty());
}

#[test]
fn unconfirmed_write_is_an_error_not_a_retry() {
    let api = Fake {
        verify: false,
        ..Fake::default()
    };
    let mut submitted = HashSet::new();
    let error = tick(&api, &Policy::All, false, &mut submitted).unwrap_err();
    assert!(error.to_string().contains("not confirmed"));
    assert_eq!(api.writes.borrow().len(), 1);
    assert!(submitted.is_empty());
}

#[test]
fn listing_includes_completed_approvals_and_never_writes() {
    let mut api = Fake::default();
    for record in &mut api.timeline {
        if record.id.starts_with("QA") {
            record.state = "completed".into();
        }
    }
    api.timeline.retain(|r| r.id != "PRD-approval");
    let mut output = Vec::new();
    list_stages(&api, &mut output).unwrap();
    let output = String::from_utf8(output).unwrap();
    assert_eq!(output.matches("+-- Stages & approvals ").count(), 1);
    let approvals = approval_text(&output);
    assert_eq!(approvals.matches("ApprovalQA-approval:").count(), 1);
    assert!(approvals.contains(&compact(
        "Approval QA-approval: pending; can approve now: no"
    )));
    assert!(approvals.contains(&compact(
        "Approval UAT-approval: pending; can approve now: yes"
    )));
    assert!(output.contains("No approval records yet"));
    assert!(api.writes.borrow().is_empty());
    assert!(
        !approval_stages(&api.timeline, false)
            .unwrap()
            .contains_key("QA-approval")
    );
}

#[test]
fn listing_reports_no_action_on_finished_build() {
    let api = Fake {
        completed: true,
        ..Fake::default()
    };
    let mut output = Vec::new();
    list_stages(&api, &mut output).unwrap();
    let output = String::from_utf8(output).unwrap();
    assert!(approval_text(&output).contains(&compact(
        "Approval PRD-approval: pending; can approve now: no"
    )));
    assert!(!output.contains("can approve now: yes"));
    assert!(api.writes.borrow().is_empty());
}

struct RetryFake {
    records: RefCell<Vec<Record>>,
    status: RefCell<String>,
    approvals: RefCell<BTreeMap<String, String>>,
    retries: RefCell<Vec<String>>,
    votes: RefCell<Vec<String>>,
    fail_write: bool,
    confirm: bool,
    delay_reads: std::cell::Cell<u64>,
    cascade: bool,
}

impl RetryFake {
    fn new() -> Self {
        let mut values = Vec::new();
        let mut approvals = BTreeMap::new();
        for (order, stage) in ["QA", "UAT", "PRD"].iter().enumerate() {
            values.extend([
                json!({"id":stage,"identifier":stage,"name":stage,"type":"Stage",
                    "state":"completed","result":"skipped","attempt":1,"order":order}),
                json!({"id":format!("{stage}-check"),"parentId":stage,"name":"Checkpoint",
                    "type":"Checkpoint","state":"completed","result":"skipped","attempt":1}),
                json!({"id":format!("{stage}-old"),"parentId":format!("{stage}-check"),
                    "name":"Approval","type":"Checkpoint.Approval","state":"completed","attempt":1})
            ]);
            approvals.insert(format!("{stage}-old"), "timedOut".into());
        }
        Self {
            records: RefCell::new(serde_json::from_value(json!(values)).unwrap()),
            status: RefCell::new("completed".into()),
            approvals: RefCell::new(approvals),
            retries: RefCell::new(Vec::new()),
            votes: RefCell::new(Vec::new()),
            fail_write: false,
            confirm: true,
            delay_reads: std::cell::Cell::new(0),
            cascade: false,
        }
    }

    fn resume(&self, stage: &str) {
        let mut records = self.records.borrow_mut();
        for record in records.iter_mut().filter(|r| {
            r.identifier.as_deref() == Some(stage)
                || r.parent_id.as_deref() == Some(stage)
                || r.id.starts_with(&format!("{stage}-"))
        }) {
            record.state = if record.kind == "Stage" {
                "pending"
            } else {
                "inProgress"
            }
            .into();
            record.result = None;
            if record.kind == "Stage" {
                record.attempt = Some(record.attempt.unwrap() + 1);
            } else if record.kind == "Checkpoint.Approval" {
                record.id = format!("{stage}-new");
                self.approvals
                    .borrow_mut()
                    .insert(record.id.clone(), "pending".into());
            }
        }
        *self.status.borrow_mut() = "notStarted".into();
    }

    fn process(
        &self,
        state: &mut crate::retry::RetryState,
        dry_run: bool,
    ) -> Result<crate::retry::RetryReport> {
        state.process(
            self,
            1,
            dry_run,
            Duration::from_secs(1),
            &AtomicBool::new(false),
        )
    }
}

impl Api for RetryFake {
    fn build(&self) -> Result<Build> {
        Ok(serde_json::from_value(json!({
            "id":42,"status":*self.status.borrow(),
            "result":if self.status.borrow().as_str() == "completed" {Some("succeeded")} else {None}
        }))?)
    }

    fn timeline(&self) -> Result<Vec<Record>> {
        let delay = self.delay_reads.get();
        if delay > 0 && !self.retries.borrow().is_empty() {
            self.delay_reads.set(delay - 1);
            if delay == 1 {
                self.resume(self.retries.borrow().last().unwrap());
            }
        }
        Ok(self.records.borrow().clone())
    }

    fn approval(&self, id: &str) -> Result<Approval> {
        Ok(serde_json::from_value(json!({
            "id":id,"status":self.approvals.borrow().get(id).context("Unknown approval")?,
            "permissions":"view, update"
        }))?)
    }

    fn approve(&self, id: &str, _comment: &str) -> Result<()> {
        self.votes.borrow_mut().push(id.into());
        self.approvals
            .borrow_mut()
            .insert(id.into(), "approved".into());
        Ok(())
    }

    fn retry_stage(&self, stage: &str) -> Result<()> {
        self.retries.borrow_mut().push(stage.into());
        ensure!(!self.fail_write, "simulated uncertain retry write");
        if self.confirm && self.delay_reads.get() == 0 {
            self.resume(stage);
            if self.cascade {
                for other in ["QA", "UAT", "PRD"] {
                    if other != stage {
                        self.resume(other);
                    }
                }
            }
        }
        Ok(())
    }
}

#[test]
fn retry_flags_require_explicit_scope_and_positive_limit() {
    for flags in [
        vec!["watch", "--max-stage-retries", "2"],
        vec![
            "watch",
            "--retry-approval-timeouts",
            "--max-stage-retries",
            "0",
        ],
        vec!["watch", "--retry-approval-timeouts", "--list-stages"],
    ] {
        assert!(Args::try_parse_from(flags).is_err());
    }
    let args = Args::try_parse_from([
        "watch",
        "--retry-approval-timeouts",
        "--max-stage-retries",
        "2",
    ])
    .unwrap();
    assert!(matches!(Policy::from_args(&args), Policy::None));
    assert_eq!(args.max_stage_retries, Some(2));
    assert!(
        !Args::try_parse_from(["watch"])
            .unwrap()
            .retry_approval_timeouts
    );
}

#[test]
fn resumed_not_started_build_can_approve_only_selected_current_approval() {
    let api = RetryFake::new();
    api.resume("QA");
    let mut submitted = HashSet::new();
    cycle(
        &api,
        &Policy::Selected(BTreeSet::from(["QA".into()])),
        false,
        None,
        false,
        Instant::now(),
        &mut submitted,
        "test",
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(*api.votes.borrow(), ["QA-new"]);
    assert!(api.retries.borrow().is_empty());
    let mut output = Vec::new();
    api.approvals
        .borrow_mut()
        .insert("QA-new".into(), "pending".into());
    list_stages(&api, &mut output).unwrap();
    assert!(
        approval_text(&String::from_utf8(output).unwrap())
            .contains(&compact("Approval QA-new: pending; can approve now: yes"))
    );
    api.records
        .borrow_mut()
        .iter_mut()
        .find(|r| r.id == "QA")
        .unwrap()
        .attempt = Some(1);
    assert!(
        !crate::model::can_approve(&api.build().unwrap(), &api.timeline().unwrap(), "QA-new")
            .unwrap()
    );
}

#[test]
fn successful_build_with_timed_out_approvals_retries_in_order_without_approving() {
    let api = RetryFake::new();
    let mut state = crate::retry::RetryState::default();
    let report = api.process(&mut state, false).unwrap();
    assert_eq!(*api.retries.borrow(), ["QA", "UAT", "PRD"]);
    assert!(report.output.contains("Confirmed new attempt for QA"));
    assert!(api.votes.borrow().is_empty());
    api.process(&mut state, false).unwrap();
    assert_eq!(api.retries.borrow().len(), 3);
    cycle(
        &api,
        &through("QA"),
        false,
        None,
        false,
        Instant::now(),
        &mut HashSet::new(),
        "test",
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(*api.votes.borrow(), ["QA-new"]);
}

#[test]
fn retry_dry_run_and_stopping_never_write() {
    let api = RetryFake::new();
    let report = api
        .process(&mut crate::retry::RetryState::default(), true)
        .unwrap();
    assert!(report.output.contains("DRY RUN: would retry PRD"));
    assert!(api.retries.borrow().is_empty());
    crate::retry::RetryState::default()
        .process(&api, 1, false, Duration::ZERO, &AtomicBool::new(true))
        .unwrap();
    assert!(api.retries.borrow().is_empty());
}

#[test]
fn retries_revalidate_downstream_after_cascading_resume() {
    let api = RetryFake {
        cascade: true,
        ..RetryFake::new()
    };
    api.process(&mut crate::retry::RetryState::default(), false)
        .unwrap();
    assert_eq!(*api.retries.borrow(), ["QA"]);
}

#[test]
fn retry_waits_for_new_attempt_and_never_repeats_uncertain_writes() {
    let api = RetryFake::new();
    api.delay_reads.set(2);
    api.process(&mut crate::retry::RetryState::default(), false)
        .unwrap();
    assert_eq!(api.retries.borrow().len(), 3);
    for fail_write in [true, false] {
        let api = RetryFake {
            fail_write,
            confirm: false,
            ..RetryFake::new()
        };
        let mut state = crate::retry::RetryState::default();
        assert!(
            state
                .process(&api, 1, false, Duration::ZERO, &AtomicBool::new(false))
                .is_err()
        );
        assert!(api.process(&mut state, false).is_err());
        assert_eq!(*api.retries.borrow(), ["QA"]);
    }
}

#[test]
fn retry_limit_stops_repeated_timeouts_even_when_build_succeeded() {
    let api = RetryFake::new();
    let mut state = crate::retry::RetryState::default();
    api.process(&mut state, false).unwrap();
    *api.status.borrow_mut() = "completed".into();
    for record in api.records.borrow_mut().iter_mut() {
        record.state = "completed".into();
        record.result = Some("skipped".into());
    }
    for status in api.approvals.borrow_mut().values_mut() {
        *status = "timedOut".into();
    }
    assert!(
        api.process(&mut state, false)
            .unwrap_err()
            .to_string()
            .contains("limit")
    );
    state
        .process(
            &api,
            2,
            false,
            Duration::from_secs(1),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(api.retries.borrow().len(), 6);
}

#[test]
fn only_own_timeout_qualifies_and_failed_tasks_block_retry() {
    let api = RetryFake::new();
    api.approvals
        .borrow_mut()
        .insert("QA-old".into(), "rejected".into());
    api.approvals
        .borrow_mut()
        .insert("UAT-old".into(), "canceled".into());
    api.records.borrow_mut().push(serde_json::from_value(json!({
        "id":"task","parentId":"PRD","name":"Failed deployment","type":"Task","state":"completed","result":"failed"
    })).unwrap());
    assert!(
        crate::retry::candidates(
            &api,
            &api.build().unwrap(),
            &api.timeline().unwrap(),
            &AtomicBool::new(false)
        )
        .unwrap()
        .is_empty()
    );
    api.records.borrow_mut().retain(|r| r.id != "task");
    api.records
        .borrow_mut()
        .iter_mut()
        .find(|r| r.id == "PRD")
        .unwrap()
        .attempt = None;
    assert!(
        api.process(&mut crate::retry::RetryState::default(), false)
            .is_err()
    );
    assert!(api.retries.borrow().is_empty());
}

struct RacingApi {
    inner: RetryFake,
    reads: std::cell::Cell<u64>,
}

impl Api for RacingApi {
    fn build(&self) -> Result<Build> {
        self.inner.build()
    }

    fn timeline(&self) -> Result<Vec<Record>> {
        self.reads.set(self.reads.get() + 1);
        if self.reads.get() == 2 {
            self.inner.resume("QA");
        }
        self.inner.timeline()
    }

    fn approval(&self, id: &str) -> Result<Approval> {
        self.inner.approval(id)
    }

    fn approve(&self, id: &str, comment: &str) -> Result<()> {
        self.inner.approve(id, comment)
    }

    fn retry_stage(&self, stage: &str) -> Result<()> {
        self.inner.retry_stage(stage)
    }
}

#[test]
fn concurrent_resume_prevents_stale_retry_and_approval_writes() {
    let api = RacingApi {
        inner: RetryFake::new(),
        reads: std::cell::Cell::new(0),
    };
    crate::retry::RetryState::default()
        .process(
            &api,
            1,
            false,
            Duration::from_secs(1),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(*api.inner.retries.borrow(), ["UAT", "PRD"]);

    let api = RacingApi {
        inner: RetryFake::new(),
        reads: std::cell::Cell::new(0),
    };
    api.inner.resume("QA");
    cycle(
        &api,
        &through("QA"),
        false,
        None,
        false,
        Instant::now(),
        &mut HashSet::new(),
        "test",
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(api.inner.votes.borrow().is_empty());
}

#[test]
fn completed_checkpoint_and_cancelling_build_cannot_authorize_approval() {
    let api = RetryFake::new();
    api.resume("QA");
    for status in ["cancelling", "completed", "postponed"] {
        *api.status.borrow_mut() = status.into();
        assert!(
            !crate::model::can_approve(&api.build().unwrap(), &api.timeline().unwrap(), "QA-new")
                .unwrap()
        );
    }
    *api.status.borrow_mut() = "inProgress".into();
    api.records
        .borrow_mut()
        .iter_mut()
        .find(|r| r.id == "QA-check")
        .unwrap()
        .state = "completed".into();
    assert!(
        !crate::model::can_approve(&api.build().unwrap(), &api.timeline().unwrap(), "QA-new")
            .unwrap()
    );
}

#[test]
fn mixed_rejected_and_timed_out_approvals_do_not_retry() {
    let api = RetryFake::new();
    api.records.borrow_mut().push(
        serde_json::from_value(json!({
            "id":"QA-rejected","parentId":"QA-check","name":"Approval","type":"Checkpoint.Approval",
            "state":"completed"
        }))
        .unwrap(),
    );
    api.approvals
        .borrow_mut()
        .insert("QA-rejected".into(), "rejected".into());
    api.process(&mut crate::retry::RetryState::default(), false)
        .unwrap();
    assert_eq!(*api.retries.borrow(), ["UAT", "PRD"]);
}

#[test]
fn active_scan_requires_another_cycle_before_finishing_a_later_completed_snapshot() {
    let api = RetryFake::new();
    for stage in ["QA", "UAT", "PRD"] {
        api.resume(stage);
    }
    let report = api
        .process(&mut crate::retry::RetryState::default(), false)
        .unwrap();
    assert!(report.keep_monitoring);
    assert!(api.retries.borrow().is_empty());
}
