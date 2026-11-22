use crate::docker::ContainerInfo;
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::prelude::Style;
use ratatui::widgets::{Block, List, ListState};

pub struct App {
    containers: Vec<ContainerInfo>,
    list_state: ListState,
}

impl App {
    pub fn new(containers: Vec<ContainerInfo>) -> App {
        let selected = if containers.is_empty() { None } else { Some(0) };
        App {
            containers,
            list_state: ListState::default().with_selected(selected),
        }
    }
    fn next(&mut self) {
        self.list_state.select_next();
    }
    fn prev(&mut self) {
        self.list_state.select_previous();
    }
}

fn render(frame: &mut Frame, app: &mut App) {
    let lines: Vec<String> = app.containers.iter().map(ContainerInfo::to_line).collect();
    let list = List::new(lines)
        .block(
            Block::bordered()
                .title(" infra checker ")
                .title_bottom(" ↑↓ move · q quit"),
        )
        .highlight_symbol(">")
        .highlight_style(Style::new().underlined());

    frame.render_stateful_widget(list, frame.area(), &mut app.list_state);
}

pub fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> anyhow::Result<()> {
    loop {
        terminal.draw(|frame| {
            render(frame, app);
        })?;
        if let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Char('q') => break,
                KeyCode::Down => app.next(),
                KeyCode::Up => app.prev(),
                _ => {}
            }
        }
    }
    Ok(())
}
