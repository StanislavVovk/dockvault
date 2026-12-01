mod history;
mod keys;
mod review;
mod run_state;

pub(crate) use history::HistoryState;
pub(crate) use keys::run;
pub(crate) use review::ReviewState;
pub(crate) use run_state::{JobStatus, JobView, RunState};

use crate::backup::preflight::{JobPreview, Preflight, Refreshed};
use crate::backup::{self, CancelSender, Event, Failure, Job, Outcome};
use crate::docker::{ContainerInfo, DataKind, DockerStatus, ServiceKey};
use crate::ui;
use bollard::Docker;
use ratatui::crossterm::event::{self, Event as TermEvent, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::widgets::TableState;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::sync::oneshot;

const DEFAULT_DEST: &str = "~/backups";
const TICK: Duration = Duration::from_millis(100);
const LOG_LIMIT: usize = 500;
const TASK_DIED: &str = "the backup task stopped unexpectedly";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Screen {
    Select,
    Destination,
    Review,
    Progress,
    Summary,
    History,
}

impl Screen {
    pub(crate) fn step(self) -> u8 {
        match self {
            Screen::Select => 1,
            Screen::Destination => 2,
            Screen::Review => 3,
            Screen::Progress => 4,
            Screen::Summary => 5,
            Screen::History => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    Data,
    WithVolumes,
    All,
}

impl View {
    fn next(self) -> View {
        match self {
            View::Data => View::WithVolumes,
            View::WithVolumes => View::All,
            View::All => View::Data,
        }
    }

    fn shows(self, c: &ContainerInfo) -> bool {
        match self {
            View::Data => matches!(c.kind(), DataKind::Engine(_)),
            View::WithVolumes => !c.is_stateless(),
            View::All => true,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            View::Data => "databases & storage",
            View::WithVolumes => "+ volumes",
            View::All => "all",
        }
    }

    pub(crate) fn next_hint(self) -> &'static str {
        match self {
            View::Data => "show volumes",
            View::WithVolumes => "show all",
            View::All => "databases only",
        }
    }
}

pub(crate) struct App {
    client: Docker,
    containers: Vec<ContainerInfo>,
    table_state: TableState,
    view: View,
    show_details: bool,
    docker: DockerStatus,
    selected: HashSet<ServiceKey>,
    screen: Screen,
    dest_input: String,
    message: Option<String>,
    review: Option<ReviewState>,
    run: Option<RunState>,
    parallel: usize,
    profile_input: Option<String>,
    history: Option<HistoryState>,
}

impl App {
    pub(crate) fn new(client: Docker, containers: Vec<ContainerInfo>, docker: DockerStatus) -> App {
        let mut app = App {
            client,
            containers,
            table_state: TableState::default(),
            view: View::Data,
            show_details: true,
            docker,
            selected: HashSet::new(),
            screen: Screen::Select,
            dest_input: DEFAULT_DEST.to_string(),
            message: None,
            review: None,
            run: None,
            parallel: 1,
            profile_input: None,
            history: None,
        };
        app.table_state
            .select((!app.visible().is_empty()).then_some(0));
        app
    }

    pub(crate) fn table_state_mut(&mut self) -> &mut TableState {
        &mut self.table_state
    }

    pub(crate) fn total(&self) -> usize {
        self.services().len()
    }

    pub(crate) fn show_details(&self) -> bool {
        self.show_details
    }

    pub(crate) fn view(&self) -> View {
        self.view
    }

    pub(crate) fn docker(&self) -> &DockerStatus {
        &self.docker
    }

    pub(crate) fn screen(&self) -> Screen {
        self.screen
    }

    pub(crate) fn dest_input(&self) -> &str {
        &self.dest_input
    }

    pub(crate) fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    pub(crate) fn review_state(&self) -> Option<&ReviewState> {
        self.review.as_ref()
    }

    pub(crate) fn run_state(&self) -> Option<&RunState> {
        self.run.as_ref()
    }

    pub(crate) fn is_selected(&self, c: &ContainerInfo) -> bool {
        self.selected.contains(&c.key())
    }

    pub(crate) fn selected_count(&self) -> usize {
        self.selected.len()
    }

    pub(crate) fn selected_container(&self) -> Option<&ContainerInfo> {
        self.table_state
            .selected()
            .and_then(|i| self.visible().get(i).copied())
    }

    fn services(&self) -> Vec<&ContainerInfo> {
        let mut sorted: Vec<&ContainerInfo> = self.containers.iter().collect();
        sorted.sort_by_cached_key(|c| (c.sort_rank(), c.display_name(), !c.is_running()));
        let mut seen = HashSet::new();
        sorted.retain(|c| seen.insert(c.key()));
        sorted
    }

    pub(crate) fn visible(&self) -> Vec<&ContainerInfo> {
        self.services()
            .into_iter()
            .filter(|c| self.view.shows(c))
            .collect()
    }

    pub(crate) fn plan(&self) -> Vec<Job> {
        backup::plan(&self.containers, &self.selected)
    }

    pub(crate) fn dest_path(&self) -> PathBuf {
        expand_home(self.dest_input.trim())
    }

    fn visible_len(&self) -> Option<usize> {
        let len = self.visible().len();
        (len != 0).then_some(len)
    }

    fn next(&mut self) {
        let Some(len) = self.visible_len() else {
            return;
        };
        let i = self.table_state.selected().unwrap_or(0);
        self.table_state.select(Some((i + 1) % len));
    }

    fn prev(&mut self) {
        let Some(len) = self.visible_len() else {
            return;
        };
        let i = self.table_state.selected().unwrap_or(0);
        self.table_state
            .select(Some(if i == 0 { len - 1 } else { i - 1 }));
    }

    fn toggle_all(&mut self) {
        self.view = self.view.next();
        self.table_state
            .select((!self.visible().is_empty()).then_some(0));
    }

    fn toggle_details(&mut self) {
        self.show_details = !self.show_details;
    }

    fn toggle_selected(&mut self) {
        let Some(key) = self.selected_container().map(ContainerInfo::key) else {
            return;
        };
        if !self.selected.remove(&key) {
            self.selected.insert(key);
        }
    }

    fn open_destination(&mut self) {
        if self.selected.is_empty() {
            self.message = Some("select at least one service with space".to_string());
            return;
        }
        self.screen = Screen::Destination;
    }

    fn drain_events(&mut self) {
        if let Some(h) = self.history.as_mut()
            && let Some(rx) = h.rx.as_ref()
            && let Ok((dir, result)) = rx.try_recv()
        {
            h.checks.insert(dir, result);
            h.checking = None;
            h.rx = None;
        }
        let mut fresh_containers = None;
        if let Some(review) = self.review.as_mut()
            && let Some(rx) = review.rx.as_mut()
        {
            match rx.try_recv() {
                Ok(refreshed) => {
                    review.rx = None;
                    review.preflight = Some(refreshed.preflight);
                    review.cursor = review.cursor.min(review.len().saturating_sub(1));
                    fresh_containers = refreshed.containers;
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => {
                    review.rx = None;
                    review.preflight = Some(Preflight::failed(
                        "preflight stopped unexpectedly, press p to run it again",
                        review.pending.clone(),
                    ));
                }
            }
        }
        if let Some(containers) = fresh_containers {
            self.containers = containers;
            let len = self.visible().len();
            let cursor = self.table_state.selected().unwrap_or(0);
            self.table_state
                .select((len > 0).then(|| cursor.min(len - 1)));
        }

        let Some(run) = self.run.as_mut() else {
            return;
        };
        if run.finished {
            return;
        }
        loop {
            match run.rx.try_recv() {
                Ok(event) => run.apply(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    run.finish();
                    break;
                }
            }
        }
        run.elapsed = run.elapsed_before + run.started.elapsed();
        if run.finished {
            self.screen = Screen::Summary;
            self.message = None;
        }
    }
}

fn step_cursor(cursor: usize, len: usize, down: bool) -> usize {
    if len == 0 {
        0
    } else if down {
        (cursor + 1) % len
    } else if cursor == 0 {
        len - 1
    } else {
        cursor - 1
    }
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    if path == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home);
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_job(name: &str) -> Job {
        Job {
            key: ServiceKey::Standalone {
                name: name.to_string(),
            },
            folder: name.to_string(),
            container_id: name.to_string(),
            container_name: name.to_string(),
            image: "x".to_string(),
            running: true,
            origin: crate::docker::Origin::Standalone,
            strategy: backup::Strategy::Nothing,
            warning: None,
        }
    }

    fn test_run(names: &[&str]) -> (RunState, tokio::sync::mpsc::UnboundedSender<Event>) {
        let (tx, rx) = unbounded_channel();
        let (cancel, _) = backup::cancel_channel();
        let run = RunState {
            dest: PathBuf::from("."),
            jobs: names
                .iter()
                .map(|n| JobView {
                    job: test_job(n),
                    est_bytes: None,
                    status: JobStatus::Waiting,
                })
                .collect(),
            log: Vec::new(),
            finished: false,
            cancelling: false,
            started: Instant::now(),
            elapsed_before: Duration::ZERO,
            elapsed: Duration::ZERO,
            cursor: 0,
            index_map: (0..names.len()).collect(),
            rx,
            cancel,
        };
        (run, tx)
    }

    fn drain(run: &mut RunState) {
        loop {
            match run.rx.try_recv() {
                Ok(event) => run.apply(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    run.finish();
                    break;
                }
            }
        }
    }

    #[tokio::test]
    async fn events_drive_job_status() {
        let (mut run, tx) = test_run(&["a", "b", "c"]);
        tx.send(Event::Started {
            job: 0,
            dir: PathBuf::from("d0"),
        })
        .unwrap();
        tx.send(Event::Progress { job: 0, bytes: 42 }).unwrap();
        tx.send(Event::File {
            job: 0,
            name: "x.dump".into(),
        })
        .unwrap();
        drain(&mut run);
        assert_eq!(run.jobs[0].bytes(), 42);
        assert_eq!(run.jobs[0].file(), Some("x.dump"));

        tx.send(Event::Done {
            job: 0,
            result: Ok(Outcome {
                bytes: 42,
                warnings: Vec::new(),
            }),
        })
        .unwrap();
        tx.send(Event::Started {
            job: 1,
            dir: PathBuf::from("d1"),
        })
        .unwrap();
        tx.send(Event::Done {
            job: 1,
            result: Err(Failure::Error("boom".into())),
        })
        .unwrap();
        tx.send(Event::Done {
            job: 2,
            result: Err(Failure::Cancelled),
        })
        .unwrap();
        tx.send(Event::Finished).unwrap();
        drain(&mut run);

        assert!(run.finished);
        assert_eq!(run.ok_count(), 1);
        assert_eq!(run.failed_count(), 1);
        assert_eq!(run.cancelled_count(), 1);
        assert_eq!(run.written_bytes(), 42);
        assert_eq!(run.jobs[1].dir(), Some(Path::new("d1")));
        assert_eq!(run.cursor, 1);
    }

    #[tokio::test]
    async fn dead_backup_task_ends_the_run() {
        let (mut run, tx) = test_run(&["a"]);
        tx.send(Event::Started {
            job: 0,
            dir: PathBuf::from("d"),
        })
        .unwrap();
        drop(tx);
        drain(&mut run);
        assert!(run.finished);
        assert!(
            matches!(&run.jobs[0].status, JobStatus::Failed { error, .. } if error == TASK_DIED)
        );
    }

    #[tokio::test]
    async fn retried_events_map_to_original_rows() {
        let (mut run, _tx) = test_run(&["a", "b", "c"]);
        let (tx2, rx2) = unbounded_channel();
        run.index_map = vec![2];
        run.rx = rx2;
        tx2.send(Event::Started {
            job: 0,
            dir: PathBuf::from("retry"),
        })
        .unwrap();
        drain(&mut run);
        assert!(matches!(run.jobs[2].status, JobStatus::Running { .. }));
        assert!(matches!(run.jobs[0].status, JobStatus::Waiting));
    }

    #[tokio::test]
    async fn views_dedupe_and_sort() {
        use crate::docker::{Engine, MountInfo, MountKind, Origin};
        let vol = || {
            vec![MountInfo {
                kind: MountKind::Volume { name: "v".into() },
                destination: "/d".into(),
                rw: true,
            }]
        };
        let swarm_pg = |name: &str, running| {
            ContainerInfo::for_test(
                name,
                Origin::Swarm {
                    stack: Some("mc".into()),
                    service: "mc_postgres".into(),
                },
                DataKind::Engine(Engine::Postgres),
                Vec::new(),
                running,
            )
        };
        let containers = vec![
            ContainerInfo::for_test(
                "web",
                Origin::Standalone,
                DataKind::Stateless,
                Vec::new(),
                true,
            ),
            ContainerInfo::for_test(
                "grafana",
                Origin::Standalone,
                DataKind::Volumes,
                vol(),
                true,
            ),
            ContainerInfo::for_test(
                "cache",
                Origin::Standalone,
                DataKind::Engine(Engine::Redis),
                Vec::new(),
                true,
            ),
            swarm_pg("mc_postgres.1.old", false),
            swarm_pg("mc_postgres.1.new", true),
        ];
        let client = Docker::connect_with_local_defaults().unwrap();
        let status = DockerStatus {
            version: "x".into(),
            api: "x".into(),
        };
        let mut app = App::new(client, containers, status);

        let names = |app: &App| -> Vec<String> {
            app.visible().iter().map(|c| c.name().to_string()).collect()
        };
        assert_eq!(app.total(), 4);
        assert_eq!(names(&app), vec!["mc_postgres.1.new", "cache"]);
        app.toggle_all();
        assert_eq!(names(&app), vec!["mc_postgres.1.new", "cache", "grafana"]);
        app.toggle_all();
        assert_eq!(app.visible().len(), 4);
        app.toggle_all();
        assert_eq!(app.view(), View::Data);
    }

    #[test]
    fn cursor_wraps() {
        assert_eq!(step_cursor(2, 3, true), 0);
        assert_eq!(step_cursor(0, 3, false), 2);
        assert_eq!(step_cursor(0, 0, true), 0);
    }

    #[test]
    fn expand_home_replaces_tilde() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            expand_home("~/backups"),
            PathBuf::from(&home).join("backups")
        );
        assert_eq!(expand_home("~"), PathBuf::from(&home));
        assert_eq!(expand_home("/tmp/x"), PathBuf::from("/tmp/x"));
    }

    #[test]
    fn steps_follow_the_design() {
        let steps: Vec<u8> = [
            Screen::Select,
            Screen::Destination,
            Screen::Review,
            Screen::Progress,
            Screen::Summary,
        ]
        .iter()
        .map(|s| s.step())
        .collect();
        assert_eq!(steps, vec![1, 2, 3, 4, 5]);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a local Docker daemon and the ic-e2e-* test containers"]
    async fn screens_render_with_real_docker() {
        use ratatui::{Terminal, backend::TestBackend};

        let client = Docker::connect_with_local_defaults().unwrap();
        let status = crate::docker::check_health(&client).await.unwrap();
        let containers = crate::docker::get_containers(&client).await.unwrap();
        let mut app = App::new(client, containers, status);
        let mut terminal = Terminal::new(TestBackend::new(150, 26)).unwrap();
        let mut show = |app: &mut App, title: &str| {
            terminal.draw(|f| ui::render(f, app)).unwrap();
            println!("===== {title}\n{}", terminal.backend());
        };
        async fn wait(app: &mut App, done: impl Fn(&App) -> bool) {
            for _ in 0..600 {
                app.drain_events();
                if done(app) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("timed out");
        }

        for name in ["ic-e2e-pg", "ic-e2e-files", "ic-e2e-stopped"] {
            for _ in 0..app.visible().len() {
                if app.selected_container().map(|c| c.name()) == Some(name) {
                    app.toggle_selected();
                    break;
                }
                app.next();
            }
        }
        app.open_destination();
        app.dest_input = "target/e2e-tui".to_string();
        app.open_review();
        let stopped = app
            .review_state()
            .unwrap()
            .rows()
            .iter()
            .position(|(j, _)| j.container_name == "ic-e2e-stopped")
            .unwrap();
        app.review.as_mut().unwrap().cursor = stopped;
        app.skip_job();
        wait(&mut app, |a| a.review_state().unwrap().preflight.is_some()).await;
        show(&mut app, "3 review after skip");
        let preflight = app.review_state().unwrap().preflight.as_ref().unwrap();
        assert_eq!(preflight.items.len(), 2);
        assert!(!preflight.has_failures());

        app.start_from_review();
        wait(&mut app, |a| a.screen() == Screen::Summary).await;
        show(&mut app, "5 summary");
        assert_eq!(app.run_state().unwrap().failed_count(), 0);

        app.run.as_mut().unwrap().jobs[0].status = JobStatus::Failed {
            dir: None,
            took: None,
            error: "simulated".into(),
        };
        app.retry_failed();
        assert!(app.cancel_run());
        wait(&mut app, |a| a.screen() == Screen::Summary).await;
        show(&mut app, "5 summary after a cancelled retry");
        let run = app.run_state().unwrap();
        assert_eq!(run.jobs.len(), 2);
        assert_eq!(run.ok_count() + run.cancelled_count(), 2);
    }
}

#[cfg(test)]
mod screen_preview {
    use super::*;
    use crate::docker::{Engine, MountInfo, MountKind, Origin};

    #[tokio::test]
    #[ignore = "prints a preview of the select screen"]
    async fn preview_select_screen() {
        use ratatui::{Terminal, backend::TestBackend};
        let vol = || {
            vec![MountInfo {
                kind: MountKind::Volume { name: "v".into() },
                destination: "/d".into(),
                rw: true,
            }]
        };
        let compose = |p: &str, s: &str| Origin::Compose {
            project: p.into(),
            service: s.into(),
        };
        let swarm = |st: Option<&str>, s: &str| Origin::Swarm {
            stack: st.map(String::from),
            service: s.into(),
        };
        let pg = DataKind::Engine(Engine::Postgres);
        let mut cs = vec![
            ContainerInfo::for_test(
                "mc_redmine-db-1",
                compose("mc_redmine", "db"),
                pg,
                Vec::new(),
                true,
            ),
            ContainerInfo::for_test(
                "mc_ai_pm-minio-1",
                compose("mc_ai_pm", "minio"),
                DataKind::Engine(Engine::MinIo),
                Vec::new(),
                true,
            ),
            ContainerInfo::for_test(
                "mc_postgres.1.24nvispu",
                swarm(Some("mc"), "mc_postgres"),
                DataKind::Engine(Engine::Postgres),
                Vec::new(),
                true,
            ),
            ContainerInfo::for_test(
                "dokploy-postgres.1.11s",
                swarm(None, "dokploy-postgres"),
                DataKind::Engine(Engine::Postgres),
                Vec::new(),
                true,
            ),
            ContainerInfo::for_test(
                "mc_redis.1.4lruo8x3s94",
                swarm(Some("mc"), "mc_redis"),
                DataKind::Engine(Engine::Redis),
                Vec::new(),
                true,
            ),
            ContainerInfo::for_test(
                "kiwi_db",
                compose("kiwi", "db"),
                DataKind::Engine(Engine::MySql),
                Vec::new(),
                true,
            ),
            ContainerInfo::for_test(
                "mate-cube-postgres",
                compose("mc_manager_system", "postgres"),
                DataKind::Engine(Engine::Postgres),
                Vec::new(),
                true,
            ),
            ContainerInfo::for_test(
                "mc_qa_agent-grafana-1",
                compose("mc_qa_agent", "grafana"),
                DataKind::Volumes,
                vol(),
                true,
            ),
            ContainerInfo::for_test(
                "uptime-kuma",
                compose("uptime-kuma", "uptime-kuma"),
                DataKind::Volumes,
                vol(),
                true,
            ),
            ContainerInfo::for_test(
                "portainer",
                Origin::Standalone,
                DataKind::Volumes,
                vol(),
                true,
            ),
        ];
        let images = [
            (
                3,
                "postgres:16@sha256:71e27bf60b70bded003791b5573f8b8083656",
            ),
            (
                6,
                "sha256:667495ca2ac33180ad3690178da1bf274f481d0c43849d4c1",
            ),
        ];
        let cs: Vec<ContainerInfo> = cs
            .drain(..)
            .enumerate()
            .map(|(i, c)| match images.iter().find(|(at, _)| *at == i) {
                Some((_, image)) => c.with_image(image),
                None => c,
            })
            .collect();
        let client = Docker::connect_with_local_defaults().unwrap();
        let status = DockerStatus {
            version: "29.1.3".into(),
            api: "1.52".into(),
        };
        let mut app = App::new(client, cs, status);
        app.toggle_selected();
        let mut terminal = Terminal::new(TestBackend::new(140, 16)).unwrap();
        terminal.draw(|f| ui::render(f, &mut app)).unwrap();
        println!("{}", terminal.backend());
    }

    #[tokio::test]
    async fn history_screen_lists_and_verifies_backups() {
        use ratatui::{Terminal, backend::TestBackend};
        let dest = std::env::temp_dir().join(format!("ic-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);
        for (name, status) in [
            ("shop_db_backup_2026-11-29_030000", "ok"),
            ("shop_db_backup_2026-11-30_030000", "failed"),
        ] {
            let dir = dest.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("manifest.json"),
                format!(r#"{{"service":"shop_db","strategy":"pg_dump all databases + globals","status":"{status}","files":[]}}"#),
            )
            .unwrap();
        }
        let client = Docker::connect_with_local_defaults().unwrap();
        let status = DockerStatus {
            version: "29.1.3".into(),
            api: "1.52".into(),
        };
        let mut app = App::new(client, Vec::new(), status);
        app.dest_input = dest.display().to_string();
        app.open_history();
        assert_eq!(app.screen, Screen::History);
        let h = app.history_state().unwrap();
        assert_eq!(h.entries.len(), 2);
        assert_eq!(h.entries[0].status, "failed");
        app.history_move(true);
        app.verify_selected();
        for _ in 0..50 {
            app.drain_events();
            if app.history_state().unwrap().checking.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut terminal = Terminal::new(TestBackend::new(130, 12)).unwrap();
        terminal.draw(|f| ui::render(f, &mut app)).unwrap();
        let screen = format!("{}", terminal.backend());
        println!("{screen}");
        assert!(screen.contains("2026-11-29 03:00"));
        assert!(screen.contains("✓ verified"));
        assert!(screen.contains("✗ failed"));
        std::fs::remove_dir_all(&dest).unwrap();
    }
}
