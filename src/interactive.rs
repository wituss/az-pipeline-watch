use anyhow::{Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{IsTerminal, Write},
    sync::atomic::AtomicBool,
    time::Duration,
};

use crate::{
    azure::Api,
    controls::{Key, TerminalInput},
    display::{
        ApprovalCell, StageApprovals, StageRow, pipeline_info, render_frame, stage_sections,
        terminal_width,
    },
    loading::with_loading,
    model::{Build, Record, approval_stages, can_approve},
    retry::candidates,
};

struct StageChoice {
    id: String,
    row: StageRow,
    actionable_approvals: usize,
}

pub(crate) fn prompt_for_url() -> Result<String> {
    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "Interactive mode requires a terminal"
    );
    print!("Azure DevOps build URL: ");
    std::io::stdout().flush()?;
    let mut url = String::new();
    std::io::stdin().read_line(&mut url)?;
    let url = url.trim().to_owned();
    ensure!(!url.is_empty(), "A build URL is required");
    Ok(url)
}

fn stage_choices(api: &impl Api, build: &Build, records: &[Record]) -> Result<Vec<StageChoice>> {
    let mut actionable_by_stage = BTreeMap::<String, usize>::new();
    let mut approvals_by_stage = BTreeMap::<String, StageApprovals>::new();
    for (approval_id, stage_id) in approval_stages(records, false)? {
        let approval = api.approval(&approval_id)?;
        let actionable = approval.actionable() && can_approve(build, records, &approval_id)?;
        if actionable {
            *actionable_by_stage.entry(stage_id.clone()).or_default() += 1;
        }
        approvals_by_stage
            .entry(stage_id)
            .or_default()
            .record(ApprovalCell::new(&approval, Some(actionable)));
    }

    let mut stages: Vec<_> = records
        .iter()
        .filter(|record| record.kind == "Stage")
        .collect();
    stages.sort_by_key(|record| record.order);
    stages
        .into_iter()
        .map(|record| {
            let id = record.stage_id()?.to_owned();
            let mut row = StageRow::new(record)?;
            row.approvals = approvals_by_stage
                .remove(&id)
                .unwrap_or(StageApprovals::NoRecords { active_only: true });
            Ok(StageChoice {
                actionable_approvals: actionable_by_stage.get(&id).copied().unwrap_or_default(),
                id,
                row,
            })
        })
        .collect()
}

fn render_choices(
    build: &Build,
    stages: &[StageChoice],
    selected: &BTreeSet<String>,
    cursor: usize,
    output: &mut impl Write,
) -> Result<()> {
    let mut choices = Vec::new();
    for (index, stage) in stages.iter().enumerate() {
        let mut row = stage.row.clone();
        row.selection = Some((index == cursor, selected.contains(&stage.id)));
        choices.push(row);
    }
    let frame = stage_sections(
        "Select stages to approve\nUp/Down move  Space select  Enter continue  q/Esc/Ctrl-C cancel",
        &[("Pipeline info", &pipeline_info(build))],
        &choices,
        "",
        terminal_width(),
    );
    render_frame(output, &frame, true)?;
    Ok(())
}

pub(crate) fn select_stages(
    api: &impl Api,
    retry_enabled: bool,
) -> Result<Option<BTreeSet<String>>> {
    let (build, stages) = with_loading(|| {
        let build = api.build()?;
        let records = api.timeline()?;
        ensure!(
            matches!(build.status.as_str(), "inProgress" | "notStarted")
                || (retry_enabled
                    && !candidates(api, &build, &records, &AtomicBool::new(false))?.is_empty()),
            "Build {} is {}; no active run or authorized approval-timeout retry is available",
            build.id,
            build.status
        );
        let stages = stage_choices(api, &build, &records)?;
        ensure!(!stages.is_empty(), "Build timeline contains no stages");
        Ok((build, stages))
    })?;

    let terminal = TerminalInput::new(true)?;
    let mut selected = BTreeSet::new();
    let mut cursor = stages
        .iter()
        .position(|stage| stage.actionable_approvals > 0)
        .unwrap_or(0);
    'selection: loop {
        let width = terminal_width();
        render_choices(
            &build,
            &stages,
            &selected,
            cursor,
            &mut std::io::stdout().lock(),
        )?;
        let key = loop {
            if let Some(key) = terminal.read_key(Duration::from_millis(100))? {
                break key;
            }
            if terminal_width() != width {
                continue 'selection;
            }
        };
        match key {
            Key::Up => cursor = cursor.saturating_sub(1),
            Key::Down => cursor = (cursor + 1).min(stages.len() - 1),
            Key::Toggle => {
                let id = stages[cursor].id.clone();
                if !selected.remove(&id) {
                    selected.insert(id);
                }
            }
            Key::Confirm => {
                if !selected.is_empty() {
                    return Ok(Some(selected));
                }
            }
            Key::Cancel | Key::Escape | Key::Interrupt => {
                if terminal.confirm_exit()? {
                    return Ok(None);
                }
            }
            Key::Other(_) => {}
        }
    }
}

pub(crate) fn show_selection(selected: &BTreeSet<String>) -> Result<()> {
    println!("Selected stages for approval:");
    for stage in selected {
        println!("  {stage}");
    }
    Ok(())
}

pub(crate) fn confirm_selection(selected: &BTreeSet<String>) -> Result<bool> {
    show_selection(selected)?;
    confirm_approval(&mut std::io::stdin().lock(), &mut std::io::stdout().lock())
}

fn confirm_approval(input: &mut impl std::io::BufRead, output: &mut impl Write) -> Result<bool> {
    confirm_token(input, output, "approve", "submit these approvals")
}

pub(crate) fn confirm_retry(api: &impl Api, limit: u64) -> Result<bool> {
    let planned = with_loading(|| {
        let build = api.build()?;
        let records = api.timeline()?;
        candidates(api, &build, &records, &AtomicBool::new(false))
    })?;
    println!(
        "Retry ALL stages whose approvals time out, INCLUDING PRODUCTION.\n\
         This authorizes current and future approval-timeout retries in this session,\n\
         up to {limit} per stage, independently of the selected approval scope."
    );
    if planned.is_empty() {
        println!("No approval-timeout retries available yet.");
    }
    for candidate in planned {
        println!("  Retry candidate: {}", candidate.stage);
    }
    confirm_token(
        &mut std::io::stdin().lock(),
        &mut std::io::stdout().lock(),
        "retry",
        "authorize these retries (not approvals)",
    )
}

fn confirm_token(
    input: &mut impl std::io::BufRead,
    output: &mut impl Write,
    token: &str,
    action: &str,
) -> Result<bool> {
    loop {
        write!(
            output,
            "Type '{token}' to {action}, or anything else to cancel: "
        )?;
        output.flush()?;
        let mut response = String::new();
        if input.read_line(&mut response)? == 0 {
            return Ok(false);
        }
        if response.trim().eq_ignore_ascii_case(token) {
            return Ok(true);
        }
        loop {
            write!(output, "Are you sure you want to exit? [y/N]: ")?;
            output.flush()?;
            response.clear();
            if input.read_line(&mut response)? == 0 {
                return Ok(false);
            }
            match response.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => return Ok(false),
                "" | "n" | "no" => break,
                _ => writeln!(output, "Please answer yes or no.")?,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn approval_confirmation_requires_explicit_approval_token() {
        assert!(confirm_approval(&mut " approve \n".as_bytes(), &mut Vec::new()).unwrap());
        assert!(!confirm_approval(&mut "yes\nyes\n".as_bytes(), &mut Vec::new()).unwrap());
        assert!(!confirm_approval(&mut "".as_bytes(), &mut Vec::new()).unwrap());
        assert!(
            !confirm_token(
                &mut "approve\nyes\n".as_bytes(),
                &mut Vec::new(),
                "retry",
                "retry"
            )
            .unwrap()
        );
    }

    #[test]
    fn declining_exit_retries_approval_and_never_approves_from_yes_alone() {
        for input in [
            "wrong\nno\napprove\n",
            "\n\napprove\n",
            "no\ninvalid\nn\napprove\n",
        ] {
            assert!(confirm_approval(&mut input.as_bytes(), &mut Vec::new()).unwrap());
        }
        for input in ["no\nyes\n", "yes\ny\n", "", "no\n"] {
            assert!(!confirm_approval(&mut input.as_bytes(), &mut Vec::new()).unwrap());
        }
    }

    #[test]
    fn stage_choices_follow_timeline_and_only_mark_stages_with_approvals() {
        let records: Vec<Record> = serde_json::from_value(json!([
            {"id":"qa","identifier":"QA","name":"Quality","type":"Stage","state":"pending","order":2},
            {"id":"qa-check","parentId":"qa","name":"Check","type":"Checkpoint","state":"inProgress"},
            {"id":"qa-approval","parentId":"qa-check","name":"Approval","type":"Checkpoint.Approval","state":"inProgress"},
            {"id":"build","identifier":"Build","name":"Build","type":"Stage","state":"completed","order":1},
            {"id":"build-check","parentId":"build","name":"Check","type":"Checkpoint","state":"inProgress"},
            {"id":"build-approval","parentId":"build-check","name":"Approval","type":"Checkpoint.Approval","state":"inProgress"}
        ]))
        .unwrap();
        let build = serde_json::from_value(json!({"id":42,"status":"inProgress"})).unwrap();
        let choices = stage_choices(&FakeApi, &build, &records).unwrap();
        assert_eq!(choices[0].id, "Build");
        assert_eq!(choices[0].actionable_approvals, 0);
        assert_eq!(choices[1].id, "QA");
        assert_eq!(choices[1].actionable_approvals, 1);
    }

    #[test]
    fn compact_selector_labels_preserve_ids_and_remove_empty_header_line() {
        let records: Vec<Record> = serde_json::from_value(json!([
            {"id":"build","identifier":"Build","name":"Build","type":"Stage","state":"completed","order":1},
            {"id":"dev","identifier":"Dev","name":"Dev","type":"Stage","state":"completed","order":2,"attempt":1},
            {"id":"qa","identifier":"Stage_qa","name":"Deployment to QA","type":"Stage","state":"pending","order":3,"attempt":3}
        ])).unwrap();
        let build = serde_json::from_value(json!({"id":42,"status":"inProgress"})).unwrap();
        let choices = stage_choices(&FakeApi, &build, &records).unwrap();
        let mut output = Vec::new();
        render_choices(
            &build,
            &choices,
            &BTreeSet::from(["Stage_qa".into()]),
            2,
            &mut output,
        )
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("> [x] Stage_qa #3"));
        assert!(output.contains(" | Status"));
        assert!(output.contains(" | Name"));
        assert!(output.contains(" | Approvals"));
        assert!(output.contains("Deployment to QA"));
        assert!(output.contains("No active approval records"));
        assert!(!output.contains("#1"));
        assert!(!output.contains("(attempt"));
        assert!(output.contains("q/Esc/Ctrl-C cancel\n+-- Pipeline info "));
        assert_eq!(choices[2].id, "Stage_qa");
    }

    struct FakeApi;

    impl Api for FakeApi {
        fn build(&self) -> Result<crate::model::Build> {
            unreachable!()
        }

        fn timeline(&self) -> Result<Vec<Record>> {
            unreachable!()
        }

        fn approval(&self, id: &str) -> Result<crate::model::Approval> {
            Ok(crate::model::Approval {
                id: id.into(),
                status: "pending".into(),
                permissions: Some("view, update".into()),
                steps: Vec::new(),
            })
        }

        fn approve(&self, _id: &str, _comment: &str) -> Result<()> {
            unreachable!()
        }

        fn retry_stage(&self, _stage: &str) -> Result<()> {
            unreachable!()
        }
    }
}
