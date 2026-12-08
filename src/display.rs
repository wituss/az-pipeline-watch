use anyhow::Result;
use crossterm::{
    cursor::MoveTo,
    queue,
    terminal::{Clear, ClearType, is_raw_mode_enabled},
};
use std::{
    io::{IsTerminal, Write},
    time::{Duration, SystemTime},
};

use crate::{
    azure::Api,
    model::{Approval, Build, Record, approval_stages, can_approve},
};
use unicode_width::UnicodeWidthStr;

pub(crate) struct WatchDisplay {
    pub(crate) info: String,
    pub(crate) stages: Vec<StageRow>,
    pub(crate) notes: String,
    pub(crate) timers: String,
    pub(crate) controls_interval: Option<u64>,
    pub(crate) escape_pending: bool,
    pub(crate) exit_pending: bool,
    pub(crate) stopping: bool,
}

impl WatchDisplay {
    pub(crate) fn frame(&self) -> String {
        self.frame_with_width(terminal_width())
    }

    pub(crate) fn frame_with_width(&self, width: usize) -> String {
        let mut timers = Vec::new();
        if !self.timers.is_empty() {
            timers.push(self.timers.clone());
        }
        if let Some(interval) = self.controls_interval {
            timers.push(format!(
                "Refresh interval: {interval}s | r refresh, + faster, - slower, Esc twice / Ctrl-C exit"
            ));
        }
        if self.escape_pending {
            timers.push(
                "Press Esc again within one second to exit; Ctrl-C exits immediately.".into(),
            );
        }
        if self.exit_pending {
            timers.push("Are you sure you want to exit? [y/N]:".into());
        }
        if self.stopping {
            timers.push("Stopping monitoring; waiting for the current Azure operation and any approval or retry verification.".into());
        }
        stage_sections(
            "",
            &[
                ("Pipeline info", &self.info),
                ("Timers", &timers.join("\n")),
            ],
            &self.stages,
            &self.notes,
            width,
        )
    }

    pub(crate) fn render(&self, refresh_screen: bool) -> Result<()> {
        render_frame(&mut std::io::stdout().lock(), &self.frame(), refresh_screen)
    }
}

pub(crate) fn stage_label(id: &str, attempt: Option<u64>) -> String {
    match attempt.filter(|attempt| *attempt > 1) {
        Some(attempt) => format!("{id} #{attempt}"),
        None => id.to_owned(),
    }
}

#[derive(Clone)]
pub(crate) struct ApprovalCell {
    pub(crate) id: String,
    pub(crate) status: String,
    pub(crate) can_approve: Option<bool>,
}

impl ApprovalCell {
    pub(crate) fn new(approval: &Approval, can_approve: Option<bool>) -> Self {
        Self {
            id: approval.id.clone(),
            status: approval.status.clone(),
            can_approve,
        }
    }

    fn text(&self) -> String {
        let mut text = format!("Approval {}: {}", self.id, self.status);
        if let Some(can_approve) = self.can_approve {
            text.push_str(if can_approve {
                "; can approve now: yes"
            } else {
                "; can approve now: no"
            });
        }
        text
    }
}

#[derive(Clone, Default)]
pub(crate) enum StageApprovals {
    #[default]
    NotLoaded,
    NoRecords {
        active_only: bool,
    },
    Known(Vec<ApprovalCell>),
}

impl StageApprovals {
    pub(crate) fn record(&mut self, approval: ApprovalCell) {
        match self {
            Self::Known(approvals) => {
                if let Some(cell) = approvals.iter_mut().find(|cell| cell.id == approval.id) {
                    *cell = approval;
                } else {
                    approvals.push(approval);
                }
            }
            _ => *self = Self::Known(vec![approval]),
        }
    }

    fn text(&self) -> String {
        match self {
            Self::NotLoaded => "Not loaded".into(),
            Self::NoRecords { active_only: true } => {
                "No active approval records (other checks may apply).".into()
            }
            Self::NoRecords { active_only: false } => {
                "No approval records yet (this does not mean approval is not required).".into()
            }
            Self::Known(approvals) => approvals
                .iter()
                .map(ApprovalCell::text)
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

#[derive(Clone)]
pub(crate) struct StageRow {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) status: String,
    pub(crate) name: String,
    pub(crate) approvals: StageApprovals,
    pub(crate) selection: Option<(bool, bool)>,
}

impl StageRow {
    pub(crate) fn new(stage: &Record) -> Result<Self> {
        let id = stage.stage_id()?.to_owned();
        Ok(Self {
            label: stage_label(&id, stage.attempt),
            id,
            status: match stage.result.as_deref() {
                Some(result) => format!("{}/{result}", stage.state),
                None => stage.state.clone(),
            },
            name: stage.name.clone(),
            approvals: StageApprovals::NotLoaded,
            selection: None,
        })
    }

    fn cells(&self) -> [String; 4] {
        let label = match self.selection {
            Some((cursor, selected)) => format!(
                "{} [{}] {}",
                if cursor { ">" } else { " " },
                if selected { "x" } else { " " },
                self.label
            ),
            None => self.label.clone(),
        };
        [
            label,
            self.status.clone(),
            self.name.clone(),
            self.approvals.text(),
        ]
    }
}

pub(crate) fn list_stages(api: &impl Api, output: &mut impl Write) -> Result<()> {
    let build = api.build()?;
    let records = api.timeline()?;
    let approvals = approval_stages(&records, true)?;
    let mut info = format!(
        "Build {}: {} / {} (read-only)",
        build.id,
        build.status,
        build.result.as_deref().unwrap_or("-")
    );
    info.push('\n');
    info.push_str(&pipeline_info(&build));
    let mut rows = Vec::new();
    let mut stages: Vec<_> = records.iter().filter(|r| r.kind == "Stage").collect();
    stages.sort_by_key(|r| r.order);
    for stage in stages {
        let name = stage.stage_id()?;
        let mut row = StageRow::new(stage)?;
        row.approvals = StageApprovals::NoRecords { active_only: false };
        for (id, _) in approvals.iter().filter(|(_, owner)| owner.as_str() == name) {
            let approval = api.approval(id)?;
            row.approvals.record(ApprovalCell::new(
                &approval,
                Some(can_approve(&build, &records, id)? && approval.actionable()),
            ));
        }
        rows.push(row);
    }
    write!(
        output,
        "{}",
        stage_sections("", &[("Pipeline info", &info)], &rows, "", terminal_width(),)
    )?;
    Ok(())
}

pub(crate) fn render_frame(
    output: &mut impl Write,
    frame: &str,
    refresh_screen: bool,
) -> Result<()> {
    if refresh_screen {
        queue!(output, Clear(ClearType::All), MoveTo(0, 0))?;
    }
    if is_raw_mode_enabled()? {
        output.write_all(frame.replace('\n', "\r\n").as_bytes())?;
    } else {
        output.write_all(frame.as_bytes())?;
    }
    output.flush()?;
    Ok(())
}

pub(crate) fn pipeline_info(build: &Build) -> String {
    let title = build
        .definition
        .as_ref()
        .and_then(|value| value.name.as_deref());
    let repository = build
        .trigger_info
        .get("ci.triggerRepository")
        .map(String::as_str)
        .or_else(|| {
            build
                .repository
                .as_ref()
                .and_then(|value| value.name.as_deref().or(value.id.as_deref()))
        });
    let author = build
        .source_change
        .as_ref()
        .and_then(|change| change.author.as_ref())
        .and_then(|value| value.display_name.as_deref());
    let message = build
        .trigger_info
        .get("ci.message")
        .map(String::as_str)
        .or_else(|| {
            build
                .source_change
                .as_ref()
                .and_then(|change| change.message.as_deref())
        })
        .and_then(|message| message.lines().next());
    format!(
        "Pipeline: {} | Run: {}\nTitle: {}\nRepository: {} | Commit author: {}\n",
        title.unwrap_or("-"),
        build.build_number.as_deref().unwrap_or("-"),
        message.unwrap_or("-"),
        repository.unwrap_or("-"),
        author.unwrap_or("-"),
    )
}

pub(crate) fn terminal_width() -> usize {
    if std::io::stdout().is_terminal() {
        crossterm::terminal::size()
            .map_or(100, |(columns, _)| usize::from(columns))
            .max(1)
    } else {
        100
    }
}

#[cfg(test)]
pub(crate) fn sections_with_width(prefix: &str, sections: &[(&str, &str)], limit: usize) -> String {
    render_sections(
        prefix,
        &sections
            .iter()
            .map(|(title, body)| (*title, SectionBody::Text(body)))
            .collect::<Vec<_>>(),
        limit,
    )
}

pub(crate) fn stage_sections(
    prefix: &str,
    preceding: &[(&str, &str)],
    stages: &[StageRow],
    notes: &str,
    limit: usize,
) -> String {
    let mut sections: Vec<_> = preceding
        .iter()
        .map(|(title, body)| (*title, SectionBody::Text(body)))
        .collect();
    sections.push(("Stages & approvals", SectionBody::Stages(stages, notes)));
    render_sections(prefix, &sections, limit)
}

enum SectionBody<'a> {
    Text(&'a str),
    Stages(&'a [StageRow], &'a str),
}

fn text_width(text: &str) -> usize {
    text.lines().map(UnicodeWidthStr::width).max().unwrap_or(0)
}

const STAGE_HEADERS: [&str; 4] = ["Stage", "Status", "Name", "Approvals"];

fn column_widths(rows: &[[String; 4]]) -> [usize; 4] {
    let mut widths = STAGE_HEADERS.map(UnicodeWidthStr::width);
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(text_width(cell));
        }
    }
    widths
}

fn render_stage_table(stages: &[StageRow], width: usize) -> String {
    if stages.is_empty() {
        return String::new();
    }
    let rows: Vec<_> = stages.iter().map(StageRow::cells).collect();
    let mut minimum = STAGE_HEADERS.map(UnicodeWidthStr::width);
    if stages.iter().any(|stage| stage.selection.is_some()) {
        minimum[0] = 7; // Keep cursor and checkbox together with the first stage character.
    }
    let separators = 3 * (STAGE_HEADERS.len() - 1);
    if width < minimum.iter().sum::<usize>() + separators {
        return rows
            .iter()
            .map(|row| {
                STAGE_HEADERS
                    .iter()
                    .zip(row)
                    .map(|(header, cell)| format!("{header}: {cell}\n"))
                    .collect::<String>()
            })
            .collect();
    }
    let desired = column_widths(&rows);
    let budget = width - separators;
    let mut widths = minimum;
    let mut remaining = budget.saturating_sub(widths.iter().sum());
    while remaining > 0 {
        let mut expanded = false;
        for index in 0..widths.len() {
            if remaining > 0 && widths[index] < desired[index] {
                widths[index] += 1;
                remaining -= 1;
                expanded = true;
            }
        }
        if !expanded {
            break;
        }
    }
    let mut output = String::new();
    for row in std::iter::once(STAGE_HEADERS.map(str::to_owned)).chain(rows) {
        let cells: Vec<_> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| wrap_lines(cell, width))
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(1);
        for line in 0..height {
            for index in 0..widths.len() {
                if index > 0 {
                    output.push_str(" | ");
                }
                let cell = cells[index].get(line).map(String::as_str).unwrap_or("");
                output.push_str(cell);
                output.push_str(&" ".repeat(widths[index].saturating_sub(cell.width())));
            }
            output.push('\n');
        }
    }
    output
}

impl SectionBody<'_> {
    fn desired_width(&self) -> usize {
        match self {
            Self::Text(text) => text_width(text),
            Self::Stages(stages, notes) => {
                let table_width = if stages.is_empty() {
                    0
                } else {
                    let rows: Vec<_> = stages.iter().map(StageRow::cells).collect();
                    column_widths(&rows).iter().sum::<usize>() + 9
                };
                table_width.max(text_width(notes))
            }
        }
    }

    fn render(&self, width: usize) -> String {
        match self {
            Self::Text(text) => (*text).into(),
            Self::Stages(stages, notes) => {
                let mut table = render_stage_table(stages, width);
                table.push_str(notes);
                table
            }
        }
    }
}

fn render_sections(prefix: &str, sections: &[(&str, SectionBody<'_>)], limit: usize) -> String {
    let prefix_width = prefix
        .lines()
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(0);
    let desired = sections.iter().fold(prefix_width, |width, (title, body)| {
        width.max(title.width() + 8).max(body.desired_width() + 4)
    });
    let width = desired.max(1).min(limit.max(1));
    let mut output = String::new();
    for line in wrap_lines(prefix, width) {
        output.push_str(&line);
        output.push('\n');
    }
    for (title, body) in sections {
        output.push_str(&section_with_width(
            title,
            &body.render(width.saturating_sub(4)),
            width,
        ));
    }
    output
}

fn wrap_lines(text: &str, width: usize) -> Vec<String> {
    let mut output = Vec::new();
    for line in text.lines() {
        let mut wrapped = String::new();
        for character in line.chars() {
            wrapped.push(character);
            if wrapped.width() > width.max(1) && wrapped.len() > character.len_utf8() {
                wrapped.truncate(wrapped.len() - character.len_utf8());
                output.push(std::mem::take(&mut wrapped));
                wrapped.push(character);
            }
        }
        output.push(wrapped);
    }
    output
}

pub(crate) fn section_with_width(title: &str, body: &str, width: usize) -> String {
    if width < 6 {
        let mut output = String::new();
        for line in wrap_lines(title, width)
            .into_iter()
            .chain(wrap_lines(body, width))
        {
            output.push_str(&line);
            output.push('\n');
        }
        return output;
    }
    let inner = width - 4;
    let title_fits = title.width() + 8 <= width;
    let border = format!("+{}+\n", "-".repeat(width - 2));
    let mut output = if title_fits {
        format!("+-- {title} {}+\n", "-".repeat(inner - title.width() - 2))
    } else {
        border.clone()
    };
    let mut lines = if title_fits {
        Vec::new()
    } else {
        wrap_lines(title, inner)
    };
    lines.extend(wrap_lines(body, inner));
    for line in lines {
        let padding = inner.saturating_sub(line.width());
        output.push_str(&format!("| {line}{} |\n", " ".repeat(padding)));
    }
    output.push_str(&border);
    output
}

pub(crate) fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

pub(crate) fn timer_line(
    build: &Build,
    watcher_elapsed: Duration,
    next_refresh: Option<Duration>,
    now: SystemTime,
) -> Result<String> {
    let pipeline = build
        .duration_at(now)?
        .map(format_duration)
        .unwrap_or_else(|| "-".into());
    let next = next_refresh
        .filter(|_| build.status != "completed")
        .map(|remaining| {
            if remaining.is_zero() {
                return "now".into();
            }
            // Round up so the countdown does not show zero before polling starts.
            format!(
                "{}s",
                remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)
            )
        })
        .unwrap_or_else(|| "-".into());
    Ok(format!(
        "Watcher: {} | Next refresh: {next} | Pipeline: {pipeline}",
        format_duration(watcher_elapsed)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(label: &str, status: &str, name: &str) -> StageRow {
        StageRow {
            id: label.into(),
            label: label.into(),
            status: status.into(),
            name: name.into(),
            approvals: StageApprovals::NotLoaded,
            selection: None,
        }
    }

    fn compact(text: &str) -> String {
        text.chars()
            .filter(|character| !character.is_whitespace())
            .collect()
    }

    #[test]
    fn table_aligns_wrapped_unicode_cells_and_preserves_multiple_approvals() {
        let mut qa = row("Stage_qa #3", "pending", "界e\u{301}🙂DeploymentToQA");
        qa.approvals = StageApprovals::Known(vec![
            ApprovalCell {
                id: "qa-first-check".into(),
                status: "pending".into(),
                can_approve: Some(true),
            },
            ApprovalCell {
                id: "qa-second-check".into(),
                status: "approved".into(),
                can_approve: Some(false),
            },
        ]);
        let stages = [
            qa,
            row("Stage_development", "completed/succeeded", "Development"),
        ];
        for width in [33, 43, 70, 200] {
            let table = render_stage_table(&stages, width);
            let mut separators = None;
            let mut columns = [String::new(), String::new(), String::new(), String::new()];
            for line in table.lines() {
                assert!(line.width() <= width);
                let positions: Vec<_> = line
                    .match_indices(" | ")
                    .map(|(index, _)| line[..index].width())
                    .collect();
                assert_eq!(positions.len(), 3);
                assert_eq!(
                    separators.get_or_insert_with(|| positions.clone()),
                    &positions
                );
                for (column, cell) in columns.iter_mut().zip(line.split(" | ")) {
                    column.push_str(cell);
                }
            }
            let mut expected = STAGE_HEADERS.map(str::to_owned);
            for stage in &stages {
                for (column, cell) in expected.iter_mut().zip(stage.cells()) {
                    column.push_str(&cell);
                }
            }
            assert_eq!(
                columns.map(|text| compact(&text)),
                expected.map(|text| compact(&text))
            );
        }
    }

    #[test]
    fn table_resize_switches_to_vertical_fields_without_mutating_selection() {
        let mut stage = row("Stage_qa #3", "pending", "DeploymentToQA");
        stage.selection = Some((true, true));
        let stages = [stage];
        let render = |width| stage_sections("", &[("Pipeline info", "Short")], &stages, "", width);
        let wide = render(200);
        assert!(wide.contains("> [x] Stage_qa #3"));
        assert!(wide.contains(" | Status"));
        assert!(wide.lines().next().unwrap().width() < 200);
        for width in [0, 1, 5, 12, 24, 38] {
            let narrow = render(width);
            assert!(narrow.lines().all(|line| line.width() <= width.max(1)));
            let content: String = narrow
                .lines()
                .filter_map(|line| {
                    if width < 6 {
                        Some(line)
                    } else {
                        line.strip_prefix("| ")?.strip_suffix(" |")
                    }
                })
                .collect();
            let content = compact(&content);
            for value in [
                "Stage: > [x] Stage_qa #3",
                "Status: pending",
                "Name: DeploymentToQA",
                "Approvals: Not loaded",
            ] {
                assert!(content.contains(&compact(value)), "{width}: {narrow}");
            }
        }
        let narrow_table = render(40);
        assert!(narrow_table.contains("> [x]"));
        assert!(narrow_table.contains(" | Status"));
        assert!(!narrow_table.contains("Stage:"));
        assert_eq!(render(200), wide);
        assert_eq!(stages[0].selection, Some((true, true)));
        assert_eq!(stages[0].id, "Stage_qa #3");
    }

    #[test]
    fn table_and_notes_share_content_sized_outer_frames() {
        let stages = [row("QA", "pending", "QA")];
        let frame = stage_sections(
            "",
            &[("Pipeline info", "Short"), ("Timers", "Now")],
            &stages,
            "",
            200,
        );
        let width = frame.lines().next().unwrap().width();
        assert!(width < 200);
        assert!(frame.lines().all(|line| line.width() == width));
        let notes = "WARNING: ManualValidation task detected; handle manually.";
        let with_notes = stage_sections("", &[("Pipeline info", "Short")], &stages, notes, 200);
        assert!(with_notes.find("Not loaded").unwrap() < with_notes.find("WARNING:").unwrap());
        assert!(
            with_notes
                .lines()
                .all(|line| line.width() == notes.width() + 4)
        );
    }

    #[test]
    fn table_distinguishes_unread_approvals_from_absent_active_or_all_records() {
        let mut active = row("ActiveOnly", "pending", "QA");
        active.approvals = StageApprovals::NoRecords { active_only: true };
        let mut all = row("AllRecords", "completed", "Dev");
        all.approvals = StageApprovals::NoRecords { active_only: false };
        let table = render_stage_table(&[row("Unread", "completed", "Build"), active, all], 200);
        assert!(table.contains("Not loaded"));
        assert!(table.contains("No active approval records (other checks may apply)."));
        assert!(
            table
                .contains("No approval records yet (this does not mean approval is not required).")
        );
    }
}
