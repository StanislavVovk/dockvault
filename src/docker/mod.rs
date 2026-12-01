use crate::docker::classify::to_container_info;
use anyhow::Context;
use bollard::Docker;
use bollard::query_parameters::ListContainersOptionsBuilder;
#[cfg(test)]
pub use model::MountInfo;
pub use model::MountKind;
pub use model::{ContainerInfo, DataKind, DockerStatus, Engine, Origin, ServiceKey};
use tracing::{debug, info};

mod classify;
mod model;

pub async fn check_health(client: &Docker) -> anyhow::Result<DockerStatus> {
    client
        .ping()
        .await
        .context("cannot reach Docker daemon (is it running? are you in the docker group?)")?;

    info!("connected to Docker");

    let version = client
        .version()
        .await
        .context("cannot get Docker version")?;

    let docker_version = version.version.unwrap_or_else(|| "unknown".to_string());
    let api_version = version.api_version.unwrap_or_else(|| "unknown".to_string());

    info!("Docker {} (API {})", docker_version, api_version);
    Ok(DockerStatus {
        version: docker_version,
        api: api_version,
    })
}
pub async fn get_containers(client: &Docker) -> anyhow::Result<Vec<ContainerInfo>> {
    let options = ListContainersOptionsBuilder::default().all(true).build();

    let containers = client
        .list_containers(Some(options))
        .await
        .context("cannot list container")?;

    info!("found {} containers", containers.len());
    let listed_containers: Vec<ContainerInfo> = containers.iter().map(to_container_info).collect();

    for container in &listed_containers {
        debug!(
            "{} {} ({}) {:?}",
            container.id(),
            container.name(),
            container.image(),
            container.kind_label()
        )
    }
    Ok(listed_containers)
}
