use anyhow::Context;
use bollard::Docker;
use serde_json::{Map, Value, json};
use std::path::Path;

const SENSITIVE: [&str; 8] = [
    "pass",
    "secret",
    "token",
    "key",
    "auth",
    "credential",
    "dsn",
    "pw",
];

#[derive(Clone, Copy, PartialEq)]
enum Prev {
    Plain,
    Secret,
    User,
}

fn sensitive(name: &str) -> bool {
    let lower = name.to_lowercase();
    SENSITIVE.iter().any(|s| lower.contains(s))
}

const HIDDEN: &str = "<redacted>";

fn redact_url(arg: &str) -> Option<String> {
    let (scheme, rest) = arg.split_once("://")?;
    let (userinfo, host) = rest.split_once('@')?;
    let (user, _) = userinfo.split_once(':')?;
    Some(format!("{scheme}://{user}:{HIDDEN}@{host}"))
}

fn flag_kind(arg: &str) -> Prev {
    if arg == "-u" || arg == "--user" {
        Prev::User
    } else if arg == "-a" || (arg.starts_with('-') && !arg.contains('=') && sensitive(arg)) {
        Prev::Secret
    } else {
        Prev::Plain
    }
}

fn hide_after_colon(value: &str) -> String {
    match value.split_once(':') {
        Some((user, _)) => format!("{user}:{HIDDEN}"),
        None => value.to_string(),
    }
}

fn redact_words(text: &str) -> String {
    let mut previous = Prev::Plain;
    text.split(' ')
        .map(|word| {
            let out = redact_arg(word, previous);
            previous = flag_kind(word);
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn redact_arg(arg: &str, previous: Prev) -> String {
    if previous == Prev::Secret && !arg.starts_with('-') {
        return HIDDEN.to_string();
    }
    if previous == Prev::User && !arg.starts_with('-') {
        return hide_after_colon(arg);
    }
    if let Some(value) = arg.strip_prefix("--user=") {
        return format!("--user={}", hide_after_colon(value));
    }
    if arg.contains(' ') {
        return redact_words(arg);
    }
    if arg.len() > 2 && arg.starts_with("-p") && !arg.starts_with("--") {
        return format!("-p{HIDDEN}");
    }
    if let Some(url) = redact_url(arg) {
        return url;
    }
    if let Some((key, _)) = arg.split_once('=')
        && sensitive(key)
    {
        return format!("{key}={HIDDEN}");
    }
    arg.to_string()
}

fn redact_args(value: &Value) -> Value {
    let Some(items) = value.as_array() else {
        return match value.as_str() {
            Some(text) => Value::String(redact_words(text)),
            None => value.clone(),
        };
    };
    let mut previous_flag = Prev::Plain;
    let out = items
        .iter()
        .map(|item| match item.as_str() {
            Some(arg) => {
                let redacted = redact_arg(arg, previous_flag);
                previous_flag = flag_kind(arg);
                Value::String(redacted)
            }
            None => item.clone(),
        })
        .collect();
    Value::Array(out)
}

fn pick(value: &Value, path: &[&str]) -> Value {
    path.iter()
        .try_fold(value, |v, key| v.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

fn redacted_labels(labels: &Value) -> Value {
    let Some(map) = labels.as_object() else {
        return Value::Null;
    };
    let out: Map<String, Value> = map
        .iter()
        .map(|(k, v)| {
            let v = if sensitive(k) {
                Value::String("<redacted>".into())
            } else {
                v.clone()
            };
            (k.clone(), v)
        })
        .collect();
    Value::Object(out)
}

fn env_names(env: &Value) -> Value {
    let names: Vec<Value> = env
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|e| e.as_str())
                .map(|e| Value::String(e.split('=').next().unwrap_or("").to_string()))
                .collect()
        })
        .unwrap_or_default();
    Value::Array(names)
}

fn mounts(value: &Value) -> Value {
    let items = value.as_array().cloned().unwrap_or_default();
    Value::Array(
        items
            .iter()
            .map(|m| {
                json!({
                    "type": m.get("Type"),
                    "name": m.get("Name"),
                    "source": m.get("Source"),
                    "destination": m.get("Destination"),
                    "rw": m.get("RW"),
                })
            })
            .collect(),
    )
}

pub(crate) fn describe(inspect: &Value) -> Value {
    let networks: Vec<Value> = pick(inspect, &["NetworkSettings", "Networks"])
        .as_object()
        .map(|n| n.keys().cloned().map(Value::String).collect())
        .unwrap_or_default();
    json!({
        "name": pick(inspect, &["Name"]).as_str().map(|n| n.trim_start_matches('/')),
        "image": pick(inspect, &["Config", "Image"]),
        "image_id": pick(inspect, &["Image"]),
        "created": pick(inspect, &["Created"]),
        "entrypoint": redact_args(&pick(inspect, &["Config", "Entrypoint"])),
        "cmd": redact_args(&pick(inspect, &["Config", "Cmd"])),
        "working_dir": pick(inspect, &["Config", "WorkingDir"]),
        "user": pick(inspect, &["Config", "User"]),
        "env_names": env_names(&pick(inspect, &["Config", "Env"])),
        "labels": redacted_labels(&pick(inspect, &["Config", "Labels"])),
        "exposed_ports": pick(inspect, &["Config", "ExposedPorts"]),
        "port_bindings": pick(inspect, &["HostConfig", "PortBindings"]),
        "restart_policy": pick(inspect, &["HostConfig", "RestartPolicy"]),
        "healthcheck": {
            "test": redact_args(&pick(inspect, &["Config", "Healthcheck", "Test"])),
            "interval": pick(inspect, &["Config", "Healthcheck", "Interval"]),
        },
        "networks": networks,
        "mounts": mounts(&pick(inspect, &["Mounts"])),
    })
}

pub(crate) async fn write(client: &Docker, container: &str, dir: &Path) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let inspect = client
        .inspect_container(container, None)
        .await
        .context("cannot inspect container")?;
    let value = serde_json::to_value(inspect)?;
    let json = serde_json::to_vec_pretty(&describe(&value))?;
    let mut file = super::create_private_file(&dir.join("service.json")).await?;
    file.write_all(&json).await?;
    file.sync_all().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_of_env_and_secret_labels_are_not_kept() {
        let inspect = json!({
            "Name": "/shop-db-1",
            "Config": {
                "Image": "postgres:16",
                "Env": ["POSTGRES_PASSWORD=hunter2", "PGDATA=/var/lib/postgresql/data"],
                "Labels": {
                    "com.docker.compose.service": "db",
                    "traefik.http.middlewares.a.basicauth.users": "admin:$apr1$xyz"
                }
            },
            "Mounts": [{"Type": "volume", "Name": "shop_pg", "Destination": "/var/lib/postgresql/data", "RW": true}],
            "NetworkSettings": {"Networks": {"shop_default": {}}}
        });
        let out = describe(&inspect);
        let text = out.to_string();
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("apr1"));
        assert!(!text.contains("/var/lib/postgresql/data\"]"));
        assert_eq!(out["name"], "shop-db-1");
        assert_eq!(out["env_names"], json!(["POSTGRES_PASSWORD", "PGDATA"]));
        assert_eq!(out["labels"]["com.docker.compose.service"], "db");
        assert_eq!(out["networks"], json!(["shop_default"]));
        assert_eq!(out["mounts"][0]["name"], "shop_pg");
    }

    #[test]
    fn secrets_in_the_command_line_are_hidden() {
        let inspect = json!({
            "Config": {
                "Cmd": ["redis-server", "--requirepass", "hunter2", "--port", "6379",
                        "--dsn=postgres://app:hunter2@db/app", "API_TOKEN=hunter2", "-v"],
                "Entrypoint": "run --password hunter2 --verbose",
                "Healthcheck": {"Test": ["CMD-SHELL", "mysqladmin ping -phunter2 --password=hunter2"]}
            }
        });
        let out = describe(&inspect);
        let text = out.to_string();
        assert!(!text.contains("hunter2"), "{text}");
        assert_eq!(out["cmd"][2], "<redacted>");
        assert_eq!(out["cmd"][4], "6379");
        assert_eq!(out["cmd"][5], "--dsn=postgres://app:<redacted>@db/app");
        assert_eq!(out["cmd"][6], "API_TOKEN=<redacted>");
        assert_eq!(out["entrypoint"], "run --password <redacted> --verbose");
        let hc = describe(&json!({"Config": {"Healthcheck": {"Test": [
            "CMD-SHELL",
            "redis-cli -a hunter2 ping && curl -u admin:hunter2 http://x && curl --user=a:hunter2 y && MYSQL_PWD=hunter2 true"
        ]}}}));
        assert!(!hc.to_string().contains("hunter2"), "{hc}");
        assert!(hc.to_string().contains("admin:<redacted>"));
        assert_eq!(
            redact_arg("postgres://app:pw@db/x", Prev::Plain),
            "postgres://app:<redacted>@db/x"
        );
    }
}
