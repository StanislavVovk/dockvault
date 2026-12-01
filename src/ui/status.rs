use crate::app::App;
use crate::theme;
use crate::ui::DetailsVisibility;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

pub(super) fn render_status(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    details_visibility: DetailsVisibility,
) {
    let count = format!(
        "{} of {} services · {}",
        app.visible().len(),
        app.total(),
        app.view().label()
    );

    let (details, details_style) = match details_visibility {
        DetailsVisibility::Visible => ("", Style::new().fg(theme::DIM).bold()),
        DetailsVisibility::Narrowed => (
            " · too narrow for details",
            Style::new().fg(theme::WARN).bold(),
        ),
        DetailsVisibility::Hidden => (" · details hidden", Style::new().fg(theme::DIM).bold()),
    };

    let selected = app.selected_count();
    let selected_style = if selected > 0 {
        Style::new().fg(theme::OK).bold()
    } else {
        Style::new().fg(theme::DIM)
    };
    let right = Line::from(vec![
        Span::styled(format!("{selected} selected · "), selected_style),
        Span::styled(count, Style::new().fg(theme::DIM)),
        Span::styled(details, details_style),
        Span::styled(
            match app.screen().step() {
                0 => "  ·  history".to_string(),
                step => format!("  ·  step {step}/5"),
            },
            Style::new().fg(theme::DIM),
        ),
    ]);

    let [left_area, right_area] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(u16::try_from(right.width()).unwrap_or(u16::MAX)),
    ])
    .spacing(2)
    .areas(area);

    let left = Line::from(vec![
        Span::styled("dockvault", Style::new().fg(theme::ACCENT).bold()),
        Span::styled(
            format!(
                "  v{} · host: {} · Docker {} (API {})",
                env!("CARGO_PKG_VERSION"),
                crate::target::label(),
                app.docker().version,
                app.docker().api,
            ),
            Style::new().fg(theme::DIM),
        ),
    ]);

    frame.render_widget(
        Paragraph::new(left).style(Style::new().bg(theme::BAR)),
        left_area,
    );
    frame.render_widget(
        Paragraph::new(right)
            .style(Style::new().bg(theme::BAR))
            .right_aligned(),
        right_area,
    );
}
