use super::preflight::{Check, JobPreview, Level};
use super::{Output, Reporter, exec};
use anyhow::Context;
use bollard::Docker;
use std::path::Path;

pub(super) const FILE: &str = "dump.archive.gz";
pub(crate) const MAGIC: [u8; 4] = [0x6d, 0xe2, 0x99, 0x81];

pub(super) struct Login {
    pub(super) args: String,
    pub(super) env: Vec<String>,
    pub(super) describe: String,
}

pub(super) fn yaml_password(password: &str) -> String {
    format!("password: '{}'", password.replace('\'', "''"))
}

pub(super) async fn login(client: &Docker, container: &str) -> anyhow::Result<Login> {
    let vars = super::container_env(client, container).await?;
    let user = super::read_secret(client, container, &vars, "MONGO_INITDB_ROOT_USERNAME").await?;
    let password =
        super::read_secret(client, container, &vars, "MONGO_INITDB_ROOT_PASSWORD").await?;
    Ok(match (user, password) {
        (Some((user, _)), Some((password, source))) => Login {
            args: "--username \"$IC_USER\" --authenticationDatabase admin --config /dev/fd/3"
                .to_string(),
            env: vec![
                format!("IC_USER={user}"),
                format!("IC_CFG={}", yaml_password(&password)),
            ],
            describe: format!("user {user}, password: {source}"),
        },
        _ => Login {
            args: String::new(),
            env: vec!["IC_CFG=".to_string()],
            describe: "no root user set, connecting without a password".to_string(),
        },
    })
}

pub(super) fn with_config(command: &str) -> String {
    format!("{{ printf '%s\\n' \"$IC_CFG\" | {{ {command} 3<&0 0<&4; }}; }} 4<&0")
}

pub(super) async fn preflight(client: &Docker, container: &str, name: &str) -> JobPreview {
    let mut preview = JobPreview::default();
    match exec::capture(
        client,
        container,
        &["sh", "-c", "command -v mongodump"],
        &[],
    )
    .await
    {
        Ok(_) => {
            preview.checks.push(Check::new(
                Level::Ok,
                format!("{name}: mongodump found, all databases in one archive"),
            ));
            preview.files.push(FILE.to_string());
        }
        Err(_) => preview.checks.push(Check::new(
            Level::Fail,
            format!("{name}: mongodump is not in the container (mongo image without tools)"),
        )),
    }
    if let Err(e) = login(client, container).await {
        preview
            .checks
            .push(Check::new(Level::Fail, format!("{name}: {e:#}")));
    }
    preview
}

pub(super) async fn backup(
    client: &Docker,
    container: &str,
    dir: &Path,
    report: &Reporter,
) -> anyhow::Result<Output> {
    let login = login(client, container).await?;
    report.log(login.describe.clone());
    report.set_file(FILE);
    let script = with_config(&format!("mongodump {} --archive --quiet", login.args));
    let written = exec::to_file(
        client,
        container,
        &["sh", "-c", &script],
        &login.env,
        &dir.join(FILE),
        report.cancel(),
        |b| report.progress(b),
    )
    .await
    .context("mongodump failed")?;
    report.log(format!("{FILE} ✓ {}", super::human_bytes(written.bytes)));
    let mut output = Output::default();
    output.files.push(super::FileEntry::new(FILE, &written));
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_is_quoted_for_yaml() {
        assert_eq!(yaml_password("it's: #x"), "password: 'it''s: #x'");
    }
}
