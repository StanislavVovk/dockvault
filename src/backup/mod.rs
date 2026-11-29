mod exec;
mod postgres;
pub(crate) mod preflight;
pub(crate) mod retention;
mod volumes;

pub(crate) use volumes::remove_leftover_helpers;

use crate::docker::{ContainerInfo, DataKind, Engine, Origin, ServiceKey};
pub(crate) use crate::names::{sanitize, unique_name};
use anyhow::Context;
use bollard::Docker;
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub(crate) enum Strategy {
    Postgres,
    Volumes(Vec<String>),
    Nothing,
}

impl Strategy {
    pub(crate) fn describe(&self) -> String {
        match self {
            Strategy::Postgres => "pg_dump all databases + globals".to_string(),
            Strategy::Volumes(v) => format!("tar {} volume(s)", v.len()),
            Strategy::Nothing => "nothing to back up".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Job {
    pub(crate) key: ServiceKey,
    pub(crate) folder: String,
    pub(crate) container_id: String,
    pub(crate) container_name: String,
    pub(crate) image: String,
    pub(crate) running: bool,
    pub(crate) origin: Origin,
    pub(crate) strategy: Strategy,
    pub(crate) warning: Option<String>,
}

pub(crate) fn plan(containers: &[ContainerInfo], selected: &HashSet<ServiceKey>) -> Vec<Job> {
    let mut seen = HashSet::new();
    let mut folders = HashSet::new();
    let mut jobs = Vec::new();
    for c in containers {
        let key = c.key();
        if !selected.contains(&key) || seen.contains(&key) {
            continue;
        }
        let chosen = containers
            .iter()
            .filter(|other| other.key() == key)
            .find(|other| other.is_running())
            .unwrap_or(c);
        seen.insert(key.clone());
        let mut job = job_for(&key, chosen);
        job.folder = unique_name(&job.folder, "", &mut folders);
        jobs.push(job);
    }
    jobs
}

fn job_for(key: &ServiceKey, c: &ContainerInfo) -> Job {
    let volumes: Vec<String> = c
        .mounts()
        .iter()
        .filter_map(|m| m.writable_volume())
        .map(String::from)
        .collect();

    let (strategy, mut warning) = match c.kind() {
        DataKind::Engine(Engine::Postgres) => (Strategy::Postgres, None),
        _ if volumes.is_empty() => (Strategy::Nothing, None),
        DataKind::Engine(engine) => (
            Strategy::Volumes(volumes),
            Some(format!(
                "hot copy of a running {} volume may be inconsistent",
                engine.label()
            )),
        ),
        _ => (Strategy::Volumes(volumes), None),
    };
    if matches!(strategy, Strategy::Postgres) && !c.is_running() {
        warning = Some("container is not running: start it first".to_string());
    }

    Job {
        key: key.clone(),
        folder: key.folder_name(),
        container_id: c.id().to_string(),
        container_name: c.name().to_string(),
        image: c.image().to_string(),
        running: c.is_running(),
        origin: c.origin().clone(),
        strategy,
        warning,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Outcome {
    pub(crate) bytes: u64,
    pub(crate) warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    Error(String),
    Cancelled,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Error(e) => f.write_str(e),
            Failure::Cancelled => f.write_str("cancelled"),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub(crate) type CancelSender = watch::Sender<bool>;
pub(crate) type CancelReceiver = watch::Receiver<bool>;

pub(crate) fn cancel_channel() -> (CancelSender, CancelReceiver) {
    watch::channel(false)
}

pub(crate) async fn cancelled(rx: &mut CancelReceiver) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[derive(Debug)]
pub(crate) enum Event {
    Started {
        job: usize,
        dir: PathBuf,
    },
    Log {
        job: usize,
        message: String,
    },
    Progress {
        job: usize,
        bytes: u64,
    },
    File {
        job: usize,
        name: String,
    },
    Done {
        job: usize,
        result: Result<Outcome, Failure>,
    },
    Finished,
}

pub(crate) struct Reporter {
    tx: UnboundedSender<Event>,
    job: usize,
    cancel: CancelReceiver,
}

impl Reporter {
    fn log(&self, message: String) {
        let _ = self.tx.send(Event::Log {
            job: self.job,
            message: strip_control(&message),
        });
    }

    fn progress(&self, bytes: u64) {
        let _ = self.tx.send(Event::Progress {
            job: self.job,
            bytes,
        });
    }

    fn set_file(&self, name: &str) {
        let _ = self.tx.send(Event::File {
            job: self.job,
            name: name.to_string(),
        });
    }

    fn cancel(&self) -> CancelReceiver {
        self.cancel.clone()
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct FileEntry {
    name: String,
    bytes: u64,
}

impl FileEntry {
    fn new(name: &str, bytes: u64) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            bytes,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Output {
    files: Vec<FileEntry>,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct Manifest<'a> {
    tool: &'a str,
    service: &'a str,
    container: &'a str,
    image: &'a str,
    strategy: String,
    started_at: String,
    finished_at: String,
    status: &'a str,
    files: &'a [FileEntry],
    warnings: &'a [String],
    error: Option<String>,
}

pub(crate) async fn run(
    client: Docker,
    jobs: Vec<Job>,
    dest: PathBuf,
    tx: UnboundedSender<Event>,
    cancel: CancelReceiver,
) {
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H%M%S").to_string();
    for (i, job) in jobs.iter().enumerate() {
        if *cancel.borrow() {
            let _ = tx.send(Event::Done {
                job: i,
                result: Err(Failure::Cancelled),
            });
            continue;
        }
        let report = Reporter {
            tx: tx.clone(),
            job: i,
            cancel: cancel.clone(),
        };
        let dir = dest.join(format!("{}_backup_{stamp}", job.folder));
        let _ = tx.send(Event::Started {
            job: i,
            dir: dir.clone(),
        });

        let result = run_with_manifest(&client, job, &dir, &report).await;
        let _ = tx.send(Event::Done {
            job: i,
            result: result.map_err(|e| {
                if e.is::<Cancelled>() {
                    Failure::Cancelled
                } else {
                    Failure::Error(strip_control(&format!("{e:#}")))
                }
            }),
        });
    }
    let _ = tx.send(Event::Finished);
}

async fn run_with_manifest(
    client: &Docker,
    job: &Job,
    dir: &Path,
    report: &Reporter,
) -> anyhow::Result<Outcome> {
    create_private_dir(dir).await?;

    let started_at = chrono::Local::now().to_rfc3339();
    let outcome = run_job(client, job, dir, report).await;
    let finished_at = chrono::Local::now().to_rfc3339();

    let was_cancelled = outcome.as_ref().is_err_and(|e| e.is::<Cancelled>());
    let (output, error) = match outcome {
        Ok(output) => (output, None),
        Err(e) => (Output::default(), Some(format!("{e:#}"))),
    };
    for warning in &output.warnings {
        report.log(format!("! {warning}"));
    }
    let status = match (&error, output.warnings.is_empty()) {
        (Some(_), _) if was_cancelled => "cancelled",
        (Some(_), _) => "failed",
        (None, true) => "ok",
        (None, false) => "partial",
    };
    let manifest = Manifest {
        tool: concat!("infra-checker ", env!("CARGO_PKG_VERSION")),
        service: &job.folder,
        container: &job.container_name,
        image: &job.image,
        strategy: job.strategy.describe(),
        started_at,
        finished_at,
        status,
        files: &output.files,
        warnings: &output.warnings,
        error: error.clone(),
    };
    write_manifest(dir, &manifest)
        .await
        .context("cannot write manifest.json")?;

    match error {
        Some(_) if was_cancelled => Err(Cancelled.into()),
        Some(e) => anyhow::bail!(e),
        None => Ok(Outcome {
            bytes: output.files.iter().map(|f| f.bytes).sum(),
            warnings: output.warnings,
        }),
    }
}

async fn run_job(
    client: &Docker,
    job: &Job,
    dir: &Path,
    report: &Reporter,
) -> anyhow::Result<Output> {
    match &job.strategy {
        Strategy::Postgres => {
            if !job.running {
                anyhow::bail!("container {} is not running", job.container_name);
            }
            postgres::backup(client, &job.container_id, dir, report).await
        }
        Strategy::Volumes(names) => volumes::backup(client, names, dir, report).await,
        Strategy::Nothing => {
            report.log("nothing to back up".to_string());
            Ok(Output::default())
        }
    }
}

async fn write_manifest(dir: &Path, manifest: &Manifest<'_>) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let json = serde_json::to_vec_pretty(manifest)?;
    let mut file = create_private_file(&dir.join("manifest.json")).await?;
    file.write_all(&json).await?;
    file.sync_all().await?;
    Ok(())
}

pub(crate) async fn create_private_dir(path: &Path) -> anyhow::Result<()> {
    tokio::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .await
        .with_context(|| format!("cannot create {}", path.display()))
}

pub(crate) async fn create_private_file(path: &Path) -> anyhow::Result<tokio::fs::File> {
    tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await
        .with_context(|| format!("cannot create {}", path.display()))
}

pub(crate) fn strip_control(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect()
}

pub(crate) fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::{MountInfo, MountKind};

    fn mount(kind: MountKind, rw: bool) -> MountInfo {
        MountInfo {
            kind,
            destination: "/data".to_string(),
            rw,
        }
    }

    fn vol(name: &str) -> MountKind {
        MountKind::Volume {
            name: name.to_string(),
        }
    }

    fn standalone(
        name: &str,
        kind: DataKind,
        mounts: Vec<MountInfo>,
        running: bool,
    ) -> ContainerInfo {
        ContainerInfo::for_test(name, Origin::Standalone, kind, mounts, running)
    }

    fn select(containers: &[ContainerInfo]) -> HashSet<ServiceKey> {
        containers.iter().map(ContainerInfo::key).collect()
    }

    #[test]
    fn postgres_running_and_stopped() {
        let cs = vec![
            standalone("pg", DataKind::Engine(Engine::Postgres), Vec::new(), true),
            standalone("old", DataKind::Engine(Engine::Postgres), Vec::new(), false),
        ];
        let jobs = plan(&cs, &select(&cs));
        assert!(matches!(jobs[0].strategy, Strategy::Postgres));
        assert!(jobs[0].warning.is_none());
        assert!(matches!(jobs[1].strategy, Strategy::Postgres));
        assert!(jobs[1].warning.as_deref().unwrap().contains("not running"));
    }

    #[test]
    fn only_named_writable_volumes_are_taken() {
        let cs = vec![standalone(
            "app",
            DataKind::Volumes,
            vec![
                mount(vol("a"), true),
                mount(vol("b"), false),
                mount(
                    MountKind::Bind {
                        source: "/srv".into(),
                    },
                    true,
                ),
                mount(MountKind::Other("tmpfs".into()), true),
            ],
            true,
        )];
        let jobs = plan(&cs, &select(&cs));
        assert!(matches!(&jobs[0].strategy, Strategy::Volumes(v) if v == &vec!["a".to_string()]));
    }

    #[test]
    fn db_volume_copy_warns_and_stateless_has_nothing() {
        let cs = vec![
            standalone(
                "redis",
                DataKind::Engine(Engine::Redis),
                vec![mount(vol("r"), true)],
                true,
            ),
            standalone("web", DataKind::Stateless, Vec::new(), true),
        ];
        let jobs = plan(&cs, &select(&cs));
        assert!(jobs[0].warning.as_deref().unwrap().contains("hot copy"));
        assert!(matches!(jobs[1].strategy, Strategy::Nothing));
    }

    #[test]
    fn running_task_is_preferred_and_one_job_per_service() {
        let swarm = |name: &str, running| {
            ContainerInfo::for_test(
                name,
                Origin::Swarm {
                    stack: Some("st".into()),
                    service: "st_db".into(),
                },
                DataKind::Engine(Engine::Postgres),
                Vec::new(),
                running,
            )
        };
        let cs = vec![swarm("st_db.1.old", false), swarm("st_db.1.new", true)];
        let jobs = plan(&cs, &select(&cs));
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].container_name, "st_db.1.new");
    }

    #[test]
    fn colliding_folders_get_suffixes_and_unselected_are_skipped() {
        let cs = vec![
            standalone("x.y", DataKind::Stateless, Vec::new(), true),
            standalone("x_y", DataKind::Stateless, Vec::new(), true),
            standalone("other", DataKind::Stateless, Vec::new(), true),
        ];
        let selected: HashSet<ServiceKey> = cs[..2].iter().map(ContainerInfo::key).collect();
        let folders: Vec<String> = plan(&cs, &selected).into_iter().map(|j| j.folder).collect();
        assert_eq!(folders, vec!["x.y".to_string(), "x_y".to_string()]);

        let cs = vec![
            standalone("a/b", DataKind::Stateless, Vec::new(), true),
            standalone("a_b", DataKind::Stateless, Vec::new(), true),
        ];
        let folders: Vec<String> = plan(&cs, &select(&cs))
            .into_iter()
            .map(|j| j.folder)
            .collect();
        assert_eq!(folders, vec!["a_b".to_string(), "a_b-2".to_string()]);
        assert!(plan(&cs, &HashSet::new()).is_empty());
    }

    #[test]
    fn strip_control_removes_escapes() {
        assert_eq!(strip_control("a\x1b[2Jb"), "a [2Jb");
        assert_eq!(strip_control("line1\nline2"), "line1\nline2");
    }

    #[test]
    fn human_bytes_picks_unit() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(human_bytes(u64::MAX), "16777216.0 TB");
    }
}
