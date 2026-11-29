use crate::app::App;
use crate::backup::human_bytes;
use crate::backup::preflight::{free_space, is_writable};
use crate::theme;
use crate::ui::origin_style;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

pub(super) fn render_destination(frame: &mut Frame, area: Rect, app: &App) {
    let [input_area, bottom] =
        Layout::vertical([Constraint::Length(5), Constraint::Fill(1)]).areas(area);
    let [create_area, options_area] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(48)]).areas(bottom);

    let dest = app.dest_path();
    let check = if app.dest_input().trim().is_empty() {
        Line::styled("enter a folder", Style::new().fg(theme::WARN))
    } else if is_writable(&dest) {
        let mut spans = vec![
            Span::styled("✓", Style::new().fg(theme::OK)),
            Span::styled(" writable", Style::new().fg(theme::DIM)),
        ];
        if let Some(free) = free_space(&dest) {
            spans.push(Span::styled("   ·   ", Style::new().fg(theme::DIM)));
            spans.push(Span::raw(human_bytes(free)));
            spans.push(Span::styled(" free", Style::new().fg(theme::DIM)));
        }
        if !dest.exists() {
            spans.push(Span::styled(
                "   ·   will be created",
                Style::new().fg(theme::DIM),
            ));
        }
        Line::from(spans)
    } else {
        Line::styled("✗ not writable", Style::new().fg(theme::ERR))
    };
    let input = Paragraph::new(vec![
        Line::from(vec![
            Span::styled("› ", Style::new().fg(theme::DIM)),
            Span::raw(app.dest_input().to_string()),
            Span::styled("▏", Style::new().fg(theme::ACCENT)),
        ]),
        Line::styled(format!("  {}", dest.display()), Style::new().fg(theme::DIM)),
        check,
    ])
    .block(
        Block::bordered()
            .title(" Destination folder ")
            .border_style(Style::new().fg(theme::ACCENT)),
    );
    frame.render_widget(input, input_area);

    let stamp = chrono::Local::now().format("%Y-%m-%d_%H%M%S").to_string();
    let prefix = format!("{}/", dest.display().to_string().trim_end_matches('/'));
    let mut lines = vec![
        Line::styled(
            "one folder per service: {service_name}_backup_{YYYY-MM-DD_HHMMSS}",
            Style::new().fg(theme::DIM),
        ),
        Line::default(),
    ];
    for job in app.plan() {
        lines.push(Line::from(vec![
            Span::styled(prefix.clone(), Style::new().fg(theme::DIM)),
            Span::styled(job.folder.clone(), origin_style(&job.origin)),
            Span::raw(format!("_backup_{stamp}/")),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::styled(
        "same timestamp for every service in this run, so they sort together",
        Style::new().fg(theme::DIM),
    ));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Will create "))
            .wrap(Wrap { trim: false }),
        create_area,
    );

    let heading = |text: &'static str| Line::styled(text, Style::new().fg(theme::DIM).bold());
    let options = Paragraph::new(vec![
        heading("COMPRESSION"),
        Line::from("pg_dump -Fc (built in), volumes as tar"),
        Line::default(),
        heading("RUN"),
        Line::from("one service after another"),
        Line::from("files are written as .partial, renamed on success"),
        Line::default(),
        heading("NEVER INCLUDED"),
        Line::styled(
            ".env files, env_file contents, secret values",
            Style::new().fg(theme::DIM),
        ),
    ])
    .block(Block::bordered().title(" Options "))
    .wrap(Wrap { trim: false });
    frame.render_widget(options, options_area);
}
