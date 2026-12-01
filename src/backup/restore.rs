use super::verify::{self, ManifestRead};
use super::{exec, helper, mongo, mysql, postgres};
use anyhow::{Context, bail};
use bollard::Docker;
use bollard::models::{ContainerCreateBody, HostConfig};
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Postgres,
    MySql,
    Mongo,
    Redis,
    MinIo,
    Volumes,
    Nothing,
}

pub(crate) fn kind_of(manifest: &ManifestRead) -> anyhow::Result<Kind> {
    Ok(match verify::kind_tag(manifest)? {
        "postgres" => Kind::Postgres,
        "mysql" => Kind::MySql,
        "mongo" => Kind::Mongo,
        "minio" => Kind::MinIo,
        "redis" => Kind::Redis,
        "volumes" => Kind::Volumes,
        _ => Kind::Nothing,
    })
}

fn valid_volume_target(volume: &str) -> bool {
    if volume.starts_with('/') {
        return !volume.contains([':', ',']) && super::data_bind(volume);
    }
    let mut chars = volume.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn problems_in(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| l.contains("ERROR") || l.contains("error:") || l.starts_with("Failed"))
        .filter(|l| !(l.contains("role \"") && l.contains("already exists")))
        .map(|l| l.chars().take(300).collect())
        .collect()
}

pub(crate) enum Tested {
    Restored(Vec<String>),
    Checked(String),
}

pub(crate) fn describe(dir: &Path, manifest: &ManifestRead, container: &str) -> Vec<String> {
    let mut lines = vec![format!("restore {} ({})", dir.display(), manifest.strategy)];
    let Ok(kind) = kind_of(manifest) else {
        lines.push("  unknown backup type: this dockvault cannot restore it".to_string());
        return lines;
    };
    match kind {
        Kind::Postgres | Kind::MySql => {
            lines.push(format!("  into container {container}"));
            for f in &manifest.files {
                let what = f.source.as_deref().unwrap_or(&f.name);
                lines.push(format!(
                    "  {} → database {what} is dropped and recreated",
                    f.name
                ));
            }
        }
        Kind::Mongo => {
            lines.push(format!("  into container {container}"));
            lines.push(
                "  dump.archive.gz → every collection in it is dropped and restored".to_string(),
            );
        }
        Kind::MinIo => {
            lines.push(format!("  into container {container} through its S3 API"));
            lines.push(
                "  every bucket in the backup is synced: objects not in the backup are deleted"
                    .to_string(),
            );
        }
        Kind::Redis => lines.push(
            "  redis is restored by hand: stop it, put dump.rdb into its data folder, start it"
                .to_string(),
        ),
        Kind::Volumes => {
            for f in &manifest.files {
                let volume = f.source.as_deref().unwrap_or("?");
                if volume.starts_with('/') {
                    lines.push(format!(
                        "  {} → folder {volume}: files from the backup are written over, other files stay",
                        f.name
                    ));
                } else {
                    lines.push(format!(
                        "  {} → volume {volume} is emptied and refilled",
                        f.name
                    ));
                }
            }
        }
        Kind::Nothing => lines.push("  nothing to restore".to_string()),
    }
    lines
}

fn volume_of(file: &verify::ManifestFile) -> Option<String> {
    file.source.clone().or_else(|| {
        file.name
            .strip_prefix("volumes/")?
            .strip_suffix(".gz")
            .unwrap_or(&file.name["volumes/".len()..])
            .strip_suffix(".tar")
            .map(String::from)
    })
}

pub(crate) async fn restore(
    client: &Docker,
    dir: &Path,
    container: &str,
    with_users: bool,
    log: impl Fn(String),
) -> anyhow::Result<Vec<String>> {
    let report = verify::verify_dir(dir);
    if !report.ok() {
        bail!(
            "backup does not pass verification, not restoring: {}",
            report.problems.join("; ")
        );
    }
    let manifest = verify::read_manifest(dir)?;
    let mut steps = 0;
    let mut warnings = Vec::new();
    let mut note = |what: &str, text: &str| {
        for problem in problems_in(text) {
            log(format!("! {what}: {problem}"));
            warnings.push(format!("{what}: {problem}"));
        }
    };
    match kind_of(&manifest)? {
        Kind::Postgres => {
            let (user, env) = postgres::login(client, container).await?;
            for f in manifest
                .files
                .iter()
                .filter(|f| verify::base_name(&f.name) == "globals.sql")
            {
                log(format!("{}: roles and tablespaces", f.name));
                let text = exec::from_file(
                    client,
                    container,
                    &["psql", "-U", &user, "-d", "postgres", "-q"],
                    &env,
                    &dir.join(&f.name),
                )
                .await
                .context("restoring globals.sql failed")?;
                note(&f.name, &text);
            }
            for f in manifest.files.iter().filter(|f| f.name.ends_with(".dump")) {
                log(format!("{}: pg_restore --clean --create", f.name));
                let maintenance =
                    if f.source.as_deref() == Some("postgres") || f.name == "postgres.dump" {
                        "template1"
                    } else {
                        "postgres"
                    };
                exec::from_file(
                    client,
                    container,
                    &[
                        "pg_restore",
                        "-U",
                        &user,
                        "-d",
                        maintenance,
                        "--clean",
                        "--if-exists",
                        "--create",
                        "--exit-on-error",
                    ],
                    &env,
                    &dir.join(&f.name),
                )
                .await
                .with_context(|| format!("restoring {} failed", f.name))?;
                steps += 1;
            }
        }
        Kind::MySql => {
            let (client_bin, user, env) = mysql::login(client, container).await?;
            let mut files: Vec<&verify::ManifestFile> = manifest
                .files
                .iter()
                .filter(|f| with_users || verify::base_name(&f.name) != "users.sql")
                .collect();
            files.sort_by_key(|f| verify::base_name(&f.name) != "users.sql");
            if !with_users
                && manifest
                    .files
                    .iter()
                    .any(|f| verify::base_name(&f.name) == "users.sql")
            {
                log(
                    "users.sql skipped (it would also reset root): pass --with-users to apply it"
                        .to_string(),
                );
            }
            for f in files {
                log(format!("{}: {client_bin} < file", f.name));
                let text = exec::from_file(
                    client,
                    container,
                    &[client_bin, "-u", &user],
                    &env,
                    &dir.join(&f.name),
                )
                .await
                .with_context(|| format!("restoring {} failed", f.name))?;
                note(&f.name, &text);
                if verify::base_name(&f.name) != "users.sql" {
                    steps += 1;
                }
            }
        }
        Kind::Volumes => {
            helper::ensure_image(client, helper::ALPINE_IMAGE, &log).await?;
            for f in &manifest.files {
                let volume =
                    volume_of(f).with_context(|| format!("unknown volume for {}", f.name))?;
                if !valid_volume_target(&volume) {
                    bail!(
                        "refusing to restore into `{volume}`: not a volume name or a data folder"
                    );
                }
                log(format!("{}: volume {volume}", f.name));
                let id = helper::start(
                    client,
                    helper::Spec {
                        image: helper::ALPINE_IMAGE,
                        binds: vec![format!("{volume}:/data")],
                        network: Some("none"),
                        user: None,
                    },
                )
                .await?;
                let result = exec::from_file(
                    client,
                    &id,
                    &[
                        "sh",
                        "-c",
                        if volume.starts_with('/') {
                            "tar -xf - -C /data"
                        } else {
                            "find /data -mindepth 1 -delete && tar -xf - -C /data"
                        },
                    ],
                    &[],
                    &dir.join(&f.name),
                )
                .await;
                helper::remove(client, &id).await;
                let text = result.with_context(|| format!("restoring volume {volume} failed"))?;
                note(&f.name, &text);
                steps += 1;
            }
        }
        Kind::Mongo => {
            let login = mongo::login(client, container).await?;
            log("dump.archive.gz: mongorestore --drop".to_string());
            let users = if with_users {
                ""
            } else {
                log("users and roles skipped (they would also reset root): pass --with-users to apply them".to_string());
                " --nsExclude=admin.system.users --nsExclude=admin.system.roles"
            };
            let script = mongo::with_config(&format!(
                "mongorestore {} --archive --drop --quiet{users}",
                login.args
            ));
            let text = exec::from_file(
                client,
                container,
                &["sh", "-c", &script],
                &login.env,
                &dir.join(mongo::FILE),
            )
            .await
            .context("mongorestore failed")?;
            note(mongo::FILE, &text);
            steps += 1;
        }
        Kind::MinIo => {
            super::minio::restore(client, container, dir, &log).await?;
            steps += 1;
        }
        Kind::Redis => bail!(
            "redis cannot be restored while it runs: stop the container, copy \
             `gunzip -c dump.rdb.gz` into its data volume as dump.rdb, then start it"
        ),
        Kind::Nothing => bail!("this backup has nothing to restore"),
    }
    if steps == 0 {
        bail!("nothing was restored: the backup has no database or volume files to apply");
    }
    Ok(warnings)
}

fn random_password() -> anyhow::Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 18];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("cannot read /dev/urandom for a test password")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

async fn ready(client: &Docker, id: &str, kind: Kind, password: &str) -> bool {
    let probe: Vec<&str> = match kind {
        Kind::Mongo => vec![
            "sh",
            "-c",
            "[ \"$(cat /proc/1/comm)\" = mongod ] && c=$(command -v mongosh || command -v mongo) && \"$c\" --quiet --eval 'db.runCommand({ping:1}).ok'",
        ],
        Kind::Postgres => vec![
            "psql", "-U", "postgres", "-d", "postgres", "-Atc", "SELECT 1",
        ],
        _ => vec![
            "sh",
            "-c",
            "c=$(command -v mariadb || command -v mysql) && \"$c\" -uroot -e 'SELECT 1'",
        ],
    };
    let env = match kind {
        Kind::Postgres | Kind::Mongo => Vec::new(),
        _ => vec![format!("MYSQL_PWD={password}")],
    };
    exec::capture(client, id, &probe, &env).await.is_ok()
}

pub(crate) async fn test_restore(
    client: &Docker,
    dir: &Path,
    log: impl Fn(String),
) -> anyhow::Result<Tested> {
    let manifest = verify::read_manifest(dir)?;
    let kind = kind_of(&manifest)?;
    if !matches!(kind, Kind::Postgres | Kind::MySql | Kind::Mongo) {
        let report = verify::verify_dir(dir);
        if !report.ok() {
            bail!("{}", report.problems.join("; "));
        }
        return Ok(Tested::Checked(
            "files verified (structure and sha256); this kind cannot be test-restored".to_string(),
        ));
    }
    if manifest.image.is_empty() {
        bail!("manifest has no image, cannot start a test container");
    }
    helper::ensure_image(client, &manifest.image, &log).await?;
    let password = random_password()?;
    let env = match kind {
        Kind::Postgres => vec![format!("POSTGRES_PASSWORD={password}")],
        Kind::Mongo => vec![
            "MONGO_INITDB_ROOT_USERNAME=root".to_string(),
            format!("MONGO_INITDB_ROOT_PASSWORD={password}"),
        ],
        _ => vec![
            format!("MARIADB_ROOT_PASSWORD={password}"),
            format!("MYSQL_ROOT_PASSWORD={password}"),
        ],
    };
    let body = ContainerCreateBody {
        image: Some(manifest.image.clone()),
        env: Some(env),
        labels: Some(helper::labels()),
        host_config: Some(HostConfig {
            network_mode: Some("none".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let created = client
        .create_container(None, body)
        .await
        .context("cannot create the test container")?;
    let id = created.id;
    let result = async {
        client
            .start_container(&id, None)
            .await
            .context("cannot start the test container")?;
        log(format!("started a throwaway {} container", manifest.image));
        let mut up = false;
        for _ in 0..120 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if ready(client, &id, kind, &password).await {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if ready(client, &id, kind, &password).await {
                    up = true;
                    break;
                }
            }
        }
        if !up {
            bail!("the test database did not start within 2 minutes");
        }
        let warnings = restore(client, dir, &id, false, &log).await?;
        let mut lines =
            sanity(client, &id, kind, &password, &expected_databases(&manifest)).await?;
        lines.extend(warnings.into_iter().map(|w| format!("warning: {w}")));
        Ok(Tested::Restored(lines))
    }
    .await;
    helper::remove(client, &id).await;
    result
}

fn expected_databases(manifest: &ManifestRead) -> Vec<String> {
    manifest
        .files
        .iter()
        .filter(|f| {
            let base = verify::base_name(&f.name);
            base.ends_with(".dump") || (base.ends_with(".sql") && base != "users.sql")
        })
        .filter_map(|f| f.source.clone())
        .filter(|db| db != "postgres")
        .collect()
}

fn compare(found: &[(String, u64)], expected: &[String]) -> anyhow::Result<()> {
    let missing: Vec<&String> = expected
        .iter()
        .filter(|db| !found.iter().any(|(name, _)| name == *db))
        .collect();
    if !missing.is_empty() {
        bail!(
            "database(s) from the backup missing after the test restore: {}",
            missing
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if found.is_empty() {
        bail!("no databases found after the test restore");
    }
    Ok(())
}

async fn sanity(
    client: &Docker,
    id: &str,
    kind: Kind,
    password: &str,
    expected: &[String],
) -> anyhow::Result<Vec<String>> {
    let unit = if kind == Kind::Mongo {
        "collection(s)"
    } else {
        "table(s)"
    };
    let (cmd, env): (Vec<&str>, Vec<String>) = match kind {
        Kind::Mongo => (
            vec![
                "sh",
                "-c",
                "c=$(command -v mongosh || command -v mongo) && \"$c\" --quiet -u root -p \"$IC_PW\" --authenticationDatabase admin --eval \"db.adminCommand({listDatabases:1}).databases.filter(d => !['admin','local','config'].includes(d.name)).forEach(d => print(d.name + ' ' + db.getSiblingDB(d.name).getCollectionNames().length))\"",
            ],
            vec![format!("IC_PW={password}")],
        ),
        Kind::Postgres => (
            vec![
                "sh",
                "-c",
                "set -e; for db in $(psql -U postgres -Atc \"SELECT datname FROM pg_database WHERE NOT datistemplate AND datname <> 'postgres'\"); do echo \"$db $(psql -U postgres -d \"$db\" -Atc \"SELECT count(*) FROM information_schema.tables WHERE table_schema NOT IN ('pg_catalog','information_schema')\")\"; done",
            ],
            Vec::new(),
        ),
        _ => (
            vec![
                "sh",
                "-c",
                "c=$(command -v mariadb || command -v mysql) && \"$c\" -uroot -N -B -e \"SELECT s.schema_name, COUNT(t.table_name) FROM information_schema.schemata s LEFT JOIN information_schema.tables t ON t.table_schema = s.schema_name WHERE s.schema_name NOT IN ('mysql','sys','information_schema','performance_schema') GROUP BY s.schema_name\"",
            ],
            vec![format!("MYSQL_PWD={password}")],
        ),
    };
    let out = exec::capture(client, id, &cmd, &env).await?;
    let mut found = Vec::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let mut parts = line.split_whitespace();
        let db = parts.next().unwrap_or_default().to_string();
        let count = parts
            .next()
            .and_then(|n| n.parse::<u64>().ok())
            .with_context(|| format!("unexpected sanity output: {line}"))?;
        found.push((db, count));
    }
    compare(&found, expected)?;
    Ok(found
        .iter()
        .map(|(db, n)| {
            let empty = if *n == 0 { " (empty)" } else { "" };
            format!("database {db}: {n} {unit} restored{empty}")
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(strategy: &str, files: &[(&str, Option<&str>)]) -> ManifestRead {
        serde_json::from_value(serde_json::json!({
            "service": "s", "strategy": strategy, "status": "ok", "container": "c", "image": "i",
            "files": files.iter().map(|(n, src)| serde_json::json!({"name": n, "bytes": 1, "source": src})).collect::<Vec<_>>()
        }))
        .unwrap()
    }

    #[test]
    fn kinds_and_plan() {
        let pg = manifest(
            "pg_dump all databases + globals",
            &[("shop.dump", Some("shop"))],
        );
        assert_eq!(kind_of(&pg).unwrap(), Kind::Postgres);
        let plan = describe(Path::new("/b"), &pg, "db1");
        assert!(plan.iter().any(|l| l.contains("database shop is dropped")));
        let vol = manifest("tar 1 volume(s)", &[("volumes/a_b.tar", Some("a/b"))]);
        assert_eq!(kind_of(&vol).unwrap(), Kind::Volumes);
        assert_eq!(volume_of(&vol.files[0]).as_deref(), Some("a/b"));
        let old = manifest("tar 1 volume(s)", &[("volumes/data.tar", None)]);
        assert_eq!(volume_of(&old.files[0]).as_deref(), Some("data"));
        assert_eq!(
            kind_of(&manifest("nothing to back up", &[])).unwrap(),
            Kind::Nothing
        );
        assert!(kind_of(&manifest("something new", &[])).is_err());
        let mut tagged = manifest("any text", &[]);
        tagged.kind = Some("mongo".into());
        assert_eq!(kind_of(&tagged).unwrap(), Kind::Mongo);
        tagged.kind = Some("future".into());
        assert!(kind_of(&tagged).is_err());
    }

    #[test]
    fn restore_targets_are_checked() {
        assert!(valid_volume_target("shop_pgdata"));
        assert!(valid_volume_target("a.b-c_1"));
        assert!(!valid_volume_target("/"));
        assert!(!valid_volume_target("/etc"));
        assert!(!valid_volume_target("vol:/x"));
        assert!(!valid_volume_target("../x"));
        assert!(!valid_volume_target(""));
        let tmp = std::env::temp_dir().join(format!("ic-target-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        assert!(valid_volume_target(tmp.to_str().unwrap()));
        assert!(!valid_volume_target(&format!("{}:/etc", tmp.display())));
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn sanity_compares_with_the_manifest() {
        let pg = manifest(
            "pg_dump all databases + globals",
            &[
                ("globals.sql.gz", None),
                ("postgres.dump", Some("postgres")),
                ("shop.dump", Some("shop")),
                ("crm.dump", Some("crm")),
            ],
        );
        let expected = expected_databases(&pg);
        assert_eq!(expected, vec!["shop".to_string(), "crm".to_string()]);
        let found = vec![("shop".to_string(), 3), ("crm".to_string(), 0)];
        assert!(compare(&found, &expected).is_ok());
        let missing = vec![("shop".to_string(), 3)];
        assert!(compare(&missing, &expected).is_err());
        assert!(compare(&[], &[]).is_err());
        assert!(problems_in("CREATE ROLE\nERROR:  role \"app\" already exists\nok").is_empty());
        assert_eq!(
            problems_in("ERROR:  permission denied for schema public\nok"),
            vec!["ERROR:  permission denied for schema public".to_string()]
        );
    }
}
