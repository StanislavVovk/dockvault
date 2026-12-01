use super::*;
use ratatui::crossterm::event::KeyEvent;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Flow {
    Stay,
    Quit,
}

pub(crate) fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> anyhow::Result<()> {
    loop {
        app.drain_events();
        terminal.draw(|frame| ui::render(frame, app))?;

        if !event::poll(TICK)? {
            continue;
        }
        let TermEvent::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if handle_key(app, key) == Flow::Quit {
            return Ok(());
        }
    }
}

pub(super) fn handle_key(app: &mut App, key: KeyEvent) -> Flow {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        if app.screen == Screen::Progress && app.cancel_run() {
            return Flow::Stay;
        }
        return Flow::Quit;
    }
    app.message = None;
    if app.profile_input.is_some() {
        profile_prompt(app, key, ctrl);
        return Flow::Stay;
    }
    match app.screen {
        Screen::Select => select(app, key.code),
        Screen::Destination => destination(app, key, ctrl),
        Screen::Review => review(app, key.code),
        Screen::Progress => progress(app, key.code),
        Screen::Summary => summary(app, key.code),
        Screen::History => history(app, key.code),
    }
}

fn profile_prompt(app: &mut App, key: KeyEvent, ctrl: bool) {
    let Some(input) = app.profile_input.as_mut() else {
        return;
    };
    match key.code {
        KeyCode::Esc => app.profile_input = None,
        KeyCode::Backspace => {
            input.pop();
        }
        KeyCode::Enter => {
            let name = input.trim().to_string();
            app.profile_input = None;
            app.save_profile(&name);
        }
        KeyCode::Char(c) if !ctrl && input.len() < 40 => input.push(c),
        _ => {}
    }
}

fn select(app: &mut App, code: KeyCode) -> Flow {
    match code {
        KeyCode::Char('q') => return Flow::Quit,
        KeyCode::Char('d') => app.toggle_details(),
        KeyCode::Char('a') => app.toggle_all(),
        KeyCode::Char('h') => app.open_history(),
        KeyCode::Char(' ') => app.toggle_selected(),
        KeyCode::Enter => app.open_destination(),
        KeyCode::Down => app.next(),
        KeyCode::Up => app.prev(),
        _ => {}
    }
    Flow::Stay
}

fn destination(app: &mut App, key: KeyEvent, ctrl: bool) -> Flow {
    match key.code {
        KeyCode::Esc => app.screen = Screen::Select,
        KeyCode::Enter => app.open_review(),
        KeyCode::Backspace => {
            app.dest_input.pop();
        }
        KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
            app.dest_input.push(c)
        }
        _ => {}
    }
    Flow::Stay
}

fn review(app: &mut App, code: KeyCode) -> Flow {
    match code {
        KeyCode::Char('q') => return Flow::Quit,
        KeyCode::Esc => {
            app.review = None;
            app.screen = Screen::Destination;
        }
        KeyCode::Enter => app.start_from_review(),
        KeyCode::Char('p') => app.rerun_preflight(),
        KeyCode::Char('x') => app.skip_job(),
        KeyCode::Char('w') => app.profile_input = Some(String::new()),
        KeyCode::Char('+') | KeyCode::Char('=') => app.change_parallel(true),
        KeyCode::Char('-') => app.change_parallel(false),
        KeyCode::Down => app.review_move(true),
        KeyCode::Up => app.review_move(false),
        _ => {}
    }
    Flow::Stay
}

fn progress(app: &mut App, code: KeyCode) -> Flow {
    if matches!(code, KeyCode::Char('c') | KeyCode::Char('q')) {
        app.cancel_run();
    }
    Flow::Stay
}

fn summary(app: &mut App, code: KeyCode) -> Flow {
    match code {
        KeyCode::Char('q') => return Flow::Quit,
        KeyCode::Char('r') => app.retry_failed(),
        KeyCode::Enter | KeyCode::Esc => app.back_to_select(),
        KeyCode::Down => app.summary_move(true),
        KeyCode::Up => app.summary_move(false),
        _ => {}
    }
    Flow::Stay
}

fn history(app: &mut App, code: KeyCode) -> Flow {
    match code {
        KeyCode::Char('q') => return Flow::Quit,
        KeyCode::Esc | KeyCode::Char('h') => {
            app.history = None;
            app.screen = Screen::Select;
        }
        KeyCode::Char('v') | KeyCode::Enter => app.verify_selected(),
        KeyCode::Char('r') => app.open_history(),
        KeyCode::Down => app.history_move(true),
        KeyCode::Up => app.history_move(false),
        _ => {}
    }
    Flow::Stay
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(app: &mut App, code: KeyCode) -> Flow {
        handle_key(app, KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[tokio::test]
    async fn keys_move_between_screens_and_quit() {
        let client = Docker::connect_with_local_defaults().unwrap();
        let status = DockerStatus {
            version: "29.1.3".into(),
            api: "1.52".into(),
        };
        let mut app = App::new(client, Vec::new(), status);
        assert_eq!(press(&mut app, KeyCode::Enter), Flow::Stay);
        assert_eq!(app.screen, Screen::Select);
        assert!(app.message.is_some());
        app.screen = Screen::Destination;
        assert_eq!(press(&mut app, KeyCode::Char('q')), Flow::Stay);
        assert!(app.dest_input.ends_with('q'));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.screen, Screen::Select);
        assert_eq!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
            ),
            Flow::Quit
        );
        assert_eq!(press(&mut app, KeyCode::Char('q')), Flow::Quit);
    }
}
