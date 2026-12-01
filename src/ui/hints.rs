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

fn parallel_hint(n: usize) -> &'static str {
    const HINTS: [&str; 16] = [
        "one at a time",
        "2 at a time",
        "3 at a time",
        "4 at a time",
        "5 at a time",
        "6 at a time",
        "7 at a time",
        "8 at a time",
        "9 at a time",
        "10 at a time",
        "11 at a time",
        "12 at a time",
        "13 at a time",
        "14 at a time",
        "15 at a time",
        "16 at a time",
    ];
    HINTS[n.clamp(1, HINTS.len()) - 1]
}

pub(super) fn render_hints(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    visibility: DetailsVisibility,
) {
    if let Some(input) = app.profile_input() {
        let line = Line::from(vec![
            Span::styled("save as profile: ", Style::new().fg(theme::ACCENT).bold()),
            Span::raw(format!("{input}▏")),
            Span::styled("    ⏎ save    esc cancel", Style::new().fg(theme::DIM)),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        return;
    }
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
                hint("h", "history"),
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
            hint("+-", parallel_hint(app.parallel())),
            hint("w", "save as profile"),
            hint("⏎", "start backup"),
            hint("esc", "back"),
            hint("q", "quit"),
        ]
        .concat(),
        Screen::Progress => [hint("ctrl+c", "cancel and clean up")].concat(),
        Screen::History => [
            hint("↑↓", "select"),
            hint("v", "verify"),
            hint("r", "reload"),
            hint("esc", "back"),
            hint("q", "quit"),
        ]
        .concat(),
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
