use crate::backup::preflight::{self, Level};
use crate::backup::{self, Event, Failure, Job, retention};
use crate::docker::{ContainerInfo, ServiceKey, get_containers};
use anyhow::{Context, bail};
use bollard::Docker;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio::signal::unix::SignalKind;

pub(crate) const USAGE: &str =
    "usage: infra-checker backup --dest <dir> [--keep-days N] [--skip-preflight] <service>...";

#[derive(Debug)]
struct Args {
    dest: PathBuf,
    names: Vec<String>,
    skip_preflight: bool,
    keep_days: u32,
}

fn parse_args(args: &[String]) -> anyhow::Result<Args> {
    let mut dest = None;
    let mut names = Vec::new();
    let mut skip_preflight = false;
    let mut keep_days = 0;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--dest" => dest = Some(PathBuf::from(iter.next().context(USAGE)?)),
            "--skip-preflight" => skip_preflight = true,
            "--keep-days" => {
                let value = iter.next().context(USAGE)?;
                keep_days = value
                    .parse()
                    .with_context(|| format!("--keep-days must be a number, got `{value}`"))?;
            }
            flag if flag.starts_with("--") => bail!("unknown option `{flag}`\n{USAGE}"),
            name => names.push(name.to_string()),
        }
    }
    let dest = dest.context(USAGE)?;
    if names.is_empty() {
        bail!(USAGE);
    }
    Ok(Args {
        dest,
        names,
        skip_preflight,
        keep_days,
    })
}

fn resolve(containers: &[ContainerInfo], names: &[String]) -> (HashSet<ServiceKey>, Vec<String>) {
    let mut selected = HashSet::new();
    let mut missing = Vec::new();
    for name in names {
        let found: Vec<ServiceKey> = containers
            .iter()
            .filter(|c| c.key().folder_name() == *name || c.name() == name)
            .map(ContainerInfo::key)
            .collect();
        if found.is_empty() {
            missing.push(name.clone());
        }
        selected.extend(found);
    }
    (selected, missing)
}

async fn checked_jobs(
    client: &Docker,
    jobs: Vec<Job>,
    dest: &Path,
    skipped: &mut usize,
) -> anyhow::Result<Vec<Job>> {
    let checked = preflight::run(client.clone(), jobs, dest.to_path_buf()).await;
    for check in &checked.checks {
        match check.level {
            Level::Ok => println!("preflight ✓ {}", check.text),
            Level::Warn => eprintln!("preflight ! {}", check.text),
            Level::Fail => eprintln!("preflight ✗ {}", check.text),
        }
    }
    if checked.checks.iter().any(|c| c.level == Level::Fail) {
        bail!("preflight failed for the destination, nothing was backed up");
    }

    let mut ready = Vec::new();
    for item in checked.items {
        for check in &item.preview.checks {
            match check.level {
                Level::Ok => println!("preflight ✓ {}", check.text),
                Level::Warn => eprintln!("preflight ! {}", check.text),
                Level::Fail => eprintln!("preflight ✗ {}", check.text),
            }
        }
        if item.preview.level() == Level::Fail {
            *skipped += 1;
            eprintln!("[{}] ✗ skipped: preflight failed", item.job.folder);
        } else {
            ready.push(item.job);
        }
    }
    Ok(ready)
}

pub(crate) async fn run(client: Docker, args: &[String]) -> anyhow::Result<()> {
    let args = parse_args(args)?;

    let containers = get_containers(&client).await?;
    let (selected, missing) = resolve(&containers, &args.names);
    for name in &missing {
        eprintln!("[{name}] ✗ skipped: service or container not found");
    }
    let mut skipped = missing.len();

    let mut jobs = backup::plan(&containers, &selected);
    let dest = args.dest;
    std::fs::create_dir_all(&dest).with_context(|| format!("cannot create {}", dest.display()))?;

    if !args.skip_preflight && !jobs.is_empty() {
        jobs = checked_jobs(&client, jobs, &dest, &mut skipped).await?;
    }
    if jobs.is_empty() {
        bail!("nothing to back up: {skipped} service(s) skipped");
    }

    let names: Vec<String> = jobs.iter().map(|j| j.folder.clone()).collect();
    let mut dirs: Vec<Option<PathBuf>> = vec![None; names.len()];
    let mut ok_jobs: Vec<usize> = Vec::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (cancel_tx, cancel_rx) = backup::cancel_channel();
    let task = tokio::spawn(backup::run(client, jobs, dest.clone(), tx, cancel_rx));

    let name = |job: usize| names.get(job).map_or("?", String::as_str);
    let mut done = 0;
    let mut failed = 0;
    let mut partial = 0;
    let mut cancelled = 0;
    let mut finished = false;
    let mut interrupt_seen = false;
    let mut interrupt =
        tokio::signal::unix::signal(SignalKind::interrupt()).context("cannot listen for SIGINT")?;
    let mut terminate = tokio::signal::unix::signal(SignalKind::terminate())
        .context("cannot listen for SIGTERM")?;
    loop {
        let event = tokio::select! {
            event = rx.recv() => event,
            _ = interrupt.recv(), if !interrupt_seen => {
                interrupt_seen = true;
                eprintln!("interrupted, cancelling and cleaning up…");
                let _ = cancel_tx.send(true);
                continue;
            }
            _ = terminate.recv(), if !interrupt_seen => {
                interrupt_seen = true;
                eprintln!("terminated, cancelling and cleaning up…");
                let _ = cancel_tx.send(true);
                continue;
            }
        };
        let Some(event) = event else {
            break;
        };
        match event {
            Event::Started { job, dir } => {
                println!("[{}] → {}", name(job), dir.display());
                if let Some(slot) = dirs.get_mut(job) {
                    *slot = Some(dir);
                }
            }
            Event::Log { job, message } if message.starts_with('!') => {
                eprintln!("[{}] {message}", name(job))
            }
            Event::Log { job, message } => println!("[{}] {message}", name(job)),
            Event::Progress { .. } | Event::File { .. } => {}
            Event::Done { job, result } => {
                done += 1;
                match result {
                    Ok(outcome) if outcome.warnings.is_empty() => {
                        ok_jobs.push(job);
                        println!(
                            "[{}] ✓ ok, {}",
                            name(job),
                            backup::human_bytes(outcome.bytes)
                        )
                    }
                    Ok(outcome) => {
                        partial += 1;
                        eprintln!(
                            "[{}] ! partial, {}",
                            name(job),
                            backup::human_bytes(outcome.bytes)
                        );
                    }
                    Err(Failure::Cancelled) => {
                        cancelled += 1;
                        eprintln!("[{}] ⊘ cancelled", name(job));
                    }
                    Err(e) => {
                        failed += 1;
                        eprintln!("[{}] ✗ failed: {e}", name(job));
                    }
                }
            }
            Event::Finished => {
                finished = true;
                break;
            }
        }
    }

    if let Err(e) = task.await {
        bail!("backup task crashed: {e}");
    }

    let mut prune_errors = 0;
    if args.keep_days > 0 && !interrupt_seen {
        let now = chrono::Local::now().naive_local();
        for &job in &ok_jobs {
            let Some(keep) = dirs.get(job).and_then(Option::as_ref) else {
                continue;
            };
            match retention::prune(&dest, name(job), args.keep_days, now, keep) {
                Ok(removed) => {
                    for path in removed {
                        println!("[{}] removed old backup {}", name(job), path.display());
                    }
                }
                Err(e) => {
                    prune_errors += 1;
                    eprintln!("[{}] ! cannot remove old backups: {e:#}", name(job));
                }
            }
        }
    }

    if !finished || done < names.len() {
        bail!(
            "backup stopped unexpectedly after {done} of {} service(s)",
            names.len()
        );
    }
    if cancelled > 0 {
        bail!("cancelled: {cancelled} service(s) not backed up");
    }
    if failed > 0 || partial > 0 || skipped > 0 || prune_errors > 0 {
        bail!(
            "{} ok, {failed} failed, {partial} partial, {skipped} skipped{}",
            ok_jobs.len(),
            if prune_errors > 0 {
                format!(", {prune_errors} cleanup error(s)")
            } else {
                String::new()
            }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::{DataKind, Origin};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_flags_in_any_order() {
        let a = parse_args(&args(&[
            "db",
            "--dest",
            "/b",
            "--skip-preflight",
            "--keep-days",
            "7",
            "app",
        ]))
        .unwrap();
        assert_eq!(a.dest, PathBuf::from("/b"));
        assert_eq!(a.names, vec!["db".to_string(), "app".to_string()]);
        assert!(a.skip_preflight);
        assert_eq!(a.keep_days, 7);
        assert_eq!(
            parse_args(&args(&["--dest", "/b", "db"]))
                .unwrap()
                .keep_days,
            0
        );
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_args(&args(&["db"])).is_err());
        assert!(parse_args(&args(&["--dest", "/b"])).is_err());
        assert!(parse_args(&args(&["--dest"])).is_err());
        assert!(parse_args(&args(&["--dest", "/b", "--force", "db"])).is_err());
        assert!(parse_args(&args(&["--dest", "/b", "--keep-days", "week", "db"])).is_err());
        assert!(parse_args(&args(&["--dest", "/b", "--keep-days", "-1", "db"])).is_err());
    }

    #[test]
    fn missing_names_do_not_hide_found_ones() {
        let containers = vec![ContainerInfo::for_test(
            "pg",
            Origin::Standalone,
            DataKind::Stateless,
            Vec::new(),
            true,
        )];
        let (selected, missing) = resolve(&containers, &args(&["pg", "gone"]));
        assert_eq!(selected.len(), 1);
        assert_eq!(missing, vec!["gone".to_string()]);
    }
}
