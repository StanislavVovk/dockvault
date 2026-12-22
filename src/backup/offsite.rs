use super::{exec, helper, retention, strip_control, verify};
use crate::config::{OffsiteKind, OffsiteTarget};
use crate::progress::{CopyStats, rclone_line};
use anyhow::Context;
use bollard::Docker;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(super) const RCLONE_IMAGE: &str = super::helper::RCLONE_IMAGE;

fn read_secret(path: &Path) -> anyhow::Result<String> {
    let value = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read secret file {}", path.display()))?;
    Ok(value.trim_end_matches(['\n', '\r']).to_string())
}

fn join(base: &str, path: &str) -> String {
    let path = path.trim_matches('/');
    if path.is_empty() {
        base.to_string()
    } else if base.ends_with(':') || base.ends_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

#[derive(Debug, Default, PartialEq)]
struct Plan {
    env: Vec<(String, String)>,
    obscure: Vec<(String, String)>,
    binds: Vec<String>,
    base: String,
    warnings: Vec<String>,
}

fn bind(file: &Path, inside: &str) -> String {
    format!("{}:{inside}:ro", file.display())
}

fn plan(target: &OffsiteTarget) -> anyhow::Result<Plan> {
    let mut plan = Plan::default();
    let set = |plan: &mut Plan, key: &str, value: String| {
        plan.env.push((format!("RCLONE_CONFIG_DST_{key}"), value));
    };
    match &target.kind {
        OffsiteKind::Sftp {
            host,
            port,
            user,
            key_file,
            password_file,
            known_hosts_file,
        } => {
            set(&mut plan, "TYPE", "sftp".into());
            set(&mut plan, "HOST", host.clone());
            set(&mut plan, "USER", user.clone());
            if let Some(port) = port {
                set(&mut plan, "PORT", port.to_string());
            }
            if let Some(key) = key_file {
                plan.binds.push(bind(key, "/secrets/key"));
                set(&mut plan, "KEY_FILE", "/secrets/key".into());
            }
            if let Some(file) = password_file {
                plan.obscure
                    .push(("RCLONE_CONFIG_DST_PASS".into(), read_secret(file)?));
            }
            if key_file.is_none() && password_file.is_none() {
                anyhow::bail!("sftp target needs key_file or password_file");
            }
            match known_hosts_file {
                Some(file) => {
                    plan.binds.push(bind(file, "/secrets/known_hosts"));
                    set(&mut plan, "KNOWN_HOSTS_FILE", "/secrets/known_hosts".into());
                }
                None => plan
                    .warnings
                    .push("sftp host key is not verified: set known_hosts_file".to_string()),
            }
            plan.base = join("dst:", &target.path);
        }
        OffsiteKind::S3 {
            provider,
            endpoint,
            region,
            access_key_id,
            secret_access_key_file,
            bucket,
        } => {
            set(&mut plan, "TYPE", "s3".into());
            set(
                &mut plan,
                "PROVIDER",
                provider.clone().unwrap_or_else(|| "Other".into()),
            );
            if let Some(endpoint) = endpoint {
                set(&mut plan, "ENDPOINT", endpoint.clone());
            }
            if let Some(region) = region {
                set(&mut plan, "REGION", region.clone());
            }
            set(&mut plan, "ACCESS_KEY_ID", access_key_id.clone());
            set(
                &mut plan,
                "SECRET_ACCESS_KEY",
                read_secret(secret_access_key_file)?,
            );
            set(&mut plan, "NO_CHECK_BUCKET", "true".into());
            plan.base = join(&join("dst:", bucket), &target.path);
        }
        OffsiteKind::B2 {
            account,
            key_file,
            bucket,
        } => {
            set(&mut plan, "TYPE", "b2".into());
            set(&mut plan, "ACCOUNT", account.clone());
            set(&mut plan, "KEY", read_secret(key_file)?);
            plan.base = join(&join("dst:", bucket), &target.path);
        }
        OffsiteKind::Rclone {
            remote,
            config_file,
        } => {
            if let Some(file) = config_file {
                plan.binds.push(bind(file, "/secrets/rclone.conf"));
                plan.env
                    .push(("RCLONE_CONFIG".into(), "/secrets/rclone.conf".into()));
            }
            plan.base = join(remote, &target.path);
        }
    }
    if let Some(file) = &target.encrypt_password_file {
        plan.env
            .push(("RCLONE_CONFIG_ENC_TYPE".into(), "crypt".into()));
        plan.env
            .push(("RCLONE_CONFIG_ENC_REMOTE".into(), plan.base.clone()));
        plan.obscure
            .push(("RCLONE_CONFIG_ENC_PASSWORD".into(), read_secret(file)?));
        plan.base = "enc:".to_string();
    }
    Ok(plan)
}

fn env_list(pairs: &[(String, String)]) -> Vec<String> {
    pairs.iter().map(|(k, v)| format!("{k}={v}")).collect()
}

async fn obscure(client: &Docker, helper: &str, secret: &str) -> anyhow::Result<String> {
    let out = exec::capture(
        client,
        helper,
        &["sh", "-c", "printf %s \"$SECRET\" | rclone obscure -"],
        &[format!("SECRET={secret}")],
    )
    .await
    .context("rclone obscure failed")?;
    Ok(out.trim().to_string())
}

pub(crate) struct Upload {
    pub(crate) dir: PathBuf,
    pub(crate) folder: String,
}

pub(crate) enum Report {
    Line(String),
    Uploaded(String),
    Progress(String),
}

struct Remote<'a> {
    client: &'a Docker,
    helper: String,
    env: Vec<String>,
    base: String,
}

impl<'a> Remote<'a> {
    async fn open(
        client: &'a Docker,
        target: &OffsiteTarget,
        local: Option<String>,
        user: Option<String>,
        report: &impl Fn(Report),
    ) -> anyhow::Result<Self> {
        let log = |m: String| report(Report::Line(m));
        let mut plan = plan(target)?;
        for warning in &plan.warnings {
            log(format!("! {}: {warning}", target.name));
        }
        helper::ensure_image(client, RCLONE_IMAGE, log).await?;
        plan.binds.extend(local);
        let spec = helper::Spec {
            image: RCLONE_IMAGE,
            binds: plan.binds,
            network: None,
            user,
        };
        let mut remote = Remote {
            client,
            helper: helper::start(client, spec).await?,
            env: Vec::new(),
            base: plan.base,
        };
        for (key, secret) in plan.obscure {
            match obscure(client, &remote.helper, &secret).await {
                Ok(value) => plan.env.push((key, value)),
                Err(e) => {
                    remote.close().await;
                    return Err(e);
                }
            }
        }
        remote.env = env_list(&plan.env);
        Ok(remote)
    }

    async fn rclone(&self, args: &[&str]) -> anyhow::Result<String> {
        let cmd = [&["rclone"], args].concat();
        exec::capture(self.client, &self.helper, &cmd, &self.env).await
    }

    async fn copy(
        &self,
        src: &str,
        dst: &str,
        filter: &[&str],
        on_stats: impl Fn(CopyStats),
    ) -> anyhow::Result<()> {
        let mut cmd = vec![
            "rclone",
            "copy",
            src,
            dst,
            "--use-json-log",
            "--stats=1s",
            "--stats-log-level=NOTICE",
        ];
        cmd.extend(filter);
        exec::capture_with(self.client, &self.helper, &cmd, &self.env, |line| {
            rclone_line(line).map(&on_stats).err()
        })
        .await?;
        Ok(())
    }

    async fn folders(&self) -> anyhow::Result<String> {
        self.rclone(&["lsf", &self.base, "--dirs-only"])
            .await
            .context("cannot list remote backups")
    }

    /// Backups whose upload finished: `manifest.json` is always uploaded last.
    async fn finished(&self) -> anyhow::Result<Vec<String>> {
        let listing = self
            .rclone(&[
                "lsf",
                &self.base,
                "--recursive",
                "--max-depth=2",
                "--files-only",
                "--include=/*/manifest.json",
            ])
            .await
            .context("cannot list remote backups")?;
        Ok(backup_names(&listing))
    }

    /// Must run before every return: a value cannot clean up a container when it is dropped.
    async fn close(self) {
        helper::remove(self.client, &self.helper).await;
    }
}

pub(crate) async fn upload(
    client: &Docker,
    target: &OffsiteTarget,
    dest: &Path,
    uploads: &[Upload],
    report: impl Fn(Report),
) -> anyhow::Result<()> {
    let local = format!("{}:/backups:ro", dest.display());
    let remote = Remote::open(client, target, Some(local), None, &report).await?;
    let result = copy_and_prune(&remote, target, uploads, &report).await;
    remote.close().await;
    result
}

async fn copy_and_prune(
    remote: &Remote<'_>,
    target: &OffsiteTarget,
    uploads: &[Upload],
    report: &impl Fn(Report),
) -> anyhow::Result<()> {
    let log = |m: String| report(Report::Line(m));
    for (i, upload) in uploads.iter().enumerate() {
        let name = upload
            .dir
            .file_name()
            .and_then(|n| n.to_str())
            .context("bad backup folder name")?;
        let src = format!("/backups/{name}");
        let dst = join(&remote.base, name);
        log(format!("{}: copying {name}", target.name));
        remote
            .copy(&src, &dst, &["--exclude=/manifest.json"], |stats| {
                report(Report::Progress(format!(
                    "{}: {} of {} · {} · {}",
                    target.name,
                    i + 1,
                    uploads.len(),
                    upload.folder,
                    stats.text()
                )))
            })
            .await
            .with_context(|| format!("copy of {name} to {} failed", target.name))?;
        remote
            .copy(&src, &dst, &[], |_| {})
            .await
            .with_context(|| format!("copy of {name} to {} failed", target.name))?;
        remote
            .rclone(&["check", &src, &dst, "--one-way"])
            .await
            .with_context(|| format!("{name} on {} does not match the local copy", target.name))?;
        report(Report::Uploaded(format!(
            "{}: {name} ✓ uploaded and checked",
            target.name
        )));
    }

    if let Some(days) = target.keep_days.filter(|d| *d > 0) {
        let listing = remote.folders().await?;
        let now = chrono::Local::now().naive_local();
        let fresh: Vec<String> = uploads
            .iter()
            .filter_map(|u| u.dir.file_name()?.to_str().map(String::from))
            .collect();
        for upload in uploads {
            for old in retention::old_dirs(&listing, &upload.folder, days, now, &fresh) {
                remote
                    .rclone(&["purge", &join(&remote.base, &old)])
                    .await
                    .with_context(|| format!("cannot remove {old} on {}", target.name))?;
                log(format!("{}: removed old backup {old}", target.name));
            }
        }
    }
    Ok(())
}

fn backup_names(listing: &str) -> Vec<String> {
    let mut names: Vec<String> = listing
        .lines()
        .filter_map(|l| l.trim().strip_suffix("/manifest.json"))
        .filter(|n| n.contains("_backup_"))
        .map(String::from)
        .collect();
    names.sort();
    names
}

pub(crate) async fn list(
    client: &Docker,
    target: &OffsiteTarget,
    report: impl Fn(Report),
) -> anyhow::Result<Vec<String>> {
    let remote = Remote::open(client, target, None, None, &report).await?;
    let names = remote.finished().await;
    remote.close().await;
    names
}

fn private_dir(path: &Path) -> anyhow::Result<()> {
    let created = std::fs::DirBuilder::new().mode(0o700).create(path);
    if let Err(e) = created
        && !(e.kind() == std::io::ErrorKind::AlreadyExists && path.symlink_metadata()?.is_dir())
    {
        return Err(e).with_context(|| format!("cannot create {}", path.display()));
    }
    make_private(path)
}

/// rclone creates files readable by everyone; local backups are 0700/0600.
fn make_private(dir: &Path) -> anyhow::Result<()> {
    let set = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("cannot make {} private", path.display()))
    };
    set(dir, 0o700)?;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            make_private(&entry.path())?;
        } else if kind.is_file() {
            set(&entry.path(), 0o600)?;
        }
    }
    Ok(())
}

/// Copies one backup folder from the target into `dest`, verifies it and returns its path.
/// Until it is verified it stays in `<name>.partial`, so a rerun can continue it.
pub(crate) async fn download(
    client: &Docker,
    target: &OffsiteTarget,
    name: &str,
    dest: &Path,
    report: impl Fn(Report),
) -> anyhow::Result<PathBuf> {
    // as the current user, or the files would belong to root
    let me = std::fs::metadata("/proc/self").context("cannot read the current user")?;
    let user = format!("{}:{}", me.uid(), me.gid());
    let local = format!("{}:/download", dest.display());
    let remote = Remote::open(client, target, Some(local), Some(user), &report).await?;
    let result = fetch(&remote, target, name, dest, &report).await;
    remote.close().await;
    result
}

async fn fetch(
    remote: &Remote<'_>,
    target: &OffsiteTarget,
    name: &str,
    dest: &Path,
    report: &impl Fn(Report),
) -> anyhow::Result<PathBuf> {
    if !remote.finished().await?.iter().any(|n| n == name) {
        anyhow::bail!(
            "`{name}` is not on {} or its upload never finished; see `dockvault download --list` \
             (an empty list can also mean a wrong encryption password)",
            target.name
        );
    }
    let dir = dest.join(name);
    if dir.exists() {
        anyhow::bail!("{} already exists, nothing was downloaded", dir.display());
    }
    let partial = dest.join(format!("{name}.partial"));
    private_dir(&partial)?;
    report(Report::Line(format!("{}: downloading {name}", target.name)));
    let src = join(&remote.base, name);
    remote
        .copy(&src, &format!("/download/{name}.partial"), &[], |stats| {
            report(Report::Progress(format!(
                "{}: {}",
                target.name,
                stats.text()
            )))
        })
        .await
        .with_context(|| format!("download of {name} from {} failed", target.name))?;
    make_private(&partial)?;

    report(Report::Line(format!("{}: verifying {name}", target.name)));
    let folder = partial.clone();
    let checked = tokio::task::spawn_blocking(move || verify::verify_dir(&folder))
        .await
        .context("verification crashed")?;
    if !checked.ok() {
        anyhow::bail!(
            "{name} failed verification: {}. It is kept in {}; run the command again to fetch \
             changed files, or delete that folder to start from zero",
            strip_control(&checked.problems.join("; ")),
            partial.display()
        );
    }
    if verify::read_manifest(&partial)?.status == "partial" {
        report(Report::Line(format!(
            "! {name} was made as a partial backup, some data was not saved"
        )));
    }
    std::fs::rename(&partial, &dir)
        .with_context(|| format!("cannot rename {}", partial.display()))?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(kind: OffsiteKind, path: &str) -> OffsiteTarget {
        OffsiteTarget {
            name: "t".into(),
            path: path.into(),
            keep_days: None,
            encrypt_password_file: None,
            kind,
        }
    }

    fn secret_file(name: &str, value: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("ic-offsite-{}-{name}", std::process::id()));
        std::fs::write(&p, value).unwrap();
        p
    }

    #[test]
    fn join_paths() {
        assert_eq!(join("dst:", "/srv/backups/"), "dst:srv/backups");
        assert_eq!(join("dst:bucket", "host1"), "dst:bucket/host1");
        assert_eq!(join("dst:bucket", ""), "dst:bucket");
        assert_eq!(join("remote:a/", "b"), "remote:a/b");
    }

    #[test]
    fn listing_keeps_only_backups() {
        let listing = "b_backup_2026-12-02_030000/manifest.json\nother/manifest.json\n\
                       a_backup_2026-12-01_030000/manifest.json\nc_backup_2026-12-03_030000/\n";
        assert_eq!(
            backup_names(listing),
            ["a_backup_2026-12-01_030000", "b_backup_2026-12-02_030000"]
        );
        assert!(backup_names("").is_empty());
    }

    #[test]
    fn downloads_are_made_private() {
        let root = std::env::temp_dir().join(format!("ic-private-{}", std::process::id()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a.dump"), "x").unwrap();
        private_dir(&root).unwrap();
        let mode = |p: &str| root.join(p).metadata().unwrap().permissions().mode() & 0o777;
        let modes = [mode(""), mode("sub"), mode("sub/a.dump")];
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(modes, [0o700, 0o700, 0o600]);
    }

    #[test]
    fn sftp_plan_uses_files_not_values() {
        let t = target(
            OffsiteKind::Sftp {
                host: "backup.example".into(),
                port: Some(2222),
                user: "bk".into(),
                key_file: Some("/home/u/.ssh/id".into()),
                password_file: None,
                known_hosts_file: None,
            },
            "/srv/backups",
        );
        let p = plan(&t).unwrap();
        assert!(
            p.env
                .contains(&("RCLONE_CONFIG_DST_TYPE".into(), "sftp".into()))
        );
        assert!(
            p.env
                .contains(&("RCLONE_CONFIG_DST_PORT".into(), "2222".into()))
        );
        assert!(
            p.binds
                .contains(&"/home/u/.ssh/id:/secrets/key:ro".to_string())
        );
        assert_eq!(p.base, "dst:srv/backups");
        assert_eq!(p.warnings.len(), 1);
    }

    #[test]
    fn s3_with_encryption() {
        let secret = secret_file("s3", "SECRETKEY\n");
        let pass = secret_file("crypt", "crypt-pass");
        let mut t = target(
            OffsiteKind::S3 {
                provider: Some("Cloudflare".into()),
                endpoint: Some("https://x.r2".into()),
                region: None,
                access_key_id: "AKID".into(),
                secret_access_key_file: secret.clone(),
                bucket: "backups".into(),
            },
            "mateserver",
        );
        t.encrypt_password_file = Some(pass.clone());
        let p = plan(&t).unwrap();
        assert!(p.env.contains(&(
            "RCLONE_CONFIG_DST_SECRET_ACCESS_KEY".into(),
            "SECRETKEY".into()
        )));
        assert!(p.env.contains(&(
            "RCLONE_CONFIG_ENC_REMOTE".into(),
            "dst:backups/mateserver".into()
        )));
        assert_eq!(p.base, "enc:");
        assert_eq!(p.obscure[0].0, "RCLONE_CONFIG_ENC_PASSWORD");
        let _ = std::fs::remove_file(secret);
        let _ = std::fs::remove_file(pass);
    }

    #[test]
    fn sftp_needs_a_credential() {
        let t = target(
            OffsiteKind::Sftp {
                host: "h".into(),
                port: None,
                user: "u".into(),
                key_file: None,
                password_file: None,
                known_hosts_file: None,
            },
            "",
        );
        assert!(plan(&t).is_err());
    }
}
