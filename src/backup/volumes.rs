use super::{Output, Reporter, exec};
use anyhow::Context;
use bollard::Docker;
use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    CreateImageOptionsBuilder, ListContainersOptionsBuilder, RemoveContainerOptionsBuilder,
};
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::path::Path;

const HELPER_IMAGE: &str = "alpine:3";
const HELPER_LABEL: &str = "infra-checker.helper";
const PID_LABEL: &str = "infra-checker.pid";

async fn ensure_helper_image(client: &Docker, report: &Reporter) -> anyhow::Result<()> {
    if client.inspect_image(HELPER_IMAGE).await.is_ok() {
        return Ok(());
    }
    report.log(format!("pulling {HELPER_IMAGE}"));
    let options = CreateImageOptionsBuilder::new()
        .from_image("alpine")
        .tag("3")
        .build();
    let mut pull = client.create_image(Some(options), None, None);
    while let Some(step) = pull.next().await {
        step.with_context(|| format!("cannot pull {HELPER_IMAGE}"))?;
    }
    Ok(())
}

pub(super) async fn backup(
    client: &Docker,
    volumes: &[String],
    dir: &Path,
    report: &Reporter,
) -> anyhow::Result<Output> {
    ensure_helper_image(client, report).await?;
    let out_dir = dir.join("volumes");
    super::create_private_dir(&out_dir).await?;

    let mut output = Output::default();
    let mut used = HashSet::new();
    let mut done_before: u64 = 0;
    for volume in volumes {
        let file_name = super::unique_name(&super::sanitize(volume), ".tar", &mut used);
        let shown = format!("volumes/{file_name}");
        report.set_file(&shown);
        report.log(format!("tar volume {volume} → {shown}"));
        let bytes = tar_volume(
            client,
            volume,
            &out_dir.join(&file_name),
            report.cancel(),
            |b| report.progress(done_before + b),
        )
        .await
        .with_context(|| format!("backup of volume {volume} failed"))?;
        report.log(format!("{shown} ✓ {}", super::human_bytes(bytes)));
        done_before += bytes;
        output.files.push(super::FileEntry::new(&shown, bytes));
    }
    Ok(output)
}

async fn tar_volume(
    client: &Docker,
    volume: &str,
    path: &Path,
    cancel: super::CancelReceiver,
    on_progress: impl FnMut(u64),
) -> anyhow::Result<u64> {
    let body = ContainerCreateBody {
        image: Some(HELPER_IMAGE.to_string()),
        cmd: Some(vec!["tail".into(), "-f".into(), "/dev/null".into()]),
        labels: Some(HashMap::from([
            (HELPER_LABEL.to_string(), "true".to_string()),
            (PID_LABEL.to_string(), std::process::id().to_string()),
        ])),
        host_config: Some(HostConfig {
            binds: Some(vec![format!("{volume}:/data:ro")]),
            network_mode: Some("none".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let helper = client
        .create_container(None, body)
        .await
        .context("cannot create helper container")?;

    let result = async {
        client
            .start_container(&helper.id, None)
            .await
            .context("cannot start helper container")?;
        exec::to_file(
            client,
            &helper.id,
            &["tar", "-C", "/data", "-cf", "-", "."],
            &[],
            path,
            cancel,
            on_progress,
        )
        .await
    }
    .await;

    let remove = RemoveContainerOptionsBuilder::new().force(true).build();
    if let Err(e) = client.remove_container(&helper.id, Some(remove)).await {
        tracing::warn!("cannot remove helper container {}: {e}", helper.id);
    }
    result
}

fn owner_is_alive(labels: Option<&HashMap<String, String>>) -> bool {
    labels
        .and_then(|l| l.get(PID_LABEL))
        .and_then(|pid| pid.parse::<u32>().ok())
        .is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
}

pub(crate) async fn remove_leftover_helpers(client: &Docker) {
    let filters = HashMap::from([("label", vec![format!("{HELPER_LABEL}=true")])]);
    let options = ListContainersOptionsBuilder::default()
        .all(true)
        .filters(&filters)
        .build();
    let list = match client.list_containers(Some(options)).await {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!("cannot list helper containers: {e}");
            return;
        }
    };
    for c in list {
        if owner_is_alive(c.labels.as_ref()) {
            continue;
        }
        if let Some(id) = c.id {
            let remove = RemoveContainerOptionsBuilder::new().force(true).build();
            if let Err(e) = client.remove_container(&id, Some(remove)).await {
                tracing::warn!("cannot remove leftover helper {id}: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_of_running_process_is_kept() {
        let mine = HashMap::from([(PID_LABEL.to_string(), std::process::id().to_string())]);
        assert!(owner_is_alive(Some(&mine)));
        let dead = HashMap::from([(PID_LABEL.to_string(), u32::MAX.to_string())]);
        assert!(!owner_is_alive(Some(&dead)));
        assert!(!owner_is_alive(None));
    }
}
