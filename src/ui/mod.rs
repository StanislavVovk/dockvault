use crate::app::{App, Screen};
use crate::docker::Origin;
use crate::theme;
use crate::ui::destination::render_destination;
use crate::ui::hints::render_hints;
use crate::ui::progress::render_progress;
use crate::ui::review::render_review;
use crate::ui::status::render_status;
use crate::ui::summary::render_summary;
use crate::ui::table::render_main_screen;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::Style;
use ratatui::widgets::Block;

mod destination;
mod details;
mod hints;
mod history;
mod progress;
mod review;
mod status;
mod summary;
mod table;

#[derive(Clone, Copy)]
enum DetailsVisibility {
    Visible,
    Hidden,
    Narrowed,
}

const DETAILS_MIN_WIDTH: u16 = 100;

fn to_details_visibility(show: bool, width: u16) -> DetailsVisibility {
    match (show, width) {
        (false, _) => DetailsVisibility::Hidden,
        (true, w) if w < DETAILS_MIN_WIDTH => DetailsVisibility::Narrowed,
        (true, _) => DetailsVisibility::Visible,
    }
}

fn origin_style(origin: &Origin) -> Style {
    match origin {
        Origin::Compose { .. } => Style::new().fg(theme::COMPOSE),
        Origin::Swarm { .. } => Style::new().fg(theme::SWARM),
        Origin::Standalone => Style::new().fg(theme::DIM),
    }
}

pub(crate) fn render(frame: &mut Frame, app: &mut App) {
    frame.render_widget(
        Block::new().style(Style::new().bg(theme::BG).fg(theme::FG)),
        frame.area(),
    );

    let visibility = to_details_visibility(app.show_details(), frame.area().width);

    let [status_area, body_area, hints_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    render_status(frame, status_area, app, visibility);
    match app.screen() {
        Screen::Select => render_main_screen(frame, body_area, app, visibility),
        Screen::Destination => render_destination(frame, body_area, app),
        Screen::Review => render_review(frame, body_area, app),
        Screen::Progress => render_progress(frame, body_area, app),
        Screen::Summary => render_summary(frame, body_area, app),
        Screen::History => history::render_history(frame, body_area, app),
    }
    render_hints(frame, hints_area, app, visibility);
}
