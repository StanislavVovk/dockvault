use crate::app::App;
use crate::docker::{ContainerInfo, Origin};
use crate::theme;
use crate::ui::details::render_details;
use crate::ui::{DetailsVisibility, origin_style};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Block, Cell, Row, Table};

const COLUMNS: usize = 5;
const HEADER: [&str; COLUMNS] = ["", "SERVICE", "KIND", "ORIGIN", "IMAGE"];

fn render_table(frame: &mut Frame, area: Rect, app: &mut App) {
    let rows: Vec<Row> = app
        .visible()
        .iter()
        .map(|c| container_row(c, app.is_selected(c)))
        .collect();

    let header = Row::new(HEADER).style(Style::new().bold().fg(theme::DIM));
    let width: [Constraint; COLUMNS] = [
        Constraint::Length(3),
        Constraint::Length(34),
        Constraint::Length(9),
        Constraint::Length(11),
        Constraint::Fill(1),
    ];

    let table = Table::new(rows, width)
        .header(header)
        .block(Block::bordered().title(" Services "))
        .highlight_symbol("> ")
        .row_highlight_style(Style::new().bg(theme::SELECTION));
    frame.render_stateful_widget(table, area, app.table_state_mut());
}

pub(super) fn render_main_screen(
    frame: &mut Frame,
    area: Rect,
    app: &mut App,
    visibility: DetailsVisibility,
) {
    let (table_area, details_area) = match visibility {
        DetailsVisibility::Hidden | DetailsVisibility::Narrowed => (area, None),
        DetailsVisibility::Visible => {
            let [table_area, details_area] =
                Layout::horizontal([Constraint::Fill(1), Constraint::Length(48)]).areas(area);
            (table_area, Some(details_area))
        }
    };

    render_table(frame, table_area, app);
    if let Some(d) = details_area {
        render_details(frame, d, app)
    }
}

pub(super) fn origin_text(c: &ContainerInfo) -> String {
    match c.origin() {
        Origin::Compose { project, service } => format!("compose {} / {}", project, service),
        Origin::Swarm { stack, service } => {
            format!(
                "swarm {} / {}",
                stack.as_deref().unwrap_or("no_stack"),
                service
            )
        }
        Origin::Standalone => "standalone".to_string(),
    }
}

fn origin_short(c: &ContainerInfo) -> String {
    match c.origin() {
        Origin::Compose { .. } => "compose",
        Origin::Swarm { .. } => "swarm",
        Origin::Standalone => "standalone",
    }
    .to_string()
}

fn cells(c: &ContainerInfo, selected: bool) -> [String; COLUMNS] {
    [
        if selected { "[x]" } else { "[ ]" }.to_string(),
        c.display_name(),
        c.kind_label().to_string(),
        origin_short(c),
        c.short_image(),
    ]
}

fn container_row(c: &ContainerInfo, selected: bool) -> Row<'static> {
    let [check, name, kind, origin, image] = cells(c, selected);
    let check_style = if selected {
        Style::new().fg(theme::ACCENT).bold()
    } else {
        Style::new().fg(theme::DIM)
    };
    Row::new([
        Cell::new(check).style(check_style),
        Cell::new(name),
        Cell::new(kind).style(if c.is_stateless() {
            Style::new().fg(theme::DIM)
        } else {
            Style::new()
        }),
        Cell::new(origin).style(origin_style(c.origin())),
        Cell::new(image).style(Style::new().fg(theme::DIM)),
    ])
}
