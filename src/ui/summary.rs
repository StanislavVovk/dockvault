use crate::app::{App, JobStatus, JobView};
use crate::backup::human_bytes;
use crate::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap};

fn card(title: &'static str, value: String, note: String, color: Color) -> Paragraph<'static> {
    Paragraph::new(vec![
        Line::styled(value, Style::new().fg(color).bold()),
        Line::styled(note, Style::new().fg(theme::DIM)),
    ])
    .block(
        Block::bordered()
            .title(Span::styled(title, Style::new().fg(color).bold()))
            .border_style(Style::new().fg(color)),
    )
}

fn status_cell(j: &JobView) -> (&'static str, Style) {
    match &j.status {
        JobStatus::Done { outcome, .. } if !outcome.warnings.is_empty() => {
            ("! partial", Style::new().fg(theme::WARN))
        }
        JobStatus::Done { .. } => ("✓ ok", Style::new().fg(theme::OK)),
        JobStatus::Failed { .. } => ("✗ failed", Style::new().fg(theme::ERR)),
        JobStatus::Cancelled { .. } => ("⊘ cancelled", Style::new().fg(theme::DIM)),
        _ => ("· skipped", Style::new().fg(theme::DIM)),
    }
}

fn panel_block(title: String, color: Color) -> Block<'static> {
    Block::bordered()
        .title(Span::styled(title, Style::new().fg(color).bold()))
        .border_style(Style::new().fg(color))
}

pub(super) fn render_summary(frame: &mut Frame, area: Rect, app: &App) {
    let Some(run) = app.run_state() else {
        return;
    };

    let results_height = u16::try_from(run.jobs.len())
        .unwrap_or(u16::MAX)
        .saturating_add(3);
    let [cards_area, results_area, detail_area] = Layout::vertical([
        Constraint::Length(4),
        Constraint::Length(results_height),
        Constraint::Fill(1),
    ])
    .areas(area);

    let [ok_area, failed_area, time_area] =
        Layout::horizontal([Constraint::Fill(1); 3]).areas(cards_area);
    let failed = run.failed_count();
    let cancelled = run.cancelled_count();
    let partial = run.partial_count();
    frame.render_widget(
        card(
            " Succeeded ",
            run.ok_count().to_string(),
            if partial > 0 {
                format!(
                    "{} written · {partial} with warnings",
                    human_bytes(run.written_bytes())
                )
            } else {
                format!("{} written", human_bytes(run.written_bytes()))
            },
            if partial > 0 { theme::WARN } else { theme::OK },
        ),
        ok_area,
    );
    frame.render_widget(
        card(
            " Failed ",
            failed.to_string(),
            match (failed, cancelled) {
                (0, 0) => "nothing failed".to_string(),
                (_, 0) => "see the error below".to_string(),
                (_, c) => format!("{c} cancelled"),
            },
            if failed > 0 {
                theme::ERR
            } else if cancelled > 0 {
                theme::WARN
            } else {
                theme::DIM
            },
        ),
        failed_area,
    );
    frame.render_widget(
        card(
            " Duration ",
            format!("{} s", run.elapsed.as_secs()),
            "one service after another".to_string(),
            theme::FG,
        ),
        time_area,
    );

    let rows: Vec<Row> = run
        .jobs
        .iter()
        .map(|j| {
            let (status, style) = status_cell(j);
            let size = match j.status {
                JobStatus::Done { .. } => human_bytes(j.bytes()),
                _ => "—".to_string(),
            };
            let time = j
                .took()
                .map_or("—".to_string(), |d| format!("{} s", d.as_secs()));
            let output = j
                .dir()
                .map(|d| format!("{}/", d.display()))
                .unwrap_or_default();
            Row::new([
                Cell::new(status).style(style),
                Cell::new(j.job.folder.clone()),
                Cell::new(size),
                Cell::new(time),
                Cell::new(output).style(Style::new().fg(theme::DIM)),
            ])
        })
        .collect();
    let mut state = TableState::default().with_selected(Some(run.cursor));
    let table = Table::new(
        rows,
        [
            Constraint::Length(12),
            Constraint::Length(22),
            Constraint::Length(10),
            Constraint::Length(6),
            Constraint::Fill(1),
        ],
    )
    .header(
        Row::new(["STATUS", "SERVICE", "SIZE", "TIME", "OUTPUT"])
            .style(Style::new().fg(theme::DIM).bold()),
    )
    .highlight_symbol("› ")
    .row_highlight_style(Style::new().bg(theme::SELECTION))
    .block(
        Block::bordered()
            .title(" Results ")
            .border_style(Style::new().fg(theme::ACCENT)),
    );
    frame.render_stateful_widget(table, results_area, &mut state);

    let Some(job) = run.jobs.get(run.cursor) else {
        return;
    };
    let folder = &job.job.folder;
    let manifest = job
        .dir()
        .map(|d| d.join("manifest.json").display().to_string())
        .unwrap_or_default();
    let dim = Style::new().fg(theme::DIM);
    let panel = match &job.status {
        JobStatus::Failed { error, .. } => {
            let mut parts = error.split(": ");
            let mut lines = vec![Line::from(format!(
                "cannot back up {folder}: {}",
                parts.next().unwrap_or_default()
            ))];
            for cause in parts {
                lines.push(Line::styled(format!("  caused by: {cause}"), dim));
            }
            lines.push(Line::default());
            lines.push(Line::styled(
                "manifest.json in the folder above is marked status: failed. Press r to retry failed services.",
                dim,
            ));
            Paragraph::new(lines).block(panel_block(format!(" Error · {folder} "), theme::ERR))
        }
        JobStatus::Cancelled { dir } => {
            let mut lines = vec![Line::from(format!("{folder} was cancelled"))];
            lines.push(Line::styled(
                if dir.is_some() {
                    "unfinished files were removed; manifest.json is marked status: cancelled"
                } else {
                    "it had not started yet, nothing was written"
                },
                dim,
            ));
            lines.push(Line::styled("press r to run it again", dim));
            Paragraph::new(lines).block(panel_block(format!(" Cancelled · {folder} "), theme::WARN))
        }
        JobStatus::Done { outcome, .. } if !outcome.warnings.is_empty() => {
            let mut lines: Vec<Line> = outcome
                .warnings
                .iter()
                .map(|w| {
                    Line::from(vec![
                        Span::styled("! ", Style::new().fg(theme::WARN)),
                        Span::raw(w.clone()),
                    ])
                })
                .collect();
            lines.push(Line::default());
            lines.push(Line::styled(
                format!("the rest was saved; manifest marks it status: partial · {manifest}"),
                dim,
            ));
            Paragraph::new(lines).block(panel_block(format!(" Warning · {folder} "), theme::WARN))
        }
        _ => Paragraph::new(vec![
            Line::from(vec![
                Span::styled("✓ ", Style::new().fg(theme::OK)),
                Span::raw(format!("{folder} backed up")),
            ]),
            Line::styled(format!("manifest: {manifest}"), dim),
        ])
        .block(Block::bordered().title(format!(" {folder} "))),
    };
    frame.render_widget(panel.wrap(Wrap { trim: false }), detail_area);
}
