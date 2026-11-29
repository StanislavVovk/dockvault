use crate::app::{App, Screen};
use crate::theme;
use crate::ui::DetailsVisibility;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

fn hint(key: &'static str, description: &'static str) -> [Span<'static>; 2] {
    [
        Span::styled(key, Style::new().fg(theme::ACCENT).bold()),
        Span::styled(format!(" {description}    "), Style::new().fg(theme::DIM)),
    ]
}

pub(super) fn render_hints(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    visibility: DetailsVisibility,
) {
    let spans = match app.screen() {
        Screen::Select => {
            let details = match visibility {
                DetailsVisibility::Hidden => "show details",
                DetailsVisibility::Visible | DetailsVisibility::Narrowed => "hide details",
            };
            [
                hint("↑↓", "move"),
                hint("space", "select"),
                hint("enter", "back up"),
                hint("a", app.view().next_hint()),
                hint("d", details),
                hint("q", "quit"),
            ]
            .concat()
        }
        Screen::Destination => [
            hint("type", "folder path"),
            hint("⏎", "review"),
            hint("esc", "back"),
            hint("ctrl+c", "quit"),
        ]
        .concat(),
        Screen::Review => [
            hint("↑↓", "select service"),
            hint("x", "skip service"),
            hint("p", "rerun preflight"),
            hint("⏎", "start backup"),
            hint("esc", "back"),
            hint("q", "quit"),
        ]
        .concat(),
        Screen::Progress => [hint("ctrl+c", "cancel and clean up")].concat(),
        Screen::Summary => [
            hint("↑↓", "select"),
            hint("r", "retry failed"),
            hint("⏎", "back to services"),
            hint("q", "quit"),
        ]
        .concat(),
    };

    let mut line = Line::from(spans);
    if let Some(message) = app.message() {
        line.push_span(Span::styled(
            message.to_string(),
            Style::new().fg(theme::WARN),
        ));
    }
    frame.render_widget(Paragraph::new(line), area);
}
