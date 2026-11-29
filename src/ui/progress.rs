use crate::app::{App, JobStatus, JobView};
use crate::backup::human_bytes;
use crate::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Gauge, Paragraph, Row, Table, Wrap};

const BAR_WIDTH: usize = 24;

fn bar(ratio: Option<f64>, done: bool) -> String {
    let filled = if done {
        BAR_WIDTH
    } else {
        ratio.map_or(0, |r| (r.clamp(0.0, 1.0) * BAR_WIDTH as f64) as usize)
    };
    format!("{}{}", "█".repeat(filled), "░".repeat(BAR_WIDTH - filled))
}

fn job_ratio(j: &JobView) -> Option<f64> {
    match j.status {
        JobStatus::Waiting => Some(0.0),
        JobStatus::Running { bytes, .. } => j
            .est_bytes
            .filter(|e| *e > 0)
            .map(|e| bytes as f64 / e as f64),
        _ => Some(1.0),
    }
}

pub(super) fn render_progress(frame: &mut Frame, area: Rect, app: &App) {
    let Some(run) = app.run_state() else {
        return;
    };

    let services_height = u16::try_from(run.jobs.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    let [overall_area, services_area, log_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(services_height),
        Constraint::Fill(1),
    ])
    .areas(area);

    let parts: Vec<f64> = run
        .jobs
        .iter()
        .map(|j| job_ratio(j).unwrap_or(0.0))
        .collect();
    let ratio = if parts.is_empty() {
        0.0
    } else {
        parts.iter().sum::<f64>() / parts.len() as f64
    };
    let done = run.jobs.iter().filter(|j| !j.is_active()).count();
    let written: u64 = run.jobs.iter().map(JobView::bytes).sum();
    let gauge = Gauge::default()
        .ratio(ratio.clamp(0.0, 1.0))
        .label(format!(
            "{:.0}%   {done} / {} services   {} written",
            ratio * 100.0,
            run.jobs.len(),
            human_bytes(written)
        ))
        .gauge_style(Style::new().fg(theme::ACCENT).bg(theme::BAR))
        .block(
            Block::bordered()
                .title(if run.cancelling {
                    format!(" Cancelling · {}s · cleaning up ", run.elapsed.as_secs())
                } else {
                    format!(
                        " Overall · {}s → {} ",
                        run.elapsed.as_secs(),
                        run.dest.display()
                    )
                })
                .border_style(Style::new().fg(theme::ACCENT)),
        );
    frame.render_widget(gauge, overall_area);

    let rows: Vec<Row> = run
        .jobs
        .iter()
        .map(|j| {
            let (status, style) = match &j.status {
                JobStatus::Waiting => ("· waiting", Style::new().fg(theme::DIM)),
                JobStatus::Running { .. } => ("… running", Style::new().fg(theme::WARN)),
                JobStatus::Done { outcome, .. } if !outcome.warnings.is_empty() => {
                    ("! partial", Style::new().fg(theme::WARN))
                }
                JobStatus::Done { .. } => ("✓ ok", Style::new().fg(theme::OK)),
                JobStatus::Failed { .. } => ("✗ failed", Style::new().fg(theme::ERR)),
                JobStatus::Cancelled { .. } => ("⊘ cancelled", Style::new().fg(theme::DIM)),
            };
            let bar_style = match j.status {
                JobStatus::Failed { .. } => Style::new().fg(theme::ERR),
                JobStatus::Cancelled { .. } => Style::new().fg(theme::DIM),
                _ => Style::new().fg(theme::OK),
            };
            let size = match (&j.status, j.est_bytes) {
                (JobStatus::Running { bytes, .. }, Some(est)) => {
                    format!("{} / ~{}", human_bytes(*bytes), human_bytes(est))
                }
                (JobStatus::Waiting | JobStatus::Cancelled { .. }, _) => String::new(),
                _ => human_bytes(j.bytes()),
            };
            Row::new([
                Cell::new(status).style(style),
                Cell::new(j.job.folder.clone()),
                Cell::new(j.file().unwrap_or_default().to_string())
                    .style(Style::new().fg(theme::DIM)),
                Cell::new(bar(job_ratio(j), !j.is_active())).style(bar_style),
                Cell::new(size),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(12),
            Constraint::Length(22),
            Constraint::Length(26),
            Constraint::Length(BAR_WIDTH as u16),
            Constraint::Fill(1),
        ],
    )
    .column_spacing(2)
    .block(Block::bordered().title(" Services "));
    frame.render_widget(table, services_area);

    let visible = usize::from(log_area.height.saturating_sub(2));
    let start = run.log.len().saturating_sub(visible);
    let lines: Vec<Line> = run.log[start..]
        .iter()
        .map(|l| {
            let style = if l.message.starts_with('!') {
                Style::new().fg(theme::WARN)
            } else {
                Style::new()
            };
            Line::from(vec![
                Span::styled(format!("{}  ", l.time), Style::new().fg(theme::DIM)),
                Span::styled(
                    format!("{:<20} ", l.service),
                    Style::new().fg(theme::COMPOSE),
                ),
                Span::styled(l.message.clone(), style),
            ])
        })
        .collect();
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Log "))
            .wrap(Wrap { trim: false }),
        log_area,
    );
}
