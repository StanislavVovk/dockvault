use super::preflight::{Check, JobPreview, Level};
use super::{Output, Reporter, exec};
use anyhow::{Context, bail};
use bollard::Docker;
use std::collections::HashSet;
use std::path::Path;

const SYSTEM_DATABASES: [&str; 4] = ["information_schema", "performance_schema", "sys", "mysql"];

struct Creds {
    user: String,
    env: Vec<String>,
    source: String,
    is_root: bool,
}

struct Tools {
    dump: &'static str,
    client: &'static str,
    mariadb: bool,
    version: String,
}

fn short_version(tool: &str, output: &str) -> String {
    output
        .split_whitespace()
        .map(|word| word.trim_end_matches(','))
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()) && word.contains('.'))
        .map_or_else(|| tool.to_string(), |v| format!("{tool} {v}"))
}

fn truthy(value: Option<&String>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("no"))
}

fn creds(user: &str, password: Option<String>, source: String, is_root: bool) -> Creds {
    Creds {
        user: user.to_string(),
        env: password
            .map(|pw| vec![format!("MYSQL_PWD={pw}")])
            .unwrap_or_default(),
        source,
        is_root,
    }
}

pub(super) async fn login(
    client: &Docker,
    container: &str,
) -> anyhow::Result<(&'static str, String, Vec<String>)> {
    let creds = credentials(client, container).await?;
    let tools = tools(client, container).await?;
    Ok((tools.client, creds.user, creds.env))
}

async fn credentials(client: &Docker, container: &str) -> anyhow::Result<Creds> {
    let env = super::container_env(client, container).await?;

    for prefix in ["MARIADB", "MYSQL"] {
        if let Some((pw, source)) =
            super::read_secret(client, container, &env, &format!("{prefix}_ROOT_PASSWORD")).await?
        {
            return Ok(creds("root", Some(pw), source, true));
        }
    }
    if truthy(env.get("MARIADB_ALLOW_EMPTY_ROOT_PASSWORD"))
        || truthy(env.get("MYSQL_ALLOW_EMPTY_PASSWORD"))
    {
        return Ok(creds("root", None, "empty root password".to_string(), true));
    }
    for prefix in ["MARIADB", "MYSQL"] {
        let Some(user) = env.get(&format!("{prefix}_USER")).filter(|u| !u.is_empty()) else {
            continue;
        };
        if let Some((pw, source)) =
            super::read_secret(client, container, &env, &format!("{prefix}_PASSWORD")).await?
        {
            return Ok(creds(user, Some(pw), source, false));
        }
    }
    bail!(
        "no credentials in the container env (MYSQL_ROOT_PASSWORD, MARIADB_ROOT_PASSWORD, MYSQL_USER + MYSQL_PASSWORD, or their *_FILE variants)"
    )
}

async fn tools(client: &Docker, container: &str) -> anyhow::Result<Tools> {
    let candidates = [
        ("mariadb-dump", "mariadb", true),
        ("mysqldump", "mysql", false),
    ];
    let mut last_error = None;
    for (dump, client_bin, mariadb) in candidates {
        match exec::capture(client, container, &[dump, "--version"], &[]).await {
            Ok(version) => {
                return Ok(Tools {
                    dump,
                    client: client_bin,
                    mariadb: mariadb || version.to_ascii_lowercase().contains("mariadb"),
                    version: short_version(dump, &version),
                });
            }
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.expect("two candidates were tried"))
        .context("neither mariadb-dump nor mysqldump works in the container")
}

async fn query(
    client: &Docker,
    container: &str,
    tools: &Tools,
    creds: &Creds,
    sql: &str,
) -> anyhow::Result<String> {
    exec::capture(
        client,
        container,
        &[tools.client, "-u", &creds.user, "-N", "-B", "-e", sql],
        &creds.env,
    )
    .await
}

fn user_databases(show_databases: &str) -> Vec<String> {
    show_databases
        .lines()
        .map(str::trim)
        .filter(|db| !db.is_empty() && !SYSTEM_DATABASES.contains(db))
        .map(String::from)
        .collect()
}

async fn list_databases(
    client: &Docker,
    container: &str,
    tools: &Tools,
    creds: &Creds,
) -> anyhow::Result<Vec<String>> {
    let out = query(client, container, tools, creds, "SHOW DATABASES")
        .await
        .context("cannot list databases")?;
    Ok(user_databases(&out))
}

fn dump_args<'a>(tools: &'a Tools, creds: &'a Creds, db: &'a str) -> Vec<&'a str> {
    let mut args = vec![
        tools.dump,
        "-u",
        creds.user.as_str(),
        "--single-transaction",
        "--quick",
        "--triggers",
        "--hex-blob",
        "--no-tablespaces",
        "--default-character-set=utf8mb4",
    ];
    if creds.is_root {
        args.extend(["--routines", "--events"]);
    }
    args.extend(["--databases", db]);
    args
}

pub(super) async fn preflight(client: &Docker, container: &str, name: &str) -> JobPreview {
    let mut preview = JobPreview::default();
    let failed = |text: String| {
        let mut p = JobPreview::default();
        p.checks
            .push(Check::new(Level::Fail, format!("{name}: {text}")));
        p
    };

    let creds = match credentials(client, container).await {
        Ok(c) => c,
        Err(e) => return failed(format!("{e:#}")),
    };
    let tools = match tools(client, container).await {
        Ok(t) => t,
        Err(e) => return failed(format!("{e:#}")),
    };
    preview.checks.push(Check::new(
        Level::Ok,
        format!("{name}: {} found", tools.version),
    ));

    let databases = match list_databases(client, container, &tools, &creds).await {
        Ok(dbs) if dbs.is_empty() => return failed("no user databases found".to_string()),
        Ok(dbs) => dbs,
        Err(e) => return failed(format!("login as {} failed: {e:#}", creds.user)),
    };
    preview.checks.push(Check::new(
        Level::Ok,
        format!(
            "{name}: login as {} ok, {} database(s)",
            creds.user,
            databases.len()
        ),
    ));
    if !creds.is_root {
        preview.checks.push(Check::new(
            Level::Warn,
            format!(
                "{name}: no root password, so only databases visible to {} and no routines, events or users",
                creds.user
            ),
        ));
    }

    let mut used = HashSet::new();
    if tools.mariadb && creds.is_root {
        used.insert("users.sql.gz".to_string());
        preview.files.push("users.sql.gz".to_string());
    }
    for db in &databases {
        preview.files.push(super::unique_name(
            &super::sanitize(db),
            ".sql.gz",
            &mut used,
        ));
    }

    let size_sql = format!(
        "SELECT COALESCE(SUM(data_length + index_length), 0) FROM information_schema.tables WHERE table_schema NOT IN ({})",
        SYSTEM_DATABASES.map(|d| format!("'{d}'")).join(", ")
    );
    if let Ok(out) = query(client, container, &tools, &creds, &size_sql).await {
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
    let tools = tools(client, container).await?;
    report.log(format!(
        "user {}, password: {} · {}",
        creds.user, creds.source, tools.version
    ));

    let databases = list_databases(client, container, &tools, &creds).await?;
    if databases.is_empty() {
        bail!("no user databases found");
    }
    report.log(format!("databases: {}", databases.join(", ")));

    let mut output = Output::default();
    let mut used = HashSet::new();
    if !creds.is_root {
        report.log(format!(
            "! note: no root password, so routines, events and users are not included and only databases visible to {} are dumped",
            creds.user
        ));
    }

    if tools.mariadb && creds.is_root {
        used.insert("users.sql.gz".to_string());
        report.set_file("users.sql.gz");
        match exec::to_file(
            client,
            container,
            &[
                tools.dump,
                "-u",
                &creds.user,
                "--system=users",
                "--insert-ignore",
            ],
            &creds.env,
            &dir.join("users.sql.gz"),
            report.cancel(),
            |b| report.progress(b),
        )
        .await
        {
            Ok(written) => {
                let bytes = written.bytes;
                report.log(format!("users.sql.gz ✓ {}", super::human_bytes(bytes)));
                output
                    .files
                    .push(super::FileEntry::new("users.sql.gz", &written));
            }
            Err(e) if e.is::<super::Cancelled>() => return Err(e),
            Err(e) => output
                .warnings
                .push(format!("users and grants not saved (users.sql.gz): {e:#}")),
        }
    }

    let mut done_before: u64 = output.files.iter().map(|f| f.bytes).sum();
    for db in &databases {
        if db.starts_with('-') {
            output.warnings.push(format!(
                "database `{db}` skipped: its name looks like an option"
            ));
            continue;
        }
        let file_name = super::unique_name(&super::sanitize(db), ".sql.gz", &mut used);
        report.set_file(&file_name);
        report.log(format!("{} {db} → {file_name}", tools.dump));
        let written = exec::to_file(
            client,
            container,
            &dump_args(&tools, &creds, db),
            &creds.env,
            &dir.join(&file_name),
            report.cancel(),
            |b| report.progress(done_before + b),
        )
        .await
        .with_context(|| format!("dump of {db} failed"))?;
        let bytes = written.bytes;
        report.log(format!("{file_name} ✓ {}", super::human_bytes(bytes)));
        done_before += written.raw;
        output
            .files
            .push(super::FileEntry::new(&file_name, &written).from(db));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_databases_are_skipped() {
        let out = "information_schema\nkiwi\nmysql\nperformance_schema\nsys\nshop\n";
        assert_eq!(
            user_databases(out),
            vec!["kiwi".to_string(), "shop".to_string()]
        );
    }

    #[test]
    fn only_root_dumps_routines_and_events() {
        let tools = Tools {
            dump: "mariadb-dump",
            client: "mariadb",
            mariadb: true,
            version: String::new(),
        };
        let root = creds("root", Some("x".into()), String::new(), true);
        let app = creds("app", Some("x".into()), String::new(), false);
        let r = dump_args(&tools, &root, "shop");
        assert!(r.contains(&"--routines") && r.contains(&"--events"));
        assert_eq!(&r[r.len() - 2..], &["--databases", "shop"]);
        let a = dump_args(&tools, &app, "shop");
        assert!(!a.contains(&"--routines") && a.contains(&"--single-transaction"));
        assert!(!r.iter().any(|arg| arg.contains("MYSQL_PWD") || *arg == "x"));
    }

    #[test]
    fn versions_are_short() {
        assert_eq!(
            short_version(
                "mysqldump",
                "mysqldump  Ver 8.4.13 for Linux on x86_64 (MySQL Community Server - GPL)"
            ),
            "mysqldump 8.4.13"
        );
        assert_eq!(
            short_version(
                "mariadb-dump",
                "mariadb-dump from 13.1.2-MariaDB, client 10.20 for debian-linux-gnu (x86_64)"
            ),
            "mariadb-dump 13.1.2-MariaDB"
        );
        assert_eq!(short_version("mysqldump", "garbage"), "mysqldump");
    }

    #[test]
    fn truthy_flags() {
        assert!(truthy(Some(&"yes".to_string())));
        assert!(truthy(Some(&"1".to_string())));
        assert!(!truthy(Some(&"0".to_string())));
        assert!(!truthy(Some(&"no".to_string())));
        assert!(!truthy(Some(&String::new())));
        assert!(!truthy(None));
    }
}
