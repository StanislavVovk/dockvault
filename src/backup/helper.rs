use anyhow::Context;
use bollard::Docker;
use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    CreateImageOptionsBuilder, ListContainersOptionsBuilder, RemoveContainerOptionsBuilder,
};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::path::Path;

pub(crate) const ALPINE_IMAGE: &str =
    "alpine:3@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf";
pub(crate) const RCLONE_IMAGE: &str =
    "rclone/rclone:1@sha256:7cbeec24a44f206067597c0368be4de90ae19a64d5113c7d1938bd737a81e466";

pub(crate) const HELPER_LABEL: &str = "dockvault.helper";
pub(crate) const PID_LABEL: &str = "dockvault.pid";
pub(crate) const OWNER_LABEL: &str = "dockvault.owner";
const OLD_HELPER_LABEL: &str = "infra-checker.helper";
const OLD_PID_LABEL: &str = "infra-checker.pid";

pub(crate) fn owner() -> String {
    [
        "/etc/machine-id",
        "/var/lib/dbus/machine-id",
        "/etc/hostname",
    ]
    .iter()
    .find_map(|p| {
        std::fs::read_to_string(p)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
    .unwrap_or_default()
}

pub(crate) fn labels() -> HashMap<String, String> {
    HashMap::from([
        (HELPER_LABEL.to_string(), "true".to_string()),
        (PID_LABEL.to_string(), std::process::id().to_string()),
        (OWNER_LABEL.to_string(), owner()),
    ])
}

pub(crate) struct Spec<'a> {
    pub(crate) image: &'a str,
    pub(crate) binds: Vec<String>,
    pub(crate) network: Option<&'a str>,
    pub(crate) user: Option<String>,
}

fn split_reference(image: &str) -> (String, String) {
    if let Some((name, digest)) = image.split_once('@') {
        let name = match name.rsplit_once(':') {
            Some((repo, tag)) if !tag.contains('/') => repo,
            _ => name,
        };
        return (name.to_string(), digest.to_string());
    }
    match image.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => (repo.to_string(), tag.to_string()),
        _ => (image.to_string(), "latest".to_string()),
    }
}

pub(crate) async fn ensure_image(
    client: &Docker,
    image: &str,
    log: impl Fn(String),
) -> anyhow::Result<()> {
    if client.inspect_image(image).await.is_ok() {
        return Ok(());
    }
    log(format!("pulling {image}"));
    let (name, tag) = split_reference(image);
    let options = CreateImageOptionsBuilder::new()
        .from_image(&name)
        .tag(&tag)
        .build();
    let mut pull = client.create_image(Some(options), None, None);
    while let Some(step) = pull.next().await {
        step.with_context(|| format!("cannot pull {image}"))?;
    }
    Ok(())
}

pub(crate) async fn start(client: &Docker, spec: Spec<'_>) -> anyhow::Result<String> {
    let body = ContainerCreateBody {
        image: Some(spec.image.to_string()),
        entrypoint: Some(vec!["tail".into(), "-f".into(), "/dev/null".into()]),
        cmd: Some(Vec::new()),
        user: spec.user,
        labels: Some(labels()),
        host_config: Some(HostConfig {
            binds: Some(spec.binds),
            network_mode: spec.network.map(String::from),
            ..Default::default()
        }),
        ..Default::default()
    };
    let helper = client
        .create_container(None, body)
        .await
        .context("cannot create helper container")?;
    if let Err(e) = client.start_container(&helper.id, None).await {
        remove(client, &helper.id).await;
        return Err(e).context("cannot start helper container");
    }
    Ok(helper.id)
}

pub(crate) async fn remove(client: &Docker, id: &str) {
    let options = RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build();
    if let Err(e) = client.remove_container(id, Some(options)).await {
        tracing::warn!("cannot remove helper container {id}: {e}");
    }
}

fn owner_is_alive(labels: Option<&HashMap<String, String>>) -> bool {
    let me = owner();
    let other_machine = labels
        .and_then(|l| l.get(OWNER_LABEL))
        .is_some_and(|o| o.is_empty() || me.is_empty() || *o != me);
    other_machine
        || labels
            .and_then(|l| l.get(PID_LABEL).or_else(|| l.get(OLD_PID_LABEL)))
            .and_then(|pid| pid.parse::<u32>().ok())
            .is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
}

pub(crate) async fn remove_own_helpers(client: &Docker) {
    let filters = HashMap::from([("label", vec![format!("{PID_LABEL}={}", std::process::id())])]);
    let options = ListContainersOptionsBuilder::default()
        .all(true)
        .filters(&filters)
        .build();
    if let Ok(list) = client.list_containers(Some(options)).await {
        for id in list.into_iter().filter_map(|c| c.id) {
            remove(client, &id).await;
        }
    }
}

pub(crate) async fn remove_leftover_helpers(client: &Docker) {
    let mut list = Vec::new();
    for label in [HELPER_LABEL, OLD_HELPER_LABEL] {
        let filters = HashMap::from([("label", vec![format!("{label}=true")])]);
        let options = ListContainersOptionsBuilder::default()
            .all(true)
            .filters(&filters)
            .build();
        match client.list_containers(Some(options)).await {
            Ok(found) => list.extend(found),
            Err(e) => tracing::warn!("cannot list helper containers: {e}"),
        }
    }
    for c in list {
        if owner_is_alive(c.labels.as_ref()) {
            continue;
        }
        if let Some(id) = c.id {
            remove(client, &id).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_references_are_split() {
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(split_reference("alpine:3"), pair("alpine", "3"));
        assert_eq!(split_reference("alpine"), pair("alpine", "latest"));
        assert_eq!(
            split_reference("localhost:5000/img"),
            pair("localhost:5000/img", "latest")
        );
        assert_eq!(
            split_reference("localhost:5000/img:2"),
            pair("localhost:5000/img", "2")
        );
        assert_eq!(
            split_reference("alpine:3@sha256:abc"),
            pair("alpine", "sha256:abc")
        );
        assert_eq!(split_reference("img@sha256:abc"), pair("img", "sha256:abc"));
    }

    #[test]
    fn helper_of_running_process_is_kept() {
        let mine = HashMap::from([(PID_LABEL.to_string(), std::process::id().to_string())]);
        assert!(owner_is_alive(Some(&mine)));
        let dead = HashMap::from([(PID_LABEL.to_string(), u32::MAX.to_string())]);
        assert!(!owner_is_alive(Some(&dead)));
        assert!(!owner_is_alive(None));
    }
}
