mod exec;
pub(crate) mod helper;
pub(crate) mod minio;
mod mongo;
mod mysql;
pub(crate) mod offsite;
mod postgres;
pub(crate) mod preflight;
pub(crate) mod redis;
pub(crate) mod restore;
pub(crate) mod retention;
mod service_config;
pub(crate) mod verify;
mod volumes;

pub(crate) use helper::remove_leftover_helpers;

use crate::docker::{ContainerInfo, DataKind, Engine, MountKind, Origin, ServiceKey};
pub(crate) use crate::names::{sanitize, unique_name};
use anyhow::Context;
use bollard::Docker;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub(crate) enum Strategy {
    Postgres,
    MySql,
    Mongo,
    Redis,
    MinIo(Vec<String>),
    Volumes(Vec<String>),
    Nothing,
}

impl Strategy {
    pub(crate) fn needs_running(&self) -> bool {
        matches!(
            self,
            Strategy::Postgres
                | Strategy::MySql
                | Strategy::Mongo
                | Strategy::Redis
                | Strategy::MinIo(_)
        )
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Strategy::Postgres => "postgres",
            Strategy::MySql => "mysql",
            Strategy::Mongo => "mongo",
            Strategy::Redis => "redis",
            Strategy::MinIo(_) => "minio",
            Strategy::Volumes(_) => "volumes",
            Strategy::Nothing => "nothing",
        }
    }

    pub(crate) fn describe(&self) -> String {
        match self {
            Strategy::Postgres => "pg_dump all databases + globals".to_string(),
            Strategy::MySql => "mysqldump all databases".to_string(),
            Strategy::Mongo => "mongodump all databases".to_string(),
            Strategy::Redis => "redis BGSAVE snapshot".to_string(),
            Strategy::MinIo(_) => "minio object mirror".to_string(),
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

const SYSTEM_PATHS: [&str; 10] = [
    "/", "/etc", "/proc", "/sys", "/dev", "/run", "/var/run", "/boot", "/root", "/home",
];

pub(crate) fn data_bind(source: &str) -> bool {
    let path = Path::new(source);
    let trimmed = source.trim_end_matches('/');
    let trimmed = if trimmed.is_empty() { "/" } else { trimmed };
    path.is_absolute()
        && !path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        && !SYSTEM_PATHS.contains(&trimmed)
        && !["/proc/", "/sys/", "/dev/", "/run/", "/var/run/", "/etc/"]
            .iter()
            .any(|p| source.starts_with(p))
        && (crate::target::is_remote() || path.is_dir())
}

pub(crate) fn add_binds(jobs: &mut [Job], containers: &[ContainerInfo]) {
    for job in jobs.iter_mut() {
        let Some(c) = containers.iter().find(|c| c.id() == job.container_id) else {
            continue;
        };
        let binds: Vec<String> = c
            .mounts()
            .iter()
            .filter(|m| m.rw)
            .filter_map(|m| match &m.kind {
                MountKind::Bind { source } if data_bind(source) => Some(source.clone()),
                _ => None,
            })
            .collect();
        if binds.is_empty() {
            continue;
        }
        match &mut job.strategy {
            Strategy::Volumes(sources) => sources.extend(binds),
            Strategy::Nothing => job.strategy = Strategy::Volumes(binds),
            _ => {}
        }
    }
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
        DataKind::Engine(Engine::MySql) => (Strategy::MySql, None),
        DataKind::Engine(Engine::MongoDb) => (Strategy::Mongo, None),
        DataKind::Engine(Engine::Redis) => (Strategy::Redis, None),
        DataKind::Engine(Engine::MinIo) if !crate::target::is_remote() => {
            (Strategy::MinIo(volumes.clone()), None)
        }
        DataKind::Engine(Engine::MinIo) if !volumes.is_empty() => (
            Strategy::Volumes(volumes),
            Some(
                "remote host: the MinIO volume is copied while it runs; \
                 run dockvault on that host for the object mirror"
                    .to_string(),
            ),
        ),
        _ if volumes.is_empty() => (Strategy::Nothing, None),
        _ => (Strategy::Volumes(volumes), None),
    };
    if strategy.needs_running() && !c.is_running() {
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

pub(crate) async fn with_cancel<T>(
    mut cancel: CancelReceiver,
    work: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::select! {
        result = work => result,
        _ = cancelled(&mut cancel) => Err(Cancelled.into()),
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
        tracing::debug!(event = "step", job = self.job, message = %strip_control(&message));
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
    pub(crate) name: String,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<String>,
}

impl FileEntry {
    fn new(name: &str, written: &exec::Written) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            bytes: written.bytes,
            sha256: written.sha256.clone(),
            source: None,
        }
    }

    fn from(mut self, source: &str) -> FileEntry {
        self.source = Some(source.to_string());
        self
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
    kind: &'static str,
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
    parallel: usize,
) {
    use futures_util::StreamExt;
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H%M%S").to_string();
    let work = jobs.iter().enumerate().map(|(i, job)| {
        let client = &client;
        let tx = &tx;
        let cancel = &cancel;
        let dest = &dest;
        let stamp = &stamp;
        async move { run_one(client, i, job, dest, stamp, tx, cancel).await }
    });
    futures_util::stream::iter(work)
        .for_each_concurrent(parallel.max(1), |f| f)
        .await;
    let _ = tx.send(Event::Finished);
}

async fn run_one(
    client: &Docker,
    i: usize,
    job: &Job,
    dest: &Path,
    stamp: &str,
    tx: &UnboundedSender<Event>,
    cancel: &CancelReceiver,
) {
    {
        if *cancel.borrow() {
            let _ = tx.send(Event::Done {
                job: i,
                result: Err(Failure::Cancelled),
            });
            return;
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

        let started = std::time::Instant::now();
        let result = run_with_manifest(client, job, &dir, &report).await;
        let seconds = started.elapsed().as_secs_f64();
        match &result {
            Ok(outcome) => tracing::info!(
                event = "backup_done",
                host = crate::target::label(),
                service = %job.folder,
                strategy = %job.strategy.describe(),
                dir = %dir.display(),
                status = if outcome.warnings.is_empty() { "ok" } else { "partial" },
                bytes = outcome.bytes,
                seconds,
                warnings = outcome.warnings.len(),
            ),
            Err(e) => tracing::warn!(
                event = "backup_done",
                host = crate::target::label(),
                service = %job.folder,
                strategy = %job.strategy.describe(),
                dir = %dir.display(),
                status = if e.is::<Cancelled>() { "cancelled" } else { "failed" },
                seconds,
                error = %strip_control(&format!("{e:#}")),
            ),
        }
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
    if let Err(e) = service_config::write(client, &job.container_id, dir).await {
        report.log(format!("! service.json not written: {e:#}"));
    }
    let finished_at = chrono::Local::now().to_rfc3339();

    let outcome = outcome.and_then(|output| {
        let files: Vec<verify::ManifestFile> = output
            .files
            .iter()
            .map(|f| verify::ManifestFile {
                name: f.name.clone(),
                bytes: f.bytes,
                sha256: None,
                source: None,
            })
            .collect();
        let problems = verify::check_files(dir, job.strategy.kind(), &files);
        if problems.is_empty() {
            if !files.is_empty() {
                report.log(format!("verified {} file(s) ✓", files.len()));
            }
            Ok(output)
        } else {
            anyhow::bail!("verification failed: {}", problems.join("; "))
        }
    });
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
        tool: concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION")),
        service: &job.folder,
        container: &job.container_name,
        image: &job.image,
        kind: job.strategy.kind(),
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
        _ if job.strategy.needs_running() && !job.running => {
            anyhow::bail!("container {} is not running", job.container_name)
        }
        Strategy::Postgres => postgres::backup(client, &job.container_id, dir, report).await,
        Strategy::MySql => mysql::backup(client, &job.container_id, dir, report).await,
        Strategy::Mongo => mongo::backup(client, &job.container_id, dir, report).await,
        Strategy::Redis => redis::backup(client, &job.container_id, dir, report).await,
        Strategy::MinIo(_) => {
            minio::backup(client, &job.container_id, &job.folder, dir, report).await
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

pub(crate) async fn container_env(
    client: &Docker,
    container: &str,
) -> anyhow::Result<HashMap<String, String>> {
    let inspect = client
        .inspect_container(container, None)
        .await
        .context("cannot inspect container")?;
    Ok(inspect
        .config
        .and_then(|c| c.env)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|kv| {
            kv.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect())
}

pub(crate) async fn read_secret(
    client: &Docker,
    container: &str,
    env: &HashMap<String, String>,
    key: &str,
) -> anyhow::Result<Option<(String, String)>> {
    if let Some(value) = env.get(key) {
        return Ok(Some((value.clone(), key.to_string())));
    }
    let Some(file) = env.get(&format!("{key}_FILE")) else {
        return Ok(None);
    };
    let value = exec::capture(client, container, &["cat", file], &[])
        .await
        .with_context(|| format!("cannot read secret file {file}"))?;
    Ok(Some((
        value.trim_end_matches(['\n', '\r']).to_string(),
        file.clone(),
    )))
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
                "elastic",
                DataKind::Engine(Engine::MongoDb),
                vec![mount(vol("m"), true)],
                true,
            ),
            standalone("web", DataKind::Stateless, Vec::new(), true),
            standalone(
                "redis",
                DataKind::Engine(Engine::Redis),
                vec![mount(vol("r"), true)],
                true,
            ),
        ];
        let jobs = plan(&cs, &select(&cs));
        assert!(matches!(jobs[0].strategy, Strategy::Mongo));
        assert!(matches!(jobs[1].strategy, Strategy::Nothing));
        assert!(matches!(jobs[2].strategy, Strategy::Redis));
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
    fn data_bind_refuses_system_folders() {
        let dir = std::env::temp_dir();
        let dir = dir.to_str().unwrap();
        assert!(data_bind(dir));
        assert!(!data_bind("/etc"));
        assert!(!data_bind(&format!("{dir}/../etc")));
        assert!(!data_bind("tmp"));
    }

    #[test]
    fn human_bytes_picks_unit() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(human_bytes(u64::MAX), "16777216.0 TB");
    }
}
