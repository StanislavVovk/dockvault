use anyhow::{Context, bail};
use bollard::Docker;
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecResults};
use flate2::Compression;
use flate2::write::GzEncoder;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

const STDERR_LIMIT: usize = 4096;

pub(crate) fn is_gzip(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "gz")
}

async fn start(
    client: &Docker,
    container: &str,
    cmd: &[&str],
    env: &[String],
) -> anyhow::Result<(String, StartExecResults)> {
    start_with(client, container, cmd, env, false).await
}

async fn start_with(
    client: &Docker,
    container: &str,
    cmd: &[&str],
    env: &[String],
    stdin: bool,
) -> anyhow::Result<(String, StartExecResults)> {
    let options = CreateExecOptions {
        attach_stdin: Some(stdin),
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
    let mut code = None;
    for _ in 0..100 {
        let inspect = client
            .inspect_exec(exec_id)
            .await
            .with_context(|| format!("cannot read the exit code of `{}`", cmd[0]))?;
        code = inspect.exit_code;
        if inspect.running != Some(true) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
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
    capture_with(client, container, cmd, env, |line| Some(line.to_string())).await
}

/// Takes the finished lines out of `pending` and leaves the unfinished rest in it.
fn drain_lines(pending: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    while let Some(end) = pending.iter().position(|b| *b == b'\n') {
        lines.push(pending.drain(..=end).collect());
    }
    lines
}

/// Like `capture`, but shows every stderr line to `on_stderr` as it arrives. What it returns is
/// kept for the error message.
pub(super) async fn capture_with(
    client: &Docker,
    container: &str,
    cmd: &[&str],
    env: &[String],
    mut on_stderr: impl FnMut(&str) -> Option<String>,
) -> anyhow::Result<String> {
    let (id, started) = start(client, container, cmd, env).await?;
    let StartExecResults::Attached { mut output, .. } = started else {
        bail!("exec started detached");
    };
    let mut stdout = Vec::new();
    let mut stderr = String::new();
    let mut pending = Vec::new();
    let mut take_line = |line: &[u8]| {
        if let Some(text) = on_stderr(String::from_utf8_lossy(line).trim_end()) {
            push_stderr(&mut stderr, format!("{text}\n").as_bytes());
        }
    };
    while let Some(chunk) = output.next().await {
        match chunk.with_context(|| format!("output of `{}` broke", cmd[0]))? {
            LogOutput::StdOut { message } => stdout.extend_from_slice(&message),
            LogOutput::StdErr { message } => {
                pending.extend_from_slice(&message);
                for line in drain_lines(&mut pending) {
                    take_line(&line);
                }
            }
            _ => {}
        }
    }
    if !pending.is_empty() {
        take_line(&pending);
    }
    check_exit(client, &id, cmd, &stderr).await?;
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

pub(super) async fn from_file(
    client: &Docker,
    container: &str,
    cmd: &[&str],
    env: &[String],
    path: &Path,
) -> anyhow::Result<String> {
    let (id, started) = start_with(client, container, cmd, env, true).await?;
    let StartExecResults::Attached {
        mut output,
        mut input,
    } = started
    else {
        bail!("exec started detached");
    };
    let (chunks_tx, mut chunks_rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(4);
    let source = path.to_path_buf();
    let gzip = is_gzip(path);
    let producer = tokio::task::spawn_blocking(move || {
        let file = match std::fs::File::open(&source) {
            Ok(f) => f,
            Err(e) => {
                let _ = chunks_tx.blocking_send(Err(e));
                return;
            }
        };
        let mut reader: Box<dyn std::io::Read> = if gzip {
            Box::new(flate2::read::GzDecoder::new(std::io::BufReader::new(file)))
        } else {
            Box::new(std::io::BufReader::new(file))
        };
        let mut buf = vec![0u8; 1 << 16];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    if chunks_tx.blocking_send(Ok(buf[..n].to_vec())).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = chunks_tx.blocking_send(Err(e));
                    return;
                }
            }
        }
    });
    let shown = path.display().to_string();
    let writer = async move {
        let result = async {
            while let Some(chunk) = chunks_rx.recv().await {
                let chunk = chunk.with_context(|| format!("cannot read {shown}"))?;
                input.write_all(&chunk).await?;
            }
            anyhow::Ok(())
        }
        .await;
        drop(chunks_rx);
        let _ = input.shutdown().await;
        drop(input);
        result
    };
    let reader = async {
        let mut text = String::new();
        while let Some(chunk) = output.next().await {
            match chunk? {
                LogOutput::StdOut { message } | LogOutput::StdErr { message } => {
                    push_stderr(&mut text, &message)
                }
                _ => {}
            }
        }
        anyhow::Ok(text)
    };
    let exited = async {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if let Ok(inspect) = client.inspect_exec(&id).await
                && inspect.running == Some(false)
            {
                return;
            }
        }
    };
    let feed = async {
        tokio::pin!(writer);
        tokio::select! {
            written = &mut writer => written,
            _ = exited => {
                match tokio::time::timeout(std::time::Duration::from_secs(1), &mut writer).await {
                    Ok(written) => written,
                    Err(_) => Err(anyhow::anyhow!("`{}` stopped reading its input before the end", cmd[0])),
                }
            }
        }
    };
    let (written, text) = tokio::join!(feed, reader);
    let _ = producer.await;
    let text = text?;
    written.with_context(|| format!("cannot stream {}", path.display()))?;
    check_exit(client, &id, cmd, &text).await?;
    Ok(text)
}

#[derive(Debug, Clone)]
pub(super) struct Written {
    pub(super) bytes: u64,
    /// Bytes before compression, the same unit `on_progress` reports.
    pub(super) raw: u64,
    pub(super) sha256: String,
}

pub(super) async fn to_file(
    client: &Docker,
    container: &str,
    cmd: &[&str],
    env: &[String],
    path: &Path,
    mut cancel: super::CancelReceiver,
    mut on_progress: impl FnMut(u64),
) -> anyhow::Result<Written> {
    let partial = PathBuf::from(format!("{}.partial", path.display()));
    let result = async {
        let (id, started) = start(client, container, cmd, env).await?;
        let StartExecResults::Attached { mut output, .. } = started else {
            bail!("exec started detached");
        };
        let mut file = super::create_private_file(&partial).await?;
        let mut written: u64 = 0;
        let mut raw: u64 = 0;
        let mut encoder = is_gzip(path).then(|| GzEncoder::new(Vec::new(), Compression::default()));
        let mut hasher = Sha256::new();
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
                    raw += message.len() as u64;
                    let out = match encoder.as_mut() {
                        Some(gz) => {
                            gz.write_all(&message)?;
                            std::mem::take(gz.get_mut())
                        }
                        None => message.to_vec(),
                    };
                    file.write_all(&out)
                        .await
                        .with_context(|| format!("cannot write {}", partial.display()))?;
                    hasher.update(&out);
                    written += out.len() as u64;
                    on_progress(raw);
                }
                LogOutput::StdErr { message } => push_stderr(&mut stderr, &message),
                _ => {}
            }
        }
        if let Some(gz) = encoder.take() {
            let out = gz.finish()?;
            file.write_all(&out)
                .await
                .with_context(|| format!("cannot write {}", partial.display()))?;
            hasher.update(&out);
            written += out.len() as u64;
        }
        file.sync_all()
            .await
            .with_context(|| format!("cannot flush {}", partial.display()))?;
        drop(file);
        check_exit(client, &id, cmd, &stderr).await?;
        if raw == 0 {
            bail!("`{}` produced no output", cmd[0]);
        }
        tokio::fs::rename(&partial, path)
            .await
            .with_context(|| format!("cannot rename to {}", path.display()))?;
        Ok(Written {
            bytes: written,
            raw,
            sha256: format!("{:x}", hasher.finalize()),
        })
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
    fn lines_split_over_chunks_are_joined() {
        let mut pending = b"one\ntw".to_vec();
        assert_eq!(drain_lines(&mut pending), [b"one\n".to_vec()]);
        pending.extend_from_slice(b"o\nthree\nrest");
        assert_eq!(
            drain_lines(&mut pending),
            [b"two\n".to_vec(), b"three\n".to_vec()]
        );
        assert_eq!(pending, b"rest");
    }

    #[test]
    fn stderr_keeps_the_tail() {
        let mut buf = String::new();
        push_stderr(&mut buf, "x".repeat(STDERR_LIMIT).as_bytes());
        push_stderr(&mut buf, b"FATAL: last line");
        assert!(buf.ends_with("FATAL: last line"));
        assert!(buf.len() <= STDERR_LIMIT + "…".len());
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "needs a local Docker daemon"]
    async fn early_exit_while_streaming_does_not_hang() {
        let client = Docker::connect_with_local_defaults().unwrap();
        let helper = crate::backup::helper::start(
            &client,
            crate::backup::helper::Spec {
                image: crate::backup::helper::ALPINE_IMAGE,
                binds: Vec::new(),
                network: Some("none"),
                user: None,
            },
        )
        .await
        .unwrap();
        let file = std::env::temp_dir().join(format!("ic-stream-{}", std::process::id()));
        std::fs::write(&file, vec![b'x'; 5_000_000]).unwrap();
        let run = from_file(
            &client,
            &helper,
            &["sh", "-c", "head -c 10 >/dev/null; exit 3"],
            &[],
            &file,
        );
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), run).await;
        crate::backup::helper::remove(&client, &helper).await;
        std::fs::remove_file(&file).unwrap();
        let result = result.expect("from_file hung");
        assert!(result.is_err());
    }
}
