use crate::backup::preflight::{self, Level};
use crate::backup::{self, Event, Failure, Job, offsite, retention};
use crate::docker::{ContainerInfo, ServiceKey, get_containers};
use crate::notify::{self, Summary};
use crate::progress::{Dump, Meter};
use anyhow::{Context, bail};
use bollard::Docker;
use std::cell::Cell;
use std::collections::HashSet;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::signal::unix::SignalKind;

pub(crate) const USAGE: &str = "usage: dockvault backup --dest <dir> [--keep-days N] [--jobs N] [--with-binds] [--skip-preflight] <service>...";

#[derive(Debug)]
struct Args {
    dest: PathBuf,
    names: Vec<String>,
    skip_preflight: bool,
    keep_days: u32,
    with_binds: bool,
    jobs: usize,
}

fn parse_args(args: &[String]) -> anyhow::Result<Args> {
    let mut dest = None;
    let mut names = Vec::new();
    let mut skip_preflight = false;
    let mut with_binds = false;
    let mut jobs = None;
    let mut keep_days = None;
    let mut profile = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--dest" => dest = Some(PathBuf::from(iter.next().context(USAGE)?)),
            "--skip-preflight" => skip_preflight = true,
            "--with-binds" => with_binds = true,
            "--jobs" | "-j" => {
                let value = iter.next().context(USAGE)?;
                jobs = Some(
                    value
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (1..=crate::config::MAX_JOBS).contains(n))
                        .with_context(|| format!("--jobs must be 1..16, got `{value}`"))?,
                );
            }
            "--profile" => profile = Some(iter.next().context(USAGE)?.clone()),
            "--keep-days" => {
                let value = iter.next().context(USAGE)?;
                keep_days = Some(
                    value
                        .parse()
                        .with_context(|| format!("--keep-days must be a number, got `{value}`"))?,
                );
            }
            flag if flag.starts_with("--") => bail!("unknown option `{flag}`\n{USAGE}"),
            name => names.push(name.to_string()),
        }
    }
    if let Some(name) = profile {
        let config = crate::config::load()?;
        let profile = config
            .profiles
            .get(&name)
            .with_context(|| format!("profile `{name}` is not in the config"))?;
        if names.is_empty() {
            names = profile.services.clone();
        }
        dest = dest.or_else(|| profile.dest.clone());
        keep_days = keep_days.or(profile.keep_days);
        with_binds = with_binds || profile.with_binds;
        jobs = jobs.or(profile.jobs);
    }
    let dest = std::path::absolute(dest.context(USAGE)?).context("bad --dest")?;
    if names.is_empty() {
        bail!(USAGE);
    }
    Ok(Args {
        dest,
        names,
        skip_preflight,
        keep_days: keep_days.unwrap_or(0),
        with_binds,
        jobs: jobs.unwrap_or(1),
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
    summary: &mut Summary,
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
            summary.skipped += 1;
            let reasons: Vec<&str> = item
                .preview
                .checks
                .iter()
                .filter(|c| c.level == Level::Fail)
                .map(|c| c.text.as_str())
                .collect();
            summary.lines.push(format!(
                "{}: skipped, {}",
                item.job.folder,
                reasons.join("; ")
            ));
            eprintln!("[{}] ✗ skipped: preflight failed", item.job.folder);
        } else {
            ready.push(item.job);
        }
    }
    Ok(ready)
}

pub(crate) async fn run(client: Docker, args: &[String]) -> anyhow::Result<()> {
    let args = parse_args(args)?;
    let config = crate::config::load()?;
    let mut summary = Summary::default();
    let result = run_backup(client, args, &config.offsite, &mut summary).await;
    if let Err(e) = &result
        && summary.success()
    {
        summary.fatal = Some(format!("{e:#}"));
    }
    notify::send(&config.notify, &summary).await;
    result
}

async fn run_backup(
    client: Docker,
    args: Args,
    offsite: &[crate::config::OffsiteTarget],
    summary: &mut Summary,
) -> anyhow::Result<()> {
    let containers = get_containers(&client).await?;
    let (selected, missing) = resolve(&containers, &args.names);
    for name in &missing {
        eprintln!("[{name}] ✗ skipped: service or container not found");
        summary.skipped += 1;
        summary.lines.push(format!("{name}: not found"));
    }

    let mut jobs = backup::plan(&containers, &selected);
    if args.with_binds {
        backup::add_binds(&mut jobs, &containers);
    }
    let dest = args.dest;
    std::fs::create_dir_all(&dest).with_context(|| format!("cannot create {}", dest.display()))?;

    if !args.skip_preflight && !jobs.is_empty() {
        jobs = checked_jobs(&client, jobs, &dest, summary).await?;
    }
    if jobs.is_empty() {
        bail!("nothing to back up: {} service(s) skipped", summary.skipped);
    }

    let started = Instant::now();
    let names: Vec<String> = jobs.iter().map(|j| j.folder.clone()).collect();
    let mut dirs: Vec<Option<PathBuf>> = vec![None; names.len()];
    let mut ok_jobs: Vec<usize> = Vec::new();
    let mut uploadable: Vec<usize> = Vec::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (cancel_tx, cancel_rx) = backup::cancel_channel();
    let docker = client.clone();
    let task = tokio::spawn(backup::run(
        client,
        jobs,
        dest.clone(),
        tx,
        cancel_rx,
        args.jobs,
    ));

    let meter = Meter::new();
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
    let mut running: Vec<Option<Dump>> = names.iter().map(|_| None).collect();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        let event = tokio::select! {
            event = rx.recv() => event,
            _ = tick.tick() => {
                let lines: Vec<String> = running
                    .iter()
                    .enumerate()
                    .filter_map(|(job, dump)| Some(dump.as_ref()?.text(name(job))))
                    .collect();
                meter.update(&lines.join(" | "));
                continue;
            }
            _ = interrupt.recv() => {
                if interrupt_seen {
                    meter.clear();
                    stop_now(&docker).await;
                }
                interrupt_seen = true;
                meter.err("interrupted, cancelling and cleaning up… (press ctrl+c again to stop now)");
                let _ = cancel_tx.send(true);
                continue;
            }
            _ = terminate.recv() => {
                if interrupt_seen {
                    meter.clear();
                    stop_now(&docker).await;
                }
                interrupt_seen = true;
                meter.err("terminated, cancelling and cleaning up…");
                let _ = cancel_tx.send(true);
                continue;
            }
        };
        let Some(event) = event else {
            break;
        };
        match event {
            Event::Started { job, dir } => {
                meter.out(&format!("[{}] → {}", name(job), dir.display()));
                if let Some(slot) = running.get_mut(job) {
                    *slot = Some(Dump::new());
                }
                if let Some(slot) = dirs.get_mut(job) {
                    *slot = Some(dir);
                }
            }
            Event::Log { job, message } if message.starts_with('!') => {
                meter.err(&format!("[{}] {message}", name(job)))
            }
            Event::Log { job, message } => meter.out(&format!("[{}] {message}", name(job))),
            Event::Progress { job, bytes } => {
                if let Some(Some(dump)) = running.get_mut(job) {
                    dump.bytes = bytes;
                }
            }
            Event::File { job, name } => {
                if let Some(Some(dump)) = running.get_mut(job) {
                    dump.file = name;
                }
            }
            Event::Done { job, result } => {
                done += 1;
                if let Some(slot) = running.get_mut(job) {
                    *slot = None;
                }
                match result {
                    Ok(outcome) if outcome.warnings.is_empty() => {
                        summary.sizes.push((name(job).to_string(), outcome.bytes));
                        ok_jobs.push(job);
                        uploadable.push(job);
                        meter.out(&format!(
                            "[{}] ✓ ok, {}",
                            name(job),
                            backup::human_bytes(outcome.bytes)
                        ))
                    }
                    Ok(outcome) => {
                        partial += 1;
                        summary.sizes.push((name(job).to_string(), outcome.bytes));
                        uploadable.push(job);
                        summary.lines.push(format!(
                            "{}: partial, {}",
                            name(job),
                            outcome.warnings.join("; ")
                        ));
                        meter.err(&format!(
                            "[{}] ! partial, {}",
                            name(job),
                            backup::human_bytes(outcome.bytes)
                        ));
                    }
                    Err(Failure::Cancelled) => {
                        cancelled += 1;
                        summary.lines.push(format!("{}: cancelled", name(job)));
                        meter.err(&format!("[{}] ⊘ cancelled", name(job)));
                    }
                    Err(e) => {
                        failed += 1;
                        summary.lines.push(format!("{}: failed, {e}", name(job)));
                        meter.err(&format!("[{}] ✗ failed: {e}", name(job)));
                    }
                }
            }
            Event::Finished => {
                finished = true;
                break;
            }
        }
    }

    meter.clear();

    summary.ok = ok_jobs.len();
    summary.failed = failed;
    summary.partial = partial;
    summary.cancelled = cancelled;
    summary.backup_time = started.elapsed();
    if interrupt_seen && !offsite.is_empty() && !uploadable.is_empty() {
        eprintln!("[offsite] ✗ skipped: interrupted, the finished backups are only local");
        summary.failed += 1;
        summary
            .lines
            .push("off-site copy skipped: interrupted, the finished backups are only local".into());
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
                    summary
                        .lines
                        .push(format!("{}: cannot remove old backups, {e:#}", name(job)));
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
    if prune_errors > 0 && summary.success() {
        summary.failed += prune_errors;
    }

    if !interrupt_seen && !offsite.is_empty() {
        let uploads: Vec<offsite::Upload> = uploadable
            .iter()
            .filter_map(|&job| {
                Some(offsite::Upload {
                    dir: dirs.get(job)?.clone()?,
                    folder: name(job).to_string(),
                })
            })
            .collect();
        let uploader = if crate::target::is_remote() && !uploads.is_empty() {
            match crate::target::local().await {
                Ok(local) => Some(local),
                Err(e) => {
                    eprintln!("[offsite] ✗ {e:#}");
                    summary.failed += 1;
                    summary.lines.push(format!("off-site copy skipped: {e:#}"));
                    None
                }
            }
        } else {
            Some(docker.clone())
        };
        if let Some(uploader) = uploader.filter(|_| !uploads.is_empty()) {
            for (i, target) in offsite.iter().enumerate() {
                let started = Instant::now();
                let uploaded = Cell::new(0);
                let report = |r: offsite::Report| match r {
                    offsite::Report::Line(m) if m.starts_with('!') => {
                        meter.err(&format!("[offsite] {m}"))
                    }
                    offsite::Report::Line(m) => meter.out(&format!("[offsite] {m}")),
                    offsite::Report::Uploaded(m) => {
                        uploaded.set(uploaded.get() + 1);
                        meter.out(&format!("[offsite] {m}"));
                    }
                    offsite::Report::Progress(m) => meter.update(&format!("[offsite] {m}")),
                };
                let result = tokio::select! {
                    result = offsite::upload(&uploader, target, &dest, &uploads, report) => Some(result),
                    _ = interrupt.recv() => None,
                    _ = terminate.recv() => None,
                };
                summary.copies.push(notify::Copy {
                    target: target.name.clone(),
                    done: uploaded.get(),
                    total: uploads.len(),
                    time: started.elapsed(),
                });
                let interrupted = result.is_none();
                let error = match result {
                    Some(Ok(())) => continue,
                    Some(Err(e)) => format!("{e:#}"),
                    None => "interrupted, the copy there is incomplete, the local backups are kept"
                        .to_string(),
                };
                meter.err(&format!("[offsite] ✗ {}: {error}", target.name));
                summary.failed += 1;
                summary
                    .lines
                    .push(format!("offsite {}: {error}", target.name));
                if interrupted {
                    remove_helpers(&uploader).await;
                    for skipped in &offsite[i + 1..] {
                        summary
                            .lines
                            .push(format!("offsite {}: not attempted", skipped.name));
                    }
                    break;
                }
            }
        }
    }
    if !summary.success() {
        bail!(
            "{}{}",
            summary.headline(),
            if prune_errors > 0 {
                format!(", {prune_errors} cleanup error(s)")
            } else {
                String::new()
            }
        );
    }
    Ok(())
}

pub(crate) const VERIFY_USAGE: &str =
    "usage: dockvault verify [--latest] [--notify] <backup folder or destination>...";

fn split_flags<'a>(
    args: &'a [String],
    known: &[&str],
    usage: &str,
) -> anyhow::Result<(Vec<&'a str>, Vec<&'a String>)> {
    let mut flags = Vec::new();
    let mut paths = Vec::new();
    for arg in args {
        if arg.starts_with("--") {
            if !known.contains(&arg.as_str()) {
                bail!("unknown option `{arg}`\n{usage}");
            }
            flags.push(arg.as_str());
        } else {
            paths.push(arg);
        }
    }
    Ok((flags, paths))
}

pub(crate) fn print_version() -> anyhow::Result<()> {
    println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    Ok(())
}

pub(crate) async fn verify(args: &[String]) -> anyhow::Result<()> {
    let (flags, paths) = split_flags(args, &["--latest", "--notify"], VERIFY_USAGE)?;
    let latest = flags.contains(&"--latest");
    if paths.is_empty() {
        bail!(VERIFY_USAGE);
    }
    let result = verify_paths(&paths, latest);
    if flags.contains(&"--notify") {
        let mut summary = Summary::default();
        match &result {
            Ok(n) => summary.ok = *n,
            Err(e) => {
                summary.failed = 1;
                summary.lines.push(format!("verify: {e:#}"));
            }
        }
        let config = crate::config::load()?;
        notify::send_problems(&config.notify, &summary).await;
    }
    result.map(|_| ())
}

fn verify_paths(paths: &[&String], latest: bool) -> anyhow::Result<usize> {
    let mut checked = 0;
    let mut bad = 0;
    for path in paths {
        for dir in backup::verify::backup_dirs(std::path::Path::new(path), latest)? {
            let report = backup::verify::verify_dir(&dir);
            checked += 1;
            if report.ok() {
                println!(
                    "✓ {} ({} file(s), {})",
                    dir.display(),
                    report.files,
                    backup::human_bytes(report.bytes)
                );
            } else {
                bad += 1;
                eprintln!("✗ {}", dir.display());
                for problem in &report.problems {
                    eprintln!("    {}", one_line(problem));
                }
            }
        }
    }
    if checked == 0 {
        bail!("no backups found (folders with manifest.json)");
    }
    if bad > 0 {
        bail!("{bad} of {checked} backup(s) failed verification");
    }
    println!("all {checked} backup(s) verified");
    Ok(checked)
}

/// Docker may be the thing that hangs, so do not wait for it forever.
async fn remove_helpers(client: &Docker) {
    let work = backup::helper::remove_own_helpers(client);
    if tokio::time::timeout(Duration::from_secs(15), work)
        .await
        .is_err()
    {
        eprintln!("! Docker does not answer, the next run removes the helper container");
    }
}

/// Names from a backup may come from someone else: no escape codes or extra lines.
fn one_line(text: &str) -> String {
    backup::strip_control(text).replace('\n', " ")
}

async fn stop_now(docker: &Docker) -> ! {
    eprintln!("stopping now: removing helper containers, unfinished folders stay as *.partial");
    remove_helpers(docker).await;
    std::process::exit(130);
}

pub(crate) const DOWNLOAD_USAGE: &str = "usage: dockvault download [--from <target>] --list\n       dockvault download [--from <target>] --dest <dir> <backup name>";

#[derive(Debug, PartialEq)]
enum DownloadAction {
    List,
    Get { name: String, dest: PathBuf },
}

#[derive(Debug, PartialEq)]
struct DownloadArgs {
    from: Option<String>,
    action: DownloadAction,
}

fn parse_download(args: &[String]) -> anyhow::Result<DownloadArgs> {
    let mut from = None;
    let mut dest = None;
    let mut name = None;
    let mut list = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--from" => from = Some(iter.next().context(DOWNLOAD_USAGE)?.clone()),
            "--dest" => dest = Some(PathBuf::from(iter.next().context(DOWNLOAD_USAGE)?)),
            "--list" => list = true,
            flag if flag.starts_with("--") => bail!("unknown option `{flag}`\n{DOWNLOAD_USAGE}"),
            value if name.is_none() => name = Some(value.to_string()),
            _ => bail!(DOWNLOAD_USAGE),
        }
    }
    let action = match (list, name, dest) {
        (true, None, None) => DownloadAction::List,
        (false, Some(name), Some(dest)) => DownloadAction::Get { name, dest },
        _ => bail!(DOWNLOAD_USAGE),
    };
    Ok(DownloadArgs { from, action })
}

fn pick_target<'a>(
    targets: &'a [crate::config::OffsiteTarget],
    from: Option<&str>,
) -> anyhow::Result<&'a crate::config::OffsiteTarget> {
    let names = || {
        let names: Vec<&str> = targets.iter().map(|t| t.name.as_str()).collect();
        names.join(", ")
    };
    match (from, targets) {
        (_, []) => bail!("no [[offsite]] target in the config"),
        (Some(name), _) => targets
            .iter()
            .find(|t| t.name == name)
            .with_context(|| format!("no [[offsite]] target `{name}`, there are: {}", names())),
        (None, [only]) => Ok(only),
        (None, _) => bail!("several [[offsite]] targets, add --from <{}>", names()),
    }
}

pub(crate) async fn download(args: &[String]) -> anyhow::Result<()> {
    let args = parse_download(args)?;
    let config = crate::config::load()?;
    let target = pick_target(&config.offsite, args.from.as_deref())?;
    let client = crate::target::local().await?;
    let meter = Meter::new();
    let report = |r: offsite::Report| match r {
        offsite::Report::Line(m) | offsite::Report::Uploaded(m) => meter.err(&m),
        offsite::Report::Progress(m) => meter.update(&m),
    };
    let work = async {
        match &args.action {
            DownloadAction::List => {
                let names = offsite::list(&client, target, report).await?;
                if names.is_empty() {
                    bail!(
                        "no finished backups found on {} (check bucket, path and the encryption password)",
                        target.name
                    );
                }
                let mut stdout = std::io::stdout().lock();
                for name in names {
                    // a closed pipe (`--list | head -1`) is not an error
                    if writeln!(stdout, "{}", one_line(&name)).is_err() {
                        break;
                    }
                }
            }
            DownloadAction::Get { name, dest } => {
                let dest = std::path::absolute(dest).context("bad --dest")?;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&dest)
                    .with_context(|| format!("cannot create {}", dest.display()))?;
                let dir = offsite::download(&client, target, name, &dest, report).await?;
                meter.out(&format!("✓ downloaded and verified: {}", dir.display()));
                println!("next: dockvault test-restore {}", dir.display());
            }
        }
        Ok(())
    };
    let mut terminate = tokio::signal::unix::signal(SignalKind::terminate())
        .context("cannot listen for SIGTERM")?;
    tokio::select! {
        result = work => return result,
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    meter.err("interrupted, run the same command again to continue");
    remove_helpers(&client).await;
    // a normal return would wait for a running verification
    std::process::exit(130);
}

pub(crate) const RESTORE_USAGE: &str =
    "usage: dockvault restore <backup folder> [--into <container>] [--with-users] [--yes]";
pub(crate) const TEST_RESTORE_USAGE: &str =
    "usage: dockvault test-restore [--latest] <backup folder or destination>...";

fn confirm(question: &str) -> bool {
    use std::io::{BufRead, IsTerminal};
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("{question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().lock().read_line(&mut answer);
    matches!(answer.trim(), "y" | "Y" | "yes")
}

pub(crate) async fn restore(client: Docker, args: &[String]) -> anyhow::Result<()> {
    let mut dir = None;
    let mut into = None;
    let mut yes = false;
    let mut with_users = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--into" => into = Some(iter.next().context(RESTORE_USAGE)?.clone()),
            "--yes" | "-y" => yes = true,
            "--with-users" => with_users = true,
            flag if flag.starts_with("--") => bail!("unknown option `{flag}`\n{RESTORE_USAGE}"),
            path => dir = Some(PathBuf::from(path)),
        }
    }
    let dir = dir.context(RESTORE_USAGE)?;
    let manifest = backup::verify::read_manifest(&dir)?;
    let container = into.unwrap_or_else(|| manifest.container.clone());
    for line in backup::restore::describe(&dir, &manifest, &container) {
        println!("{}", one_line(&line));
    }
    if !yes && !confirm("This overwrites live data. Continue?") {
        bail!("not restored: confirm interactively or pass --yes");
    }
    let warnings =
        backup::restore::restore(&client, &dir, &container, with_users, |m| println!("{m}"))
            .await?;
    if warnings.is_empty() {
        println!("✓ restored");
    } else {
        println!(
            "! restored with {} warning(s), check the lines marked ! above",
            warnings.len()
        );
    }
    Ok(())
}

pub(crate) async fn test_restore(client: Docker, args: &[String]) -> anyhow::Result<()> {
    let (flags, paths) = split_flags(args, &["--latest"], TEST_RESTORE_USAGE)?;
    let latest = flags.contains(&"--latest");
    if paths.is_empty() {
        bail!(TEST_RESTORE_USAGE);
    }
    let config = crate::config::load()?;
    let mut summary = Summary::default();
    for path in paths {
        for dir in backup::verify::backup_dirs(std::path::Path::new(path), latest)? {
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            println!("== {name}");
            match backup::restore::test_restore(&client, &dir, |m| println!("   {m}")).await {
                Ok(backup::restore::Tested::Restored(lines)) => {
                    let warned = lines.iter().any(|l| l.starts_with("warning: "));
                    if warned {
                        summary.partial += 1;
                        summary
                            .lines
                            .push(format!("{name}: test restore had warnings"));
                    } else {
                        summary.ok += 1;
                    }
                    for line in lines {
                        let mark = if line.starts_with("warning: ") {
                            "!"
                        } else {
                            "✓"
                        };
                        println!("   {mark} {line}");
                    }
                }
                Ok(backup::restore::Tested::Checked(line)) => {
                    summary.checked += 1;
                    println!("   · {line}");
                }
                Err(e) => {
                    summary.failed += 1;
                    summary
                        .lines
                        .push(format!("{name}: test restore failed, {e:#}"));
                    eprintln!("   ✗ {e:#}");
                }
            }
        }
    }
    notify::send_problems(&config.notify, &summary).await;
    if !summary.success() {
        bail!("{}", summary.headline());
    }
    println!("{}", summary.headline());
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
    fn download_needs_list_or_name_with_dest() {
        let parsed = parse_download(&args(&["--dest", "/r", "a_backup_x"])).unwrap();
        let get = DownloadAction::Get {
            name: "a_backup_x".into(),
            dest: "/r".into(),
        };
        assert_eq!(parsed.action, get);
        assert!(parse_download(&args(&["--list", "--from", "aws"])).is_ok());
        for bad in [
            &[][..],
            &["a_backup_x"],
            &["--dest", "/r"],
            &["--list", "a_backup_x"],
            &["--list", "--dest", "/r", "a_backup_x"],
            &["--dest", "/r", "a", "b"],
            &["--force"],
            &["--list", "--from"],
            &["a", "--dest"],
        ] {
            assert!(parse_download(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn target_is_never_guessed() {
        let target = |name: &str| crate::config::OffsiteTarget {
            name: name.into(),
            path: String::new(),
            keep_days: None,
            encrypt_password_file: None,
            kind: crate::config::OffsiteKind::Rclone {
                remote: "r:".into(),
                config_file: None,
            },
        };
        let two = [target("aws"), target("nas")];
        assert!(pick_target(&[], None).is_err());
        assert_eq!(pick_target(&two[..1], None).unwrap().name, "aws");
        assert!(pick_target(&two, None).is_err());
        assert_eq!(pick_target(&two, Some("nas")).unwrap().name, "nas");
        assert!(pick_target(&two, Some("nope")).is_err());
    }

    #[test]
    fn backup_names_cannot_control_the_terminal() {
        assert_eq!(one_line("a\u{1b}[2J\nb"), "a [2J b");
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
