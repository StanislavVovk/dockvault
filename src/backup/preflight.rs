use super::{Job, Strategy, postgres};
use crate::docker::{ContainerInfo, ServiceKey, get_containers};
use bollard::Docker;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub(crate) struct Check {
    pub(crate) level: Level,
    pub(crate) text: String,
}

impl Check {
    pub(crate) fn new(level: Level, text: String) -> Check {
        Check { level, text }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct JobPreview {
    pub(crate) files: Vec<String>,
    pub(crate) est_bytes: Option<u64>,
    pub(crate) checks: Vec<Check>,
}

impl JobPreview {
    pub(crate) fn level(&self) -> Level {
        self.checks
            .iter()
            .map(|c| c.level)
            .max()
            .unwrap_or(Level::Ok)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedJob {
    pub(crate) job: Job,
    pub(crate) preview: JobPreview,
}

#[derive(Debug, Clone)]
pub(crate) struct Preflight {
    pub(crate) checks: Vec<Check>,
    pub(crate) items: Vec<PlannedJob>,
    pub(crate) free_bytes: Option<u64>,
}

impl Preflight {
    pub(crate) fn has_failures(&self) -> bool {
        self.checks.iter().any(|c| c.level == Level::Fail)
            || self.items.iter().any(|i| i.preview.level() == Level::Fail)
    }

    pub(crate) fn total_est(&self) -> Option<u64> {
        total_of(self.items.iter().map(|i| &i.preview))
    }

    pub(crate) fn failed(reason: &str, jobs: Vec<Job>) -> Preflight {
        Preflight {
            checks: vec![Check::new(Level::Fail, reason.to_string())],
            items: jobs
                .into_iter()
                .map(|job| PlannedJob {
                    job,
                    preview: JobPreview::default(),
                })
                .collect(),
            free_bytes: None,
        }
    }
}

fn total_of<'a>(previews: impl Iterator<Item = &'a JobPreview>) -> Option<u64> {
    let known: Vec<u64> = previews.filter_map(|p| p.est_bytes).collect();
    (!known.is_empty()).then(|| known.iter().sum())
}

pub(crate) struct Refreshed {
    pub(crate) containers: Option<Vec<ContainerInfo>>,
    pub(crate) preflight: Preflight,
}

pub(crate) async fn refresh(
    client: Docker,
    keys: HashSet<ServiceKey>,
    fallback: Vec<Job>,
    dest: PathBuf,
) -> Refreshed {
    let (containers, jobs, refresh_error) = match get_containers(&client).await {
        Ok(containers) => {
            let jobs = super::plan(&containers, &keys);
            (Some(containers), jobs, None)
        }
        Err(e) => (None, fallback, Some(format!("{e:#}"))),
    };

    let planned: HashSet<ServiceKey> = jobs.iter().map(|j| j.key.clone()).collect();
    let mut preflight = run(client, jobs, dest).await;
    if let Some(e) = refresh_error {
        preflight.checks.push(Check::new(
            Level::Warn,
            format!("cannot refresh containers, using the earlier list: {e}"),
        ));
    }
    for key in &keys {
        if !planned.contains(key) {
            preflight.checks.push(Check::new(
                Level::Fail,
                format!("{}: no container found any more", key.folder_name()),
            ));
        }
    }
    Refreshed {
        containers,
        preflight,
    }
}

fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .map(|p| {
            if p.as_os_str().is_empty() {
                Path::new(".")
            } else {
                p
            }
        })
        .find(|p| p.exists())
        .map(Path::to_path_buf)
}

pub(crate) fn free_space(path: &Path) -> Option<u64> {
    let dir = existing_ancestor(path)?;
    let stat = rustix::fs::statvfs(&dir).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

pub(crate) fn is_writable(path: &Path) -> bool {
    existing_ancestor(path)
        .is_some_and(|dir| rustix::fs::access(&dir, rustix::fs::Access::WRITE_OK).is_ok())
}

pub(crate) async fn run(client: Docker, jobs: Vec<Job>, dest: PathBuf) -> Preflight {
    let mut checks = Vec::new();

    if is_writable(&dest) {
        checks.push(Check::new(Level::Ok, "destination is writable".to_string()));
    } else {
        checks.push(Check::new(
            Level::Fail,
            format!("cannot write to {}", dest.display()),
        ));
    }
    let free_bytes = free_space(&dest);

    let mut items = Vec::new();
    for job in jobs {
        let preview = check_job(&client, &job).await;
        items.push(PlannedJob { job, preview });
    }

    match (total_of(items.iter().map(|i| &i.preview)), free_bytes) {
        (Some(need), Some(free)) if need > free => checks.push(Check::new(
            Level::Fail,
            format!(
                "not enough free space: ~{} needed, {} free",
                super::human_bytes(need),
                super::human_bytes(free)
            ),
        )),
        (Some(need), Some(_)) => checks.push(Check::new(
            Level::Ok,
            format!("enough free space, ~{} needed", super::human_bytes(need)),
        )),
        (_, Some(_)) => checks.push(Check::new(Level::Ok, "free space checked".to_string())),
        (_, None) => checks.push(Check::new(
            Level::Warn,
            "cannot read free space".to_string(),
        )),
    }

    Preflight {
        checks,
        items,
        free_bytes,
    }
}

async fn check_job(client: &Docker, job: &Job) -> JobPreview {
    let name = &job.folder;
    let mut checks = Vec::new();
    let mut files = Vec::new();
    let mut est_bytes = None;

    match &job.strategy {
        Strategy::Postgres if !job.running => checks.push(Check::new(
            Level::Fail,
            format!("{name}: container {} is not running", job.container_name),
        )),
        Strategy::Postgres => {
            let pg = postgres::preflight(client, &job.container_id, name).await;
            checks.extend(pg.checks);
            est_bytes = pg.est_bytes;
            if !pg.databases.is_empty() {
                let mut used = HashSet::from(["globals.sql".to_string()]);
                files.push("globals.sql".to_string());
                files.extend(
                    pg.databases
                        .iter()
                        .map(|db| super::unique_name(&super::sanitize(db), ".dump", &mut used)),
                );
            }
        }
        Strategy::Volumes(volumes) => {
            let mut used = HashSet::new();
            for volume in volumes {
                match client.inspect_volume(volume).await {
                    Ok(_) => files.push(format!(
                        "volumes/{}",
                        super::unique_name(&super::sanitize(volume), ".tar", &mut used)
                    )),
                    Err(e) => checks.push(Check::new(
                        Level::Fail,
                        format!("{name}: volume {volume}: {e}"),
                    )),
                }
            }
            if !checks.iter().any(|c| c.level == Level::Fail) {
                checks.push(Check::new(
                    Level::Ok,
                    format!("{name}: {} volume(s) found", volumes.len()),
                ));
            }
        }
        Strategy::Nothing => checks.push(Check::new(
            Level::Warn,
            format!("{name}: nothing to back up"),
        )),
    }

    if let Some(warning) = &job.warning
        && job.running
    {
        checks.push(Check::new(Level::Warn, format!("{name}: {warning}")));
    }

    JobPreview {
        files,
        est_bytes,
        checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_destination_uses_current_dir() {
        assert_eq!(
            existing_ancestor(Path::new("no-such-dir-xyz/backups")),
            Some(PathBuf::from("."))
        );
        assert!(is_writable(Path::new("no-such-dir-xyz")));
    }

    #[test]
    fn failures_and_totals() {
        let preview = |level, est| JobPreview {
            files: Vec::new(),
            est_bytes: est,
            checks: vec![Check::new(level, String::new())],
        };
        let previews = [
            preview(Level::Warn, Some(5)),
            preview(Level::Ok, None),
            preview(Level::Ok, Some(7)),
        ];
        assert_eq!(total_of(previews.iter()), Some(12));
        assert_eq!(total_of([preview(Level::Ok, None)].iter()), None);
        assert_eq!(previews[0].level(), Level::Warn);
        assert_eq!(JobPreview::default().level(), Level::Ok);
        assert!(Preflight::failed("x", Vec::new()).has_failures());
    }
}
