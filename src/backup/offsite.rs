use super::{exec, helper, retention};
use crate::config::{OffsiteKind, OffsiteTarget};
use anyhow::Context;
use bollard::Docker;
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

pub(crate) async fn upload(
    client: &Docker,
    target: &OffsiteTarget,
    dest: &Path,
    uploads: &[Upload],
    log: impl Fn(String),
) -> anyhow::Result<()> {
    let mut plan = plan(target)?;
    for warning in &plan.warnings {
        log(format!("! {}: {warning}", target.name));
    }
    helper::ensure_image(client, RCLONE_IMAGE, &log).await?;
    let mut binds = plan.binds.clone();
    binds.push(format!("{}:/backups:ro", dest.display()));
    let spec = helper::Spec {
        image: RCLONE_IMAGE,
        binds,
        network: None,
        user: None,
    };
    let id = helper::start(client, spec).await?;

    let result = async {
        for (key, secret) in std::mem::take(&mut plan.obscure) {
            let value = obscure(client, &id, &secret).await?;
            plan.env.push((key, value));
        }
        let env = env_list(&plan.env);
        let run = |args: Vec<String>| {
            let env = env.clone();
            let client = client.clone();
            let id = id.clone();
            async move {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                exec::capture(&client, &id, &args, &env).await
            }
        };

        for upload in uploads {
            let name = upload
                .dir
                .file_name()
                .and_then(|n| n.to_str())
                .context("bad backup folder name")?;
            let src = format!("/backups/{name}");
            let dst = join(&plan.base, name);
            log(format!("{}: copying {name}", target.name));
            run(vec![
                "rclone".into(),
                "copy".into(),
                src.clone(),
                dst.clone(),
            ])
            .await
            .with_context(|| format!("copy of {name} to {} failed", target.name))?;
            let check = vec![
                "rclone".into(),
                "check".into(),
                src,
                dst,
                "--one-way".into(),
            ];
            run(check).await.with_context(|| {
                format!("{name} on {} does not match the local copy", target.name)
            })?;
            log(format!("{}: {name} ✓ uploaded and checked", target.name));
        }

        if let Some(days) = target.keep_days.filter(|d| *d > 0) {
            let listing = run(vec![
                "rclone".into(),
                "lsf".into(),
                plan.base.clone(),
                "--dirs-only".into(),
            ])
            .await
            .context("cannot list remote backups")?;
            let now = chrono::Local::now().naive_local();
            let fresh: Vec<String> = uploads
                .iter()
                .filter_map(|u| u.dir.file_name()?.to_str().map(String::from))
                .collect();
            for upload in uploads {
                for old in retention::old_dirs(&listing, &upload.folder, days, now, &fresh) {
                    run(vec![
                        "rclone".into(),
                        "purge".into(),
                        join(&plan.base, &old),
                    ])
                    .await
                    .with_context(|| format!("cannot remove {old} on {}", target.name))?;
                    log(format!("{}: removed old backup {old}", target.name));
                }
            }
        }
        anyhow::Ok(())
    }
    .await;

    helper::remove(client, &id).await;
    result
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
