use crate::app::App;
use crate::backup::human_bytes;
use crate::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap};

fn status_style(status: &str) -> (&'static str, Style) {
    match status {
        "ok" => ("✓ ok", Style::new().fg(theme::OK)),
        "partial" => ("! partial", Style::new().fg(theme::WARN)),
        "cancelled" => ("⊘ cancelled", Style::new().fg(theme::DIM)),
        "failed" => ("✗ failed", Style::new().fg(theme::ERR)),
        _ => ("? unreadable", Style::new().fg(theme::ERR)),
    }
}

pub(super) fn render_history(frame: &mut Frame, area: Rect, app: &App) {
    let Some(h) = app.history_state() else {
        return;
    };
    let [table_area, detail_area] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(4)]).areas(area);
    let total: u64 = h.entries.iter().map(|e| e.bytes).sum();
    let title = format!(
        " Backups in {} · {} folder(s) · {} ",
        h.dest.display(),
        h.entries.len(),
        human_bytes(total)
    );
    let rows: Vec<Row> = h
        .entries
        .iter()
        .map(|e| {
            let (status, style) = status_style(&e.status);
            let check = match (h.checking.as_ref() == Some(&e.dir), h.checks.get(&e.dir)) {
                (true, _) => Cell::from("checking…").style(Style::new().fg(theme::WARN)),
                (_, Some(Ok(_))) => Cell::from("✓ verified").style(Style::new().fg(theme::OK)),
                (_, Some(Err(_))) => Cell::from("✗ damaged").style(Style::new().fg(theme::ERR)),
                _ => Cell::from("—").style(Style::new().fg(theme::DIM)),
            };
            Row::new(vec![
                Cell::from(e.service.clone()),
                Cell::from(e.when.clone()).style(Style::new().fg(theme::DIM)),
                Cell::from(status).style(style),
                Cell::from(human_bytes(e.bytes)),
                Cell::from(e.strategy.clone()).style(Style::new().fg(theme::DIM)),
                check,
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Fill(2),
            Constraint::Length(16),
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Fill(2),
            Constraint::Length(11),
        ],
    )
    .header(
        Row::new(["SERVICE", "WHEN", "STATUS", "SIZE", "WHAT", "CHECK"])
            .style(Style::new().fg(theme::DIM).bold()),
    )
    .row_highlight_style(Style::new().bg(theme::BAR).bold())
    .block(Block::bordered().title(Span::styled(title, Style::new().fg(theme::ACCENT).bold())));
    let mut state = TableState::default().with_selected(Some(h.cursor));
    if h.entries.is_empty() {
        frame.render_widget(
            Paragraph::new("No backups here yet. Change the folder on the destination step.")
                .block(Block::bordered()),
            table_area,
        );
    } else {
        frame.render_stateful_widget(table, table_area, &mut state);
    }
    let detail = h.entries.get(h.cursor).map(|e| {
        let mut lines = vec![Line::styled(
            e.dir.display().to_string(),
            Style::new().fg(theme::DIM),
        )];
        match h.checks.get(&e.dir) {
            Some(Ok(text)) => lines.push(Line::styled(text.clone(), Style::new().fg(theme::OK))),
            Some(Err(text)) => lines.push(Line::styled(text.clone(), Style::new().fg(theme::ERR))),
            None => lines.push(Line::styled(
                format!(
                    "{} file(s) · press v to check sizes, sha256 and structure",
                    e.files
                ),
                Style::new().fg(theme::DIM),
            )),
        }
        lines
    });
    if let Some(lines) = detail {
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: true })
                .block(Block::bordered()),
            detail_area,
        );
    }
}
