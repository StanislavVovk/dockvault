use crate::docker::model::{ContainerInfo, DataKind, Engine, MountInfo, MountKind, Origin};
use bollard::config::{ContainerSummary, ContainerSummaryStateEnum, MountPoint};
use std::collections::HashMap;

fn detect_origin(labels: &HashMap<String, String>) -> Origin {
    if let Some(service) = labels.get("com.docker.swarm.service.name") {
        let stack = labels.get("com.docker.stack.namespace").cloned();
        return Origin::Swarm {
            stack,
            service: service.clone(),
        };
    }

    let project = labels.get("com.docker.compose.project");
    let service = labels.get("com.docker.compose.service");
    if let (Some(project), Some(service)) = (project, service) {
        return Origin::Compose {
            project: project.clone(),
            service: service.clone(),
        };
    }
    Origin::Standalone
}

fn detect_engine(base: &str) -> Option<Engine> {
    match base {
        "postgres" | "postgis" | "timescaledb" | "timescaledb-ha" | "postgresql" | "pgvector"
        | "citus" => Some(Engine::Postgres),
        "mysql" | "mysql-server" | "mariadb" | "percona-server" => Some(Engine::MySql),
        "mongo" | "mongodb" | "mongodb-community-server" => Some(Engine::MongoDb),
        "redis" | "valkey" | "redis-stack" | "redis-stack-server" | "keydb" => Some(Engine::Redis),
        "minio" => Some(Engine::MinIo),
        _ => None,
    }
}

fn engine_from_name(name: &str) -> Option<Engine> {
    name.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find_map(detect_engine)
}

fn detect_kind(image: &str, service: &str, item: &ContainerSummary) -> DataKind {
    let by_image = detect_engine(image_base(image));
    let by_name = || {
        image
            .starts_with("sha256:")
            .then(|| engine_from_name(service))
            .flatten()
    };
    match by_image.or_else(by_name) {
        Some(engine) => DataKind::Engine(engine),
        None if has_data_volume(item) => DataKind::Volumes,
        None => DataKind::Stateless,
    }
}

fn image_base(image: &str) -> &str {
    image
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split([':', '@'])
        .next()
        .unwrap_or("")
}

fn has_data_volume(item: &ContainerSummary) -> bool {
    item.mounts
        .as_ref()
        .map(|mounts| {
            mounts
                .iter()
                .any(|m| m.typ.as_deref() == Some("volume") && m.rw == Some(true))
        })
        .unwrap_or(false)
}

pub(crate) fn to_container_info(item: &ContainerSummary) -> ContainerInfo {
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
    let origin = item
        .labels
        .as_ref()
        .map(detect_origin)
        .unwrap_or(Origin::Standalone);

    let service = match &origin {
        Origin::Compose { service, .. } | Origin::Swarm { service, .. } => service.as_str(),
        Origin::Standalone => name.as_str(),
    };
    let kind = detect_kind(&image, service, item);

    let mounts = item
        .mounts
        .as_ref()
        .map(|list| list.iter().map(MountInfo::from).collect())
        .unwrap_or_default();

    let running = matches!(item.state, Some(ContainerSummaryStateEnum::RUNNING));

    ContainerInfo {
        id,
        name,
        image,
        origin,
        kind,
        mounts,
        running,
    }
}

impl From<&MountPoint> for MountInfo {
    fn from(m: &MountPoint) -> Self {
        let kind = match (m.typ.as_deref(), &m.name, &m.source) {
            (Some("volume"), Some(name), _) => MountKind::Volume { name: name.clone() },
            (Some("bind"), _, source) => MountKind::Bind {
                source: source.clone().unwrap_or_default(),
            },
            (typ, _, _) => MountKind::Other(typ.unwrap_or("unknown").to_string()),
        };
        MountInfo {
            kind,
            destination: m.destination.clone().unwrap_or_default(),
            rw: m.rw.unwrap_or(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::config::MountPoint;

    #[test]
    fn image_base_strips_registry_and_tag() {
        assert_eq!(image_base("postgres:17-alpine"), "postgres");
        assert_eq!(image_base("quay.io/minio/minio:RELEASE.x"), "minio");
        assert_eq!(image_base("localhost:5000/team/redis:7"), "redis");
        assert_eq!(image_base("nginx"), "nginx");
        assert_eq!(image_base("postgres@sha256:3950ad7c"), "postgres");
    }

    #[test]
    fn detect_engine_knows_data_images() {
        assert_eq!(detect_engine("postgres"), Some(Engine::Postgres));
        assert_eq!(detect_engine("citus"), Some(Engine::Postgres));
        assert_eq!(detect_engine("mariadb"), Some(Engine::MySql));
        assert_eq!(detect_engine("minio"), Some(Engine::MinIo));
        assert_eq!(detect_engine("nginx"), None);
        assert_eq!(detect_engine("postgis"), Some(Engine::Postgres));
        assert_eq!(
            detect_engine(image_base("pgvector/pgvector:pg16")),
            Some(Engine::Postgres)
        );
        assert_eq!(
            detect_engine(image_base("citusdata/citus:12.1")),
            Some(Engine::Postgres)
        );
        assert_eq!(detect_engine(image_base("dpage/pgadmin4")), None);
        assert_eq!(
            detect_engine(image_base("redis/redis-stack-server:7")),
            Some(Engine::Redis)
        );
    }

    #[test]
    fn unnamed_images_fall_back_to_the_service_name() {
        let item = ContainerSummary::default();
        assert!(matches!(
            detect_kind("sha256:667495ca2ac3", "mate-cube-postgres", &item),
            DataKind::Engine(Engine::Postgres)
        ));
        assert!(matches!(
            detect_kind("sha256:0f16dc869bf2", "mate-cube-redis", &item),
            DataKind::Engine(Engine::Redis)
        ));
        assert!(matches!(
            detect_kind(
                "prometheuscommunity/postgres-exporter",
                "postgres-exporter",
                &item
            ),
            DataKind::Stateless
        ));
        assert!(matches!(
            detect_kind("sha256:abc", "radar-scripts-worker", &item),
            DataKind::Stateless
        ));
    }

    fn container_with_mount(typ: &str, rw: bool) -> ContainerSummary {
        ContainerSummary {
            mounts: Some(vec![MountPoint {
                typ: Some(typ.to_string()),
                rw: Some(rw),
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    #[test]
    fn writable_volume_is_data() {
        assert!(has_data_volume(&container_with_mount("volume", true)));
    }

    #[test]
    fn no_mounts_is_not_data() {
        let item = ContainerSummary::default();
        assert!(!has_data_volume(&item));
    }

    #[test]
    fn bind_mount_is_not_data() {
        assert!(!has_data_volume(&container_with_mount("bind", true)));
    }

    #[test]
    fn read_only_volume_is_not_data() {
        assert!(!has_data_volume(&container_with_mount("volume", false)));
    }
}
