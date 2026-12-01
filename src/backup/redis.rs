use super::preflight::{Check, JobPreview, Level};
use super::{Output, Reporter, exec};
use anyhow::{Context, bail};
use bollard::Docker;
use std::path::Path;
use std::time::Duration;

pub(super) const FILE: &str = "dump.rdb.gz";

const ERROR_REPLIES: [&str; 8] = [
    "ERR",
    "NOAUTH",
    "WRONGPASS",
    "NOPERM",
    "LOADING",
    "MISCONF",
    "BUSY",
    "READONLY",
];

fn is_error_reply(out: &str) -> bool {
    let first = out.split_whitespace().next().unwrap_or("");
    ERROR_REPLIES.contains(&first)
}

struct Session {
    cli: String,
    env: Vec<String>,
}

async fn session(client: &Docker, container: &str) -> anyhow::Result<Session> {
    let cli = exec::capture(
        client,
        container,
        &[
            "sh",
            "-c",
            "command -v redis-cli || command -v valkey-cli || command -v keydb-cli",
        ],
        &[],
    )
    .await
    .context("no redis-cli, valkey-cli or keydb-cli in the container")?
    .trim()
    .to_string();
    let vars = super::container_env(client, container).await?;
    let mut env = Vec::new();
    for key in ["REDIS_PASSWORD", "VALKEY_PASSWORD", "KEYDB_PASSWORD"] {
        if let Some((password, _)) = super::read_secret(client, container, &vars, key).await? {
            env.push(format!("REDISCLI_AUTH={password}"));
            break;
        }
    }
    Ok(Session { cli, env })
}

impl Session {
    async fn run(&self, client: &Docker, container: &str, args: &[&str]) -> anyhow::Result<String> {
        let mut cmd = vec![self.cli.as_str(), "--no-auth-warning"];
        cmd.extend_from_slice(args);
        let out = exec::capture(client, container, &cmd, &self.env).await?;
        let out = out.trim().to_string();
        if is_error_reply(&out) {
            bail!("{} {}: {out}", self.cli, args.join(" "));
        }
        Ok(out)
    }

    async fn config(&self, client: &Docker, container: &str, key: &str) -> Option<String> {
        self.run(client, container, &["CONFIG", "GET", key])
            .await
            .ok()
            .and_then(|out| out.lines().nth(1).map(str::to_string))
            .filter(|v| !v.is_empty())
    }

    async fn number(&self, client: &Docker, container: &str, args: &[&str]) -> anyhow::Result<i64> {
        let out = self.run(client, container, args).await?;
        out.lines()
            .next()
            .and_then(|l| l.trim().parse().ok())
            .with_context(|| format!("unexpected answer to {}: {out}", args.join(" ")))
    }
}

pub(super) async fn preflight(client: &Docker, container: &str, name: &str) -> JobPreview {
    let mut preview = JobPreview::default();
    match session(client, container).await {
        Ok(s) => match s.run(client, container, &["PING"]).await {
            Ok(out) if out == "PONG" => {
                preview.checks.push(Check::new(
                    Level::Ok,
                    format!("{name}: redis answers, a BGSAVE snapshot will be copied"),
                ));
                preview.files.push(FILE.to_string());
                if let Ok(info) = s.run(client, container, &["INFO", "memory"]).await {
                    preview.est_bytes = info
                        .lines()
                        .find_map(|l| l.strip_prefix("used_memory:"))
                        .and_then(|v| v.trim().parse().ok());
                }
            }
            Ok(out) => preview.checks.push(Check::new(
                Level::Fail,
                format!("{name}: PING answered {out}"),
            )),
            Err(e) => preview
                .checks
                .push(Check::new(Level::Fail, format!("{name}: {e:#}"))),
        },
        Err(e) => preview
            .checks
            .push(Check::new(Level::Fail, format!("{name}: {e:#}"))),
    }
    preview
}

pub(super) async fn backup(
    client: &Docker,
    container: &str,
    dir: &Path,
    report: &Reporter,
) -> anyhow::Result<Output> {
    let s = session(client, container).await?;
    let requested_at = s.number(client, container, &["TIME"]).await?;
    match s.run(client, container, &["BGSAVE"]).await {
        Ok(out) => report.log(format!("BGSAVE: {out}")),
        Err(e) if format!("{e:#}").contains("in progress") => {
            report.log("a background save is already running, waiting for it".to_string())
        }
        Err(e) => return Err(e).context("BGSAVE failed"),
    }
    let wait = async {
        for _ in 0..1800 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let info = s.run(client, container, &["INFO", "persistence"]).await?;
            if info.contains("rdb_bgsave_in_progress:1") {
                continue;
            }
            if s.number(client, container, &["LASTSAVE"]).await? >= requested_at {
                if !info.contains("rdb_last_bgsave_status:ok") {
                    bail!("BGSAVE finished with an error, see the redis log");
                }
                return Ok(());
            }
        }
        bail!("BGSAVE did not finish within 15 minutes")
    };
    super::with_cancel(report.cancel(), wait).await?;
    let mut output = Output::default();
    let dir_in = s.config(client, container, "dir").await;
    let file_in = s.config(client, container, "dbfilename").await;
    if dir_in.is_none() || file_in.is_none() {
        output.warnings.push(
            "CONFIG GET is not allowed, the dump was taken from the default /data/dump.rdb"
                .to_string(),
        );
    }
    let source = format!(
        "{}/{}",
        dir_in.as_deref().unwrap_or("/data").trim_end_matches('/'),
        file_in.as_deref().unwrap_or("dump.rdb")
    );
    report.set_file(FILE);
    report.log(format!("copying {source}"));
    let written = exec::to_file(
        client,
        container,
        &["cat", &source],
        &[],
        &dir.join(FILE),
        report.cancel(),
        |b| report.progress(b),
    )
    .await
    .with_context(|| format!("cannot copy {source}"))?;
    report.log(format!("{FILE} ✓ {}", super::human_bytes(written.bytes)));
    output
        .files
        .push(super::FileEntry::new(FILE, &written).from(&source));
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_replies_are_recognised() {
        assert!(is_error_reply("NOPERM this user has no permissions"));
        assert!(is_error_reply("LOADING Redis is loading the dataset"));
        assert!(is_error_reply("ERR unknown command"));
        assert!(!is_error_reply("Background saving started"));
        assert!(!is_error_reply("1733000000"));
    }
}
