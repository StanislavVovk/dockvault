use crate::app::App;
use crate::backup::human_bytes;
use crate::backup::preflight::{Check, Level};
use crate::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap};

fn level_style(level: Level) -> Style {
    match level {
        Level::Ok => Style::new().fg(theme::OK),
        Level::Warn => Style::new().fg(theme::WARN),
        Level::Fail => Style::new().fg(theme::ERR),
    }
}

fn level_label(level: Level) -> &'static str {
    match level {
        Level::Ok => "✓ ready",
        Level::Warn => "! warning",
        Level::Fail => "✗ failed",
    }
}

fn check_line(check: &Check) -> Line<'static> {
    let mark = match check.level {
        Level::Ok => "✓ ",
        Level::Warn => "! ",
        Level::Fail => "✗ ",
    };
    Line::from(vec![
        Span::styled(mark, level_style(check.level)),
        Span::raw(check.text.clone()),
    ])
}

pub(super) fn render_review(frame: &mut Frame, area: Rect, app: &App) {
    let Some(review) = app.review_state() else {
        return;
    };
    let preflight = review.preflight.as_ref();

    let rows_data = review.rows();
    let plan_height = u16::try_from(rows_data.len())
        .unwrap_or(u16::MAX)
        .saturating_add(3);
    let [plan_area, bottom] =
        Layout::vertical([Constraint::Length(plan_height), Constraint::Fill(1)]).areas(area);
    let [checks_area, warning_area] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(60)]).areas(bottom);

    let rows: Vec<Row> = rows_data
        .iter()
        .map(|&(job, preview)| {
            let files = preview.map_or_else(
                || "…".to_string(),
                |p| {
                    if p.files.is_empty() {
                        "—".to_string()
                    } else {
                        p.files.join(", ")
                    }
                },
            );
            let size = preview
                .and_then(|p| p.est_bytes)
                .map_or("—".to_string(), |b| format!("~ {}", human_bytes(b)));
            let (status, style) = match preview {
                Some(p) => (level_label(p.level()), level_style(p.level())),
                None => ("… checking", Style::new().fg(theme::DIM)),
            };
            Row::new([
                Cell::new(job.folder.clone()),
                Cell::new(job.strategy.describe()),
                Cell::new(files).style(Style::new().fg(theme::DIM)),
                Cell::new(size),
                Cell::new(status).style(style),
            ])
        })
        .collect();

    let total = preflight.and_then(|p| p.total_est());
    let free = preflight.and_then(|p| p.free_bytes);
    let footer = Line::from(vec![
        Span::styled(" total ", Style::new().fg(theme::DIM)),
        Span::styled(
            total.map_or("—".to_string(), |t| format!("~ {}", human_bytes(t))),
            Style::new().bold(),
        ),
        Span::styled(
            free.map_or(String::new(), |f| format!("  of {} free", human_bytes(f))),
            Style::new().fg(theme::DIM),
        ),
        Span::raw(" "),
    ]);

    let mut state = TableState::default().with_selected(Some(review.cursor));
    let table = Table::new(
        rows,
        [
            Constraint::Length(22),
            Constraint::Length(32),
            Constraint::Fill(1),
            Constraint::Length(11),
            Constraint::Length(11),
        ],
    )
    .header(
        Row::new(["SERVICE", "STRATEGY", "FILES", "EST. SIZE", "PREFLIGHT"])
            .style(Style::new().fg(theme::DIM).bold()),
    )
    .highlight_symbol("› ")
    .row_highlight_style(Style::new().bg(theme::SELECTION))
    .block(
        Block::bordered()
            .title(format!(
                " Plan · {} service(s) → {} ",
                rows_data.len(),
                review.dest.display()
            ))
            .title_bottom(footer.right_aligned())
            .border_style(Style::new().fg(theme::ACCENT)),
    );
    frame.render_stateful_widget(table, plan_area, &mut state);

    let check_lines: Vec<Line> = match preflight {
        None => vec![Line::styled(
            "running preflight…",
            Style::new().fg(theme::DIM),
        )],
        Some(p) => p
            .checks
            .iter()
            .chain(p.items.iter().flat_map(|i| i.preview.checks.iter()))
            .map(check_line)
            .collect(),
    };
    frame.render_widget(
        Paragraph::new(check_lines)
            .block(Block::bordered().title(" Preflight checks "))
            .wrap(Wrap { trim: false }),
        checks_area,
    );

    let Some(&(job, preview)) = rows_data.get(review.cursor) else {
        return;
    };
    let problems: Vec<&Check> = preview
        .map(|p| p.checks.iter().filter(|c| c.level != Level::Ok).collect())
        .unwrap_or_default();
    let worst = problems.iter().map(|c| c.level).max();
    let (title, border) = match worst {
        Some(Level::Fail) => (format!(" Error · {} ", job.folder), theme::ERR),
        Some(_) => (format!(" Warning · {} ", job.folder), theme::WARN),
        None => (format!(" {} ", job.folder), theme::BORDER),
    };
    let mut lines: Vec<Line> = if problems.is_empty() {
        vec![Line::styled(
            "no problems found",
            Style::new().fg(theme::DIM),
        )]
    } else {
        problems.iter().map(|c| check_line(c)).collect()
    };
    lines.push(Line::default());
    lines.push(Line::from(vec![
        Span::styled("x", Style::new().fg(theme::ACCENT).bold()),
        Span::styled(" skip this service   ·   ", Style::new().fg(theme::DIM)),
        Span::styled("p", Style::new().fg(theme::ACCENT).bold()),
        Span::styled(" rerun preflight", Style::new().fg(theme::DIM)),
    ]));
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::bordered()
                    .title(Span::styled(title, Style::new().fg(border).bold()))
                    .border_style(Style::new().fg(border)),
            )
            .wrap(Wrap { trim: false }),
        warning_area,
    );
}
