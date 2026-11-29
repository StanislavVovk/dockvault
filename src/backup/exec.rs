use anyhow::{Context, bail};
use bollard::Docker;
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecResults};
use futures_util::StreamExt;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

const STDERR_LIMIT: usize = 4096;

async fn start(
    client: &Docker,
    container: &str,
    cmd: &[&str],
    env: &[String],
) -> anyhow::Result<(String, StartExecResults)> {
    let options = CreateExecOptions {
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        cmd: Some(cmd.iter().map(|s| s.to_string()).collect()),
        env: Some(env.to_vec()),
        ..Default::default()
    };
    let exec = client
        .create_exec(container, options)
        .await
        .with_context(|| format!("cannot create exec `{}` in {container}", cmd[0]))?;
    let started = client
        .start_exec(&exec.id, None)
        .await
        .with_context(|| format!("cannot start `{}` in {container}", cmd[0]))?;
    Ok((exec.id, started))
}

async fn check_exit(
    client: &Docker,
    exec_id: &str,
    cmd: &[&str],
    stderr: &str,
) -> anyhow::Result<()> {
    let code = client
        .inspect_exec(exec_id)
        .await
        .with_context(|| format!("cannot read the exit code of `{}`", cmd[0]))?
        .exit_code;
    if code != Some(0) {
        let code = code.map_or("unknown".to_string(), |c| c.to_string());
        bail!("`{}` exited with code {code}: {}", cmd[0], stderr.trim());
    }
    Ok(())
}

fn push_stderr(buf: &mut String, bytes: &[u8]) {
    buf.push_str(&String::from_utf8_lossy(bytes));
    if buf.len() > STDERR_LIMIT {
        let mut cut = buf.len() - STDERR_LIMIT;
        while !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.replace_range(..cut, "…");
    }
}

pub(super) async fn capture(
    client: &Docker,
    container: &str,
    cmd: &[&str],
    env: &[String],
) -> anyhow::Result<String> {
    let (id, started) = start(client, container, cmd, env).await?;
    let StartExecResults::Attached { mut output, .. } = started else {
        bail!("exec started detached");
    };
    let mut stdout = Vec::new();
    let mut stderr = String::new();
    while let Some(chunk) = output.next().await {
        match chunk.with_context(|| format!("output of `{}` broke", cmd[0]))? {
            LogOutput::StdOut { message } => stdout.extend_from_slice(&message),
            LogOutput::StdErr { message } => push_stderr(&mut stderr, &message),
            _ => {}
        }
    }
    check_exit(client, &id, cmd, &stderr).await?;
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

pub(super) async fn to_file(
    client: &Docker,
    container: &str,
    cmd: &[&str],
    env: &[String],
    path: &Path,
    mut cancel: super::CancelReceiver,
    mut on_progress: impl FnMut(u64),
) -> anyhow::Result<u64> {
    let partial = PathBuf::from(format!("{}.partial", path.display()));
    let result = async {
        let (id, started) = start(client, container, cmd, env).await?;
        let StartExecResults::Attached { mut output, .. } = started else {
            bail!("exec started detached");
        };
        let mut file = super::create_private_file(&partial).await?;
        let mut written: u64 = 0;
        let mut stderr = String::new();
        loop {
            let chunk = tokio::select! {
                chunk = output.next() => chunk,
                _ = super::cancelled(&mut cancel) => return Err(super::Cancelled.into()),
            };
            let Some(chunk) = chunk else {
                break;
            };
            match chunk.with_context(|| format!("output of `{}` broke", cmd[0]))? {
                LogOutput::StdOut { message } => {
                    file.write_all(&message)
                        .await
                        .with_context(|| format!("cannot write {}", partial.display()))?;
                    written += message.len() as u64;
                    on_progress(written);
                }
                LogOutput::StdErr { message } => push_stderr(&mut stderr, &message),
                _ => {}
            }
        }
        file.sync_all()
            .await
            .with_context(|| format!("cannot flush {}", partial.display()))?;
        drop(file);
        check_exit(client, &id, cmd, &stderr).await?;
        if written == 0 {
            bail!("`{}` produced no output", cmd[0]);
        }
        tokio::fs::rename(&partial, path)
            .await
            .with_context(|| format!("cannot rename to {}", path.display()))?;
        Ok(written)
    }
    .await;

    if result.is_err() {
        let _ = tokio::fs::remove_file(&partial).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_keeps_the_tail() {
        let mut buf = String::new();
        push_stderr(&mut buf, "x".repeat(STDERR_LIMIT).as_bytes());
        push_stderr(&mut buf, b"FATAL: last line");
        assert!(buf.ends_with("FATAL: last line"));
        assert!(buf.len() <= STDERR_LIMIT + "…".len());
    }
}
