use anyhow::Context;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub(crate) struct Config {
    #[serde(default)]
    pub(crate) notify: Notify,
    #[serde(default)]
    pub(crate) offsite: Vec<OffsiteTarget>,
    pub(crate) encryption: Option<Encryption>,
    #[serde(default)]
    pub(crate) profiles: BTreeMap<String, Profile>,
    #[serde(default)]
    pub(crate) hosts: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Notify {
    pub(crate) ping_url: Option<String>,
    pub(crate) webhook_url: Option<String>,
    pub(crate) telegram_bot_token: Option<String>,
    pub(crate) telegram_chat_id: Option<String>,
    #[serde(default)]
    pub(crate) on_success: bool,
}

impl Notify {
    pub(crate) fn is_empty(&self) -> bool {
        self.ping_url.is_none()
            && self.webhook_url.is_none()
            && (self.telegram_bot_token.is_none() || self.telegram_chat_id.is_none())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OffsiteTarget {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) path: String,
    pub(crate) keep_days: Option<u32>,
    pub(crate) encrypt_password_file: Option<PathBuf>,
    #[serde(flatten)]
    pub(crate) kind: OffsiteKind,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum OffsiteKind {
    Sftp {
        host: String,
        port: Option<u16>,
        user: String,
        key_file: Option<PathBuf>,
        password_file: Option<PathBuf>,
        known_hosts_file: Option<PathBuf>,
    },
    S3 {
        provider: Option<String>,
        endpoint: Option<String>,
        region: Option<String>,
        access_key_id: String,
        secret_access_key_file: PathBuf,
        bucket: String,
    },
    B2 {
        account: String,
        key_file: PathBuf,
        bucket: String,
    },
    Rclone {
        remote: String,
        config_file: Option<PathBuf>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub(crate) struct Encryption {
    pub(crate) recipients: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    pub(crate) services: Vec<String>,
    pub(crate) dest: Option<PathBuf>,
    pub(crate) keep_days: Option<u32>,
    #[serde(default)]
    pub(crate) with_binds: bool,
    pub(crate) jobs: Option<usize>,
}

pub(crate) fn path() -> Option<PathBuf> {
    for var in ["DOCKVAULT_CONFIG", "INFRA_CHECKER_CONFIG"] {
        if let Some(p) = std::env::var_os(var) {
            return Some(PathBuf::from(p));
        }
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(choose(
        base.join("dockvault/config.toml"),
        base.join("infra-checker/config.toml"),
    ))
}

fn choose(new: PathBuf, old: PathBuf) -> PathBuf {
    if !new.exists() && old.exists() {
        old
    } else {
        new
    }
}

pub(crate) fn load() -> anyhow::Result<Config> {
    let Some(path) = path() else {
        return Ok(Config::default());
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    static WARNED: std::sync::Once = std::sync::Once::new();
    let config = parse(&text).with_context(|| format!("invalid config {}", path.display()))?;
    WARNED.call_once(|| {
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.permissions().mode() & 0o077 != 0
        {
            eprintln!(
                "warning: {} may contain tokens but is readable by others: chmod 600 it",
                path.display()
            );
        }
        if config.encryption.is_some() {
            eprintln!(
                "warning: [encryption] is not used; set encrypt_password_file on an [[offsite]] target"
            );
        }
    });
    Ok(config)
}

#[derive(serde::Serialize)]
struct NewProfile<'a> {
    services: &'a [String],
    dest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    jobs: Option<usize>,
}

pub(crate) fn profile_text(
    existing: &str,
    name: &str,
    services: &[String],
    dest: &std::path::Path,
    jobs: usize,
) -> anyhow::Result<String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!("profile name may use only letters, digits, - and _");
    }
    if services.is_empty() {
        anyhow::bail!("no services to save");
    }
    let config = parse(existing).context("the current config is invalid, fix it first")?;
    if config.profiles.contains_key(name) {
        anyhow::bail!("profile `{name}` already exists");
    }
    let body = toml::to_string(&NewProfile {
        services,
        dest: dest.to_string_lossy().to_string(),
        jobs: (jobs > 1).then_some(jobs),
    })?;
    let mut text = existing.to_string();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&format!("[profiles.{name}]\n{body}"));
    parse(&text).context("cannot build the new profile")?;
    Ok(text)
}

pub(crate) fn save_profile(
    name: &str,
    services: &[String],
    dest: &std::path::Path,
    jobs: usize,
) -> anyhow::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let path = path().context("HOME is not set")?;
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let text = profile_text(&existing, name, services, dest, jobs)?;
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let tmp = path.with_extension("toml.partial");
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

pub(crate) const MAX_JOBS: usize = 16;

pub(crate) fn parse(text: &str) -> anyhow::Result<Config> {
    let config: Config = toml::from_str(text)?;
    for (name, profile) in &config.profiles {
        if let Some(jobs) = profile.jobs
            && !(1..=MAX_JOBS).contains(&jobs)
        {
            anyhow::bail!("profile `{name}`: jobs must be 1..{MAX_JOBS}, got {jobs}");
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_full_config() {
        let config = parse(
            r#"
            [notify]
            ping_url = "https://kuma.example/api/push/abc"
            telegram_bot_token = "123:token"
            telegram_chat_id = "42"
            on_success = true

            [[offsite]]
            name = "backup-server"
            type = "sftp"
            host = "backup.example.com"
            user = "backup"
            key_file = "/home/u/.ssh/id_ed25519"
            path = "/srv/backups"
            keep_days = 30

            [[offsite]]
            name = "r2"
            type = "s3"
            provider = "Cloudflare"
            endpoint = "https://acc.r2.cloudflarestorage.com"
            access_key_id = "AKID"
            secret_access_key_file = "/home/u/.config/dockvault/r2.secret"
            bucket = "backups"
            encrypt_password_file = "/home/u/.config/dockvault/crypt.pass"

            [encryption]
            recipients = ["age1example"]

            [profiles.nightly]
            services = ["shop_db", "kiwi_db"]
            dest = "/srv/backups"
            keep_days = 7
            "#,
        )
        .unwrap();
        assert!(!config.notify.is_empty());
        assert!(config.notify.on_success);
        assert_eq!(config.offsite.len(), 2);
        assert!(matches!(config.offsite[0].kind, OffsiteKind::Sftp { .. }));
        assert_eq!(config.offsite[0].keep_days, Some(30));
        assert!(matches!(config.offsite[1].kind, OffsiteKind::S3 { .. }));
        assert!(config.offsite[1].encrypt_password_file.is_some());
        assert_eq!(config.profiles["nightly"].services.len(), 2);
        assert_eq!(config.profiles["nightly"].keep_days, Some(7));
    }

    #[test]
    fn empty_and_unknown_keys() {
        assert!(parse("").unwrap().notify.is_empty());
        assert!(parse("[notify]\nping_ur = \"x\"").is_err());
    }

    #[test]
    fn new_profile_is_appended_and_keeps_the_rest() {
        let existing = "# my settings\n[notify]\nping_url = \"https://x\"\n";
        let services = vec!["shop_db".to_string(), "app \"uploads\"".to_string()];
        let text = profile_text(
            existing,
            "nightly",
            &services,
            std::path::Path::new("/b"),
            3,
        )
        .unwrap();
        assert!(text.starts_with("# my settings\n"));
        let config = parse(&text).unwrap();
        let p = &config.profiles["nightly"];
        assert_eq!(p.services, services);
        assert_eq!(p.jobs, Some(3));
        assert_eq!(config.notify.ping_url.as_deref(), Some("https://x"));
        assert!(profile_text(&text, "nightly", &services, std::path::Path::new("/b"), 1).is_err());
        assert!(profile_text("", "bad name]", &services, std::path::Path::new("/b"), 1).is_err());
    }

    #[test]
    fn old_config_location_is_still_used() {
        let dir = std::env::temp_dir().join(format!("ic-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let new = dir.join("dockvault/config.toml");
        let old = dir.join("infra-checker/config.toml");
        assert_eq!(choose(new.clone(), old.clone()), new);
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, "").unwrap();
        assert_eq!(choose(new.clone(), old.clone()), old);
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::write(&new, "").unwrap();
        assert_eq!(choose(new.clone(), old), new);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn profile_jobs_are_validated() {
        assert!(parse("[profiles.a]\nservices = [\"x\"]\njobs = 4\n").is_ok());
        assert!(parse("[profiles.a]\nservices = [\"x\"]\njobs = 0\n").is_err());
        assert!(parse("[profiles.a]\nservices = [\"x\"]\njobs = 99\n").is_err());
    }
}
