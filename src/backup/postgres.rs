use super::preflight::{Check, Level};
use super::{Output, Reporter, exec};
use anyhow::{Context, bail};
use bollard::Docker;
use std::collections::{HashMap, HashSet};
use std::path::Path;

struct Creds {
    user: String,
    env: Vec<String>,
    source: String,
    has_password: bool,
}

async fn credentials(client: &Docker, container: &str) -> anyhow::Result<Creds> {
    let inspect = client
        .inspect_container(container, None)
        .await
        .context("cannot inspect container")?;
    let env: HashMap<String, String> = inspect
        .config
        .and_then(|c| c.env)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|kv| {
            kv.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect();

    let user = env
        .get("POSTGRES_USER")
        .cloned()
        .unwrap_or_else(|| "postgres".to_string());

    let (password, source) = if let Some(pw) = env.get("POSTGRES_PASSWORD") {
        (Some(pw.clone()), "POSTGRES_PASSWORD".to_string())
    } else if let Some(file) = env.get("POSTGRES_PASSWORD_FILE") {
        let pw = exec::capture(client, container, &["cat", file], &[])
            .await
            .with_context(|| format!("cannot read password file {file}"))?;
        (
            Some(pw.trim_end_matches(['\n', '\r']).to_string()),
            file.clone(),
        )
    } else {
        (None, "no password set, using local socket".to_string())
    };

    Ok(Creds {
        user,
        has_password: password.is_some(),
        env: password
            .map(|pw| vec![format!("PGPASSWORD={pw}")])
            .unwrap_or_default(),
        source,
    })
}

pub(super) struct PgPreview {
    pub(super) checks: Vec<Check>,
    pub(super) databases: Vec<String>,
    pub(super) est_bytes: Option<u64>,
}

pub(super) async fn preflight(client: &Docker, container: &str, name: &str) -> PgPreview {
    let mut preview = PgPreview {
        checks: Vec::new(),
        databases: Vec::new(),
        est_bytes: None,
    };
    let creds = match credentials(client, container).await {
        Ok(c) => c,
        Err(e) => {
            preview
                .checks
                .push(Check::new(Level::Fail, format!("{name}: {e:#}")));
            return preview;
        }
    };

    match exec::capture(client, container, &["pg_dump", "--version"], &[]).await {
        Ok(v) => {
            let version = v.split_whitespace().nth(2).unwrap_or("?").to_string();
            preview.checks.push(Check::new(
                Level::Ok,
                format!("{name}: pg_dump {version} found"),
            ));
        }
        Err(e) => {
            preview.checks.push(Check::new(
                Level::Fail,
                format!("{name}: cannot run pg_dump in the container: {e:#}"),
            ));
            return preview;
        }
    }

    match list_databases(client, container, &creds.user, &creds.env).await {
        Ok(dbs) if dbs.is_empty() => {
            preview.checks.push(Check::new(
                Level::Fail,
                format!("{name}: no databases found"),
            ));
            return preview;
        }
        Ok(dbs) => {
            preview.checks.push(Check::new(
                Level::Ok,
                format!(
                    "{name}: login as {} ok, {} database(s)",
                    creds.user,
                    dbs.len()
                ),
            ));
            preview.databases = dbs;
        }
        Err(e) => {
            preview.checks.push(Check::new(
                Level::Fail,
                format!("{name}: login failed: {e:#}"),
            ));
            return preview;
        }
    }

    if !creds.has_password {
        preview.checks.push(Check::new(
            Level::Warn,
            format!("{name}: no password in env, using the local socket"),
        ));
    }

    let size_query = "SELECT coalesce(sum(pg_database_size(datname)), 0) FROM pg_database WHERE NOT datistemplate";
    if let Ok(out) = exec::capture(
        client,
        container,
        &[
            "psql",
            "-U",
            &creds.user,
            "-d",
            "postgres",
            "-Atc",
            size_query,
        ],
        &creds.env,
    )
    .await
    {
        preview.est_bytes = out.trim().parse().ok();
    }
    preview
}

pub(super) async fn backup(
    client: &Docker,
    container: &str,
    dir: &Path,
    report: &Reporter,
) -> anyhow::Result<Output> {
    let creds = credentials(client, container).await?;
    report.log(format!("user {}, password: {}", creds.user, creds.source));

    let databases = list_databases(client, container, &creds.user, &creds.env).await?;
    if databases.is_empty() {
        bail!("no databases found");
    }
    report.log(format!("databases: {}", databases.join(", ")));

    let mut output = Output::default();
    let mut used = HashSet::from(["globals.sql".to_string()]);

    report.set_file("globals.sql");
    match exec::to_file(
        client,
        container,
        &["pg_dumpall", "-U", &creds.user, "--globals-only"],
        &creds.env,
        &dir.join("globals.sql"),
        report.cancel(),
        |b| report.progress(b),
    )
    .await
    {
        Ok(bytes) => {
            report.log(format!("globals.sql ✓ {}", super::human_bytes(bytes)));
            output
                .files
                .push(super::FileEntry::new("globals.sql", bytes));
        }
        Err(e) if e.is::<super::Cancelled>() => return Err(e),
        Err(e) => output.warnings.push(format!(
            "roles and tablespaces not saved (globals.sql): {e:#}"
        )),
    }

    let mut done_before: u64 = output.files.iter().map(|f| f.bytes).sum();
    for db in &databases {
        let file_name = super::unique_name(&super::sanitize(db), ".dump", &mut used);
        report.set_file(&file_name);
        report.log(format!("pg_dump -Fc {db} → {file_name}"));
        let mut env = creds.env.clone();
        env.push(format!("PGDATABASE={db}"));
        let bytes = exec::to_file(
            client,
            container,
            &["pg_dump", "-U", &creds.user, "-Fc"],
            &env,
            &dir.join(&file_name),
            report.cancel(),
            |b| report.progress(done_before + b),
        )
        .await
        .with_context(|| format!("pg_dump of {db} failed"))?;
        report.log(format!("{file_name} ✓ {}", super::human_bytes(bytes)));
        done_before += bytes;
        output.files.push(super::FileEntry::new(&file_name, bytes));
    }
    Ok(output)
}

async fn list_databases(
    client: &Docker,
    container: &str,
    user: &str,
    pg_env: &[String],
) -> anyhow::Result<Vec<String>> {
    let query =
        "SELECT datname FROM pg_database WHERE NOT datistemplate AND datallowconn ORDER BY 1";
    let mut last_error = None;
    for maintenance_db in ["postgres", "template1"] {
        match exec::capture(
            client,
            container,
            &["psql", "-U", user, "-d", maintenance_db, "-Atc", query],
            pg_env,
        )
        .await
        {
            Ok(out) => {
                return Ok(out
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(String::from)
                    .collect());
            }
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.expect("loop ran at least once")).context("cannot list databases")
}
