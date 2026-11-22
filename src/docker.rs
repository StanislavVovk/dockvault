use anyhow::Context;
use bollard::Docker;
use bollard::config::ContainerSummary;
use bollard::query_parameters::ListContainersOptionsBuilder;
use tracing::{debug, info};

#[derive(Debug)]
pub struct ContainerInfo {
    id: String,
    name: String,
    image: String,
}

impl ContainerInfo {
    pub(crate) fn to_line(&self) -> String {
        format!("{:<12} {:<20} {}", self.id, self.name, self.image)
    }
}

fn to_container_info(item: &ContainerSummary) -> ContainerInfo {
    let full_id = item.id.as_deref().unwrap_or("?").to_string();
    let id = full_id.get(..12).unwrap_or(&full_id).to_string();
    let image = item.image.as_deref().unwrap_or("?").to_string();
    let name = item
        .names
        .as_ref()
        .and_then(|list| list.first())
        .map(|n| n.trim_start_matches('/'))
        .unwrap_or("?")
        .to_string();
    ContainerInfo { id, name, image }
}

pub async fn check_health(client: &Docker) -> anyhow::Result<()> {
    client
        .ping()
        .await
        .context("cannot reach Docker daemon (is it running? are you in the docker group?)")?;

    info!("connected to Docker");

    let version = client
        .version()
        .await
        .context("cannot get Docker version")?;

    info!(
        "Docker {} (API {})",
        version.version.as_deref().unwrap_or("unknown"),
        version.api_version.as_deref().unwrap_or("unknown")
    );
    Ok(())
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
        debug!("{} {} ({})", container.id, container.name, container.image)
    }
    Ok(listed_containers)
}
