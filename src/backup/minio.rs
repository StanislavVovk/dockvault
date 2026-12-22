use super::preflight::{Check, JobPreview, Level};
use super::{Output, Reporter, exec, helper, offsite::RCLONE_IMAGE};
use anyhow::{Context, bail};
use bollard::Docker;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(crate) const LIST: &str = "objects.sha256";
pub(crate) const OBJECTS: &str = "objects";
const QUICK: [&str; 6] = [
    "--contimeout=10s",
    "--timeout=60s",
    "--retries=2",
    "--low-level-retries=3",
    "--stats-one-line",
    "-q",
];

struct Source {
    env: Vec<String>,
    describe: String,
}

fn port_from(cmd: &[String]) -> String {
    cmd.iter()
        .position(|a| a == "--address")
        .and_then(|i| cmd.get(i + 1))
        .or_else(|| {
            cmd.iter()
                .find_map(|a| a.strip_prefix("--address=").map(|_| a))
        })
        .map(|a| a.trim_start_matches("--address="))
        .and_then(|a| a.rsplit(':').next())
        .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or("9000")
        .to_string()
}

async fn source(client: &Docker, container: &str) -> anyhow::Result<Source> {
    let vars = super::container_env(client, container).await?;
    let inspect = client.inspect_container(container, None).await?;
    let cmd = inspect.config.and_then(|c| c.cmd).unwrap_or_default();
    let port = port_from(&cmd);
    let mut user = None;
    for key in ["MINIO_ROOT_USER", "MINIO_ACCESS_KEY"] {
        if let Some(found) = super::read_secret(client, container, &vars, key).await? {
            user = Some(found);
            break;
        }
    }
    let mut password = None;
    for key in ["MINIO_ROOT_PASSWORD", "MINIO_SECRET_KEY"] {
        if let Some(found) = super::read_secret(client, container, &vars, key).await? {
            password = Some(found);
            break;
        }
    }
    let ((user, _), (password, source)) = match (user, password) {
        (Some(u), Some(p)) => (u, p),
        _ => (
            ("minioadmin".to_string(), String::new()),
            ("minioadmin".to_string(), "MinIO default".to_string()),
        ),
    };
    Ok(Source {
        env: vec![
            "RCLONE_CONFIG_SRC_TYPE=s3".to_string(),
            "RCLONE_CONFIG_SRC_PROVIDER=Minio".to_string(),
            format!("RCLONE_CONFIG_SRC_ENDPOINT=http://127.0.0.1:{port}"),
            format!("RCLONE_CONFIG_SRC_ACCESS_KEY_ID={user}"),
            format!("RCLONE_CONFIG_SRC_SECRET_ACCESS_KEY={password}"),
        ],
        describe: format!("S3 API on port {port}, user {user}, password: {source}"),
    })
}

pub(super) async fn preflight(client: &Docker, container: &str, name: &str) -> JobPreview {
    let mut preview = JobPreview::default();
    match source(client, container).await {
        Ok(s) => {
            let probe = with_rclone(
                client,
                container,
                Vec::new(),
                None,
                |_| {},
                async |id| {
                    exec::capture(
                        client,
                        id,
                        &[
                            "rclone",
                            "lsd",
                            "src:",
                            "--contimeout=5s",
                            "--timeout=10s",
                            "--retries=1",
                            "--low-level-retries=1",
                        ],
                        &s.env,
                    )
                    .await
                },
            )
            .await;
            match probe {
                Ok(listing) => {
                    preview.checks.push(Check::new(
                        Level::Ok,
                        format!(
                            "{name}: {} bucket(s) reachable through the {}",
                            listing.lines().filter(|l| !l.trim().is_empty()).count(),
                            s.describe
                        ),
                    ));
                    preview.files.push(LIST.to_string());
                }
                Err(e) => preview.checks.push(Check::new(
                    Level::Fail,
                    format!(
                        "{name}: MinIO S3 API does not answer: {}",
                        short(&format!("{e:#}"))
                    ),
                )),
            }
        }
        Err(e) => preview
            .checks
            .push(Check::new(Level::Fail, format!("{name}: {e:#}"))),
    }
    preview
}

fn short(text: &str) -> String {
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(text);
    line.chars().take(160).collect()
}

async fn with_rclone<T>(
    client: &Docker,
    container: &str,
    binds: Vec<String>,
    user: Option<String>,
    log: impl Fn(String),
    work: impl AsyncFnOnce(&str) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    helper::ensure_image(client, RCLONE_IMAGE, &log).await?;
    let network = format!("container:{container}");
    let id = helper::start(
        client,
        helper::Spec {
            image: RCLONE_IMAGE,
            binds,
            network: Some(&network),
            user,
        },
    )
    .await?;
    let result = work(&id).await;
    helper::remove(client, &id).await;
    result
}

#[derive(Serialize, Deserialize, Default)]
struct Index {
    files: HashMap<String, (u64, u64, i64, String)>,
}

fn sha256_of(path: &Path) -> anyhow::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn walk(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(root.join(rel))?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let kind = entry.file_type()?;
        let path = rel.join(entry.file_name());
        if kind.is_dir() {
            walk(root, &path, out)?;
        } else if kind.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

pub(crate) struct Snapshot {
    pub(crate) objects: usize,
    pub(crate) bytes: u64,
    pub(crate) list_bytes: u64,
    pub(crate) list_sha256: String,
}

pub(crate) fn snapshot(mirror: &Path, index_path: &Path, dir: &Path) -> anyhow::Result<Snapshot> {
    let old: Index = std::fs::read(index_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let mut index = Index::default();
    let mut files = Vec::new();
    walk(mirror, Path::new(""), &mut files)?;
    let objects = dir.join(OBJECTS);
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(&objects)?;
    for entry in std::fs::read_dir(mirror)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            builder.create(objects.join(entry.file_name()))?;
        }
    }
    let mut list = String::new();
    let mut bytes = 0;
    for rel in &files {
        let from = mirror.join(rel);
        let to = objects.join(rel);
        if let Some(parent) = to.parent() {
            builder.create(parent)?;
        }
        if std::fs::hard_link(&from, &to).is_err() {
            std::fs::copy(&from, &to).with_context(|| format!("cannot copy {}", from.display()))?;
        }
        let meta = std::fs::metadata(&from)?;
        let key = rel.to_string_lossy().to_string();
        let sha = match old.files.get(&key) {
            Some((ino, size, mtime, sha))
                if *ino == meta.ino() && *size == meta.len() && *mtime == meta.mtime() =>
            {
                sha.clone()
            }
            _ => sha256_of(&from)?,
        };
        bytes += meta.len();
        list.push_str(&format!("{sha}  {key}\n"));
        index
            .files
            .insert(key, (meta.ino(), meta.len(), meta.mtime(), sha));
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(LIST))?;
    file.write_all(list.as_bytes())?;
    file.sync_all()?;
    let tmp = index_path.with_extension("json.partial");
    std::fs::write(&tmp, serde_json::to_vec(&index)?)?;
    std::fs::rename(&tmp, index_path)?;
    Ok(Snapshot {
        objects: files.len(),
        bytes,
        list_bytes: list.len() as u64,
        list_sha256: format!("{:x}", Sha256::digest(list.as_bytes())),
    })
}

pub(crate) fn check_list(dir: &Path) -> anyhow::Result<usize> {
    let list = std::fs::read_to_string(dir.join(LIST))?;
    let objects = dir.join(OBJECTS);
    let mut count = 0;
    for line in list.lines() {
        let (_, rel) = line.split_once("  ").context("malformed objects.sha256")?;
        if rel.split('/').any(|part| part == ".." || part.is_empty()) {
            bail!("unsafe path in objects.sha256: {rel}");
        }
        if !objects.join(rel).is_file() {
            bail!("object {rel} is missing");
        }
        count += 1;
    }
    let mut present = Vec::new();
    if objects.is_dir() {
        walk(&objects, Path::new(""), &mut present)?;
    }
    if present.len() != count {
        bail!("{} objects on disk, {count} listed", present.len());
    }
    Ok(count)
}

pub(crate) fn deep_check(dir: &Path) -> anyhow::Result<()> {
    let list = std::fs::read_to_string(dir.join(LIST))?;
    for line in list.lines() {
        let (sha, rel) = line.split_once("  ").context("malformed objects.sha256")?;
        if sha256_of(&dir.join(OBJECTS).join(rel))? != sha {
            bail!("object {rel}: sha256 mismatch");
        }
    }
    Ok(())
}

pub(super) async fn backup(
    client: &Docker,
    container: &str,
    folder: &str,
    dir: &Path,
    report: &Reporter,
) -> anyhow::Result<Output> {
    let src = source(client, container).await?;
    report.log(src.describe.clone());
    let dest = dir.parent().context("backup folder has no parent")?;
    let mirrors = dest.join(".mirror");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(mirrors.join(folder))?;
    let mirror = std::fs::canonicalize(mirrors.join(folder))?;
    let meta = std::fs::metadata(&mirror)?;
    let owner = format!("{}:{}", meta.uid(), meta.gid());
    report.set_file(OBJECTS);
    with_rclone(
        client,
        container,
        vec![format!("{}:/mirror", mirror.display())],
        Some(owner),
        |m| report.log(m),
        async |id| {
            report
                .log("syncing buckets into the local mirror (only changes are copied)".to_string());
            let mut sync = vec![
                "rclone",
                "sync",
                "src:",
                "/mirror",
                "--fast-list",
                "--create-empty-src-dirs",
            ];
            sync.extend(QUICK);
            super::with_cancel(report.cancel(), exec::capture(client, id, &sync, &src.env))
                .await
                .context("rclone sync from MinIO failed")?;
            let mut check = vec!["rclone", "check", "src:", "/mirror"];
            check.extend(QUICK);
            super::with_cancel(report.cancel(), exec::capture(client, id, &check, &src.env))
                .await
                .context("mirror does not match MinIO after sync")?;
            anyhow::Ok(())
        },
    )
    .await?;
    let index = mirrors.join(format!("{folder}.index.json"));
    let dir_owned = dir.to_path_buf();
    let snap = tokio::task::spawn_blocking(move || snapshot(&mirror, &index, &dir_owned)).await??;
    report.progress(snap.bytes);
    report.log(format!(
        "{} object(s), {} ✓ snapshot by hard links",
        snap.objects,
        super::human_bytes(snap.bytes)
    ));
    let mut output = Output::default();
    output
        .warnings
        .extend((snap.objects == 0).then(|| "MinIO has no objects".to_string()));
    let written = exec::Written {
        bytes: snap.list_bytes,
        raw: snap.list_bytes,
        sha256: snap.list_sha256,
    };
    output.files.push(super::FileEntry::new(LIST, &written));
    report.log("note: users and policies (IAM) are not part of the object mirror".to_string());
    Ok(output)
}

pub(crate) async fn restore(
    client: &Docker,
    container: &str,
    dir: &Path,
    log: impl Fn(String),
) -> anyhow::Result<()> {
    if crate::target::is_remote() {
        bail!("a MinIO mirror is restored from the Docker host itself: run dockvault there");
    }
    let src = source(client, container).await?;
    let objects = std::fs::canonicalize(dir.join(OBJECTS))?;
    let mut buckets = Vec::new();
    for entry in std::fs::read_dir(&objects)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            buckets.push(entry.file_name().to_string_lossy().to_string());
        }
    }
    buckets.sort();
    if buckets.is_empty() {
        bail!("the backup has no buckets");
    }
    with_rclone(
        client,
        container,
        vec![format!("{}:/restore:ro", objects.display())],
        None,
        &log,
        async |id| {
            for bucket in &buckets {
                log(format!("bucket {bucket}: rclone sync"));
                let mut mkdir = vec!["rclone", "mkdir"];
                let target = format!("src:{bucket}");
                mkdir.push(target.as_str());
                mkdir.extend(QUICK);
                exec::capture(client, id, &mkdir, &src.env)
                    .await
                    .with_context(|| format!("cannot create bucket {bucket}"))?;
                let from = format!("/restore/{bucket}");
                let to = format!("src:{bucket}");
                let mut cmd = vec!["rclone", "sync", from.as_str(), to.as_str()];
                cmd.extend(QUICK);
                exec::capture(client, id, &cmd, &src.env)
                    .await
                    .with_context(|| format!("restoring bucket {bucket} failed"))?;
            }
            anyhow::Ok(())
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_from_command() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(port_from(&v(&["server", "/data"])), "9000");
        assert_eq!(
            port_from(&v(&["server", "/data", "--address", ":9100"])),
            "9100"
        );
        assert_eq!(
            port_from(&v(&["server", "--address=0.0.0.0:9200", "/data"])),
            "9200"
        );
    }

    #[test]
    fn snapshots_share_files_and_reuse_hashes() {
        let root = std::env::temp_dir().join(format!("ic-minio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mirror = root.join("mirror");
        std::fs::create_dir_all(mirror.join("bucket/a")).unwrap();
        std::fs::write(mirror.join("bucket/a/one.txt"), b"one").unwrap();
        std::fs::write(mirror.join("bucket/two.txt"), b"two").unwrap();
        let index = root.join("index.json");
        let first = root.join("s1");
        std::fs::create_dir_all(&first).unwrap();
        let snap = snapshot(&mirror, &index, &first).unwrap();
        assert_eq!(snap.objects, 2);
        assert_eq!(check_list(&first).unwrap(), 2);
        assert!(deep_check(&first).is_ok());
        let a = std::fs::metadata(mirror.join("bucket/two.txt"))
            .unwrap()
            .ino();
        let b = std::fs::metadata(first.join("objects/bucket/two.txt"))
            .unwrap()
            .ino();
        assert_eq!(a, b);

        std::fs::remove_file(mirror.join("bucket/two.txt")).unwrap();
        std::fs::write(mirror.join("bucket/two.txt"), b"TWO!").unwrap();
        let second = root.join("s2");
        std::fs::create_dir_all(&second).unwrap();
        snapshot(&mirror, &index, &second).unwrap();
        assert!(deep_check(&second).is_ok());
        assert_eq!(
            std::fs::read(first.join("objects/bucket/two.txt")).unwrap(),
            b"two"
        );

        std::fs::write(first.join("objects/extra"), b"x").unwrap();
        assert!(check_list(&first).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
