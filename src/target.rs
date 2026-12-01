use anyhow::{Context, bail};
use bollard::Docker;
use std::sync::OnceLock;

static HOST: OnceLock<String> = OnceLock::new();

pub(crate) fn label() -> &'static str {
    HOST.get().map_or("local", String::as_str)
}

pub(crate) fn is_remote() -> bool {
    HOST.get().is_some()
}

pub(crate) fn take_host_flag(args: &mut Vec<String>) -> anyhow::Result<Option<String>> {
    let mut host = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--host" || args[i] == "-H" {
            if i + 1 >= args.len() {
                bail!("--host needs a value: a name from [hosts] or ssh://user@server");
            }
            host = Some(args.remove(i + 1));
            args.remove(i);
        } else if let Some(value) = args[i].strip_prefix("--host=") {
            host = Some(value.to_string());
            args.remove(i);
        } else {
            i += 1;
        }
    }
    Ok(host)
}

pub(crate) fn resolve(
    flag: Option<&str>,
    hosts: &std::collections::BTreeMap<String, String>,
    env: Option<&str>,
) -> anyhow::Result<Option<(String, String)>> {
    let wanted = match flag {
        Some(f) => f.to_string(),
        None => match env {
            Some(e) if e.starts_with("ssh://") => e.to_string(),
            _ => return Ok(None),
        },
    };
    let (name, url) = if let Some(url) = hosts.get(&wanted) {
        (wanted.clone(), url.clone())
    } else if let Some(rest) = wanted.strip_prefix("ssh://") {
        let name = rest.rsplit('@').next().unwrap_or(rest).to_string();
        (name, wanted.clone())
    } else {
        bail!(
            "unknown host `{wanted}`: add it under [hosts] in the config or use ssh://user@server"
        );
    };
    let Some(rest) = url.strip_prefix("ssh://") else {
        bail!("host `{name}`: url must start with ssh://");
    };
    let host = rest.rsplit('@').next().unwrap_or(rest);
    if host.contains(':') || host.contains('/') || host.is_empty() {
        bail!(
            "host `{name}`: write ssh://user@server without a port; put a non-standard port into \
             ~/.ssh/config (Host server / Port 2222), the same as docker -H ssh:// needs"
        );
    }
    Ok(Some((name, url)))
}

pub(crate) async fn connect(flag: Option<&str>) -> anyhow::Result<Docker> {
    let config = crate::config::load()?;
    let env = std::env::var("DOCKER_HOST").ok();
    match resolve(flag, &config.hosts, env.as_deref())? {
        Some((name, url)) => {
            let client = Docker::connect_with_ssh(&url, 120, bollard::API_DEFAULT_VERSION, None)
                .with_context(|| format!("cannot connect to {url}"))?
                .negotiate_version()
                .await
                .with_context(|| {
                    format!("cannot reach Docker on {url} (ssh {url} docker version must work)")
                })?;
            let _ = HOST.set(name);
            Ok(client)
        }
        None => Docker::connect_with_local_defaults()
            .context("Cannot create docker client")?
            .negotiate_version()
            .await
            .context("cannot reach Docker daemon (is it running? are you in the docker group?)"),
    }
}

pub(crate) async fn local() -> anyhow::Result<Docker> {
    Docker::connect_with_local_defaults()
        .context("Cannot create docker client")?
        .negotiate_version()
        .await
        .context("off-site copies of a remote host need Docker on this machine too")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_flag_and_resolution() {
        let mut args: Vec<String> = ["backup", "--host", "prod", "--dest", "/b", "db"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(take_host_flag(&mut args).unwrap().as_deref(), Some("prod"));
        assert_eq!(args, ["backup", "--dest", "/b", "db"]);
        let hosts = std::collections::BTreeMap::from([(
            "prod".to_string(),
            "ssh://stas@mateserver".to_string(),
        )]);
        assert_eq!(
            resolve(Some("prod"), &hosts, None).unwrap(),
            Some(("prod".into(), "ssh://stas@mateserver".into()))
        );
        assert_eq!(
            resolve(Some("ssh://root@10.0.0.5"), &hosts, None).unwrap(),
            Some(("10.0.0.5".into(), "ssh://root@10.0.0.5".into()))
        );
        assert!(resolve(Some("ssh://root@10.0.0.5:2222"), &hosts, None).is_err());
        assert!(resolve(Some("nope"), &hosts, None).is_err());
        assert_eq!(
            resolve(None, &hosts, Some("unix:///var/run/docker.sock")).unwrap(),
            None
        );
        assert!(resolve(None, &hosts, Some("ssh://a@b")).unwrap().is_some());
    }
}
