use crate::app::App;
use crate::theme;
use crate::ui::origin_style;
use crate::ui::table::origin_text;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

fn field(label: &'static str, value: String, style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<11}"), Style::new().fg(theme::DIM)),
        Span::styled(value, style),
    ])
}

pub(super) fn render_details(frame: &mut Frame, area: Rect, app: &App) {
    let Some(c) = app.selected_container() else {
        let empty = Paragraph::new("nothing selected")
            .style(Style::new().fg(theme::DIM))
            .block(Block::bordered().title(" Details "));
        frame.render_widget(empty, area);
        return;
    };

    let mut lines = vec![
        field(
            "Container",
            format!("{} · {}", c.name(), c.id()),
            Style::new().fg(theme::DIM),
        ),
        field("Image", c.image().to_string(), Style::new()),
        field("Kind", c.kind_label().to_string(), Style::new()),
        field("Origin", origin_text(c), origin_style(c.origin())),
        Line::default(),
        Line::styled("Mounts", Style::new().bold()),
    ];

    if c.mounts().is_empty() {
        lines.push(Line::styled("  none", Style::new().fg(theme::DIM)));
    }

    for m in c.mounts() {
        let name = m.display_name();
        let short = if m.is_anonymous() {
            name.get(..12).unwrap_or(name)
        } else {
            name
        };
        let mut line = Line::from(format!(
            "  {} {} → {}",
            m.type_label(),
            short,
            m.destination
        ));
        if !m.rw {
            line.push_span(Span::styled(" (ro)", Style::new().fg(theme::DIM)));
        }
        lines.push(line);

        if m.is_anonymous() {
            lines.push(Line::styled(
                "  ! anonymous: lost on docker rm -v",
                Style::new().fg(theme::WARN),
            ));
        }
    }

    let block = Block::bordered().title(format!(" Details · {} ", c.display_name()));
    let details = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false });
    frame.render_widget(details, area);
}
