use crate::names::sanitize;

#[derive(Debug)]
pub struct ContainerInfo {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) image: String,
    pub(super) origin: Origin,
    pub(super) kind: DataKind,
    pub(super) mounts: Vec<MountInfo>,
    pub(super) running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ServiceKey {
    Compose { project: String, service: String },
    Swarm { service: String },
    Standalone { name: String },
}

impl ServiceKey {
    pub(crate) fn folder_name(&self) -> String {
        sanitize(&match self {
            ServiceKey::Compose { project, service } => format!("{project}_{service}"),
            ServiceKey::Swarm { service } => service.clone(),
            ServiceKey::Standalone { name } => name.clone(),
        })
    }
}

impl ContainerInfo {
    pub(crate) fn key(&self) -> ServiceKey {
        match &self.origin {
            Origin::Compose { project, service } => ServiceKey::Compose {
                project: project.clone(),
                service: service.clone(),
            },
            Origin::Swarm { service, .. } => ServiceKey::Swarm {
                service: service.clone(),
            },
            Origin::Standalone => ServiceKey::Standalone {
                name: self.name.clone(),
            },
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running
    }

    pub(crate) fn kind(&self) -> &DataKind {
        &self.kind
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn image(&self) -> &str {
        &self.image
    }

    pub(crate) fn kind_label(&self) -> &'static str {
        self.kind.label()
    }

    pub(crate) fn mounts(&self) -> &[MountInfo] {
        &self.mounts
    }

    pub(crate) fn origin(&self) -> &Origin {
        &self.origin
    }

    pub(crate) fn is_stateless(&self) -> bool {
        matches!(&self.kind, DataKind::Stateless)
    }
}

#[cfg(test)]
impl ContainerInfo {
    pub(crate) fn for_test(
        name: &str,
        origin: Origin,
        kind: DataKind,
        mounts: Vec<MountInfo>,
        running: bool,
    ) -> ContainerInfo {
        ContainerInfo {
            id: format!("id-{name}"),
            name: name.to_string(),
            image: "image".to_string(),
            origin,
            kind,
            mounts,
            running,
        }
    }
}

pub struct DockerStatus {
    pub version: String,
    pub api: String,
}

#[derive(Debug, PartialEq)]
pub enum Engine {
    Postgres,
    MySql,
    MongoDb,
    Redis,
    MinIo,
}

#[derive(Debug)]
pub enum DataKind {
    Engine(Engine),
    Volumes,
    Stateless,
}

#[derive(Debug, Clone)]
pub enum Origin {
    Compose {
        project: String,
        service: String,
    },
    Swarm {
        stack: Option<String>,
        service: String,
    },
    Standalone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountKind {
    Volume { name: String },
    Bind { source: String },
    Other(String),
}

#[derive(Debug)]
pub struct MountInfo {
    pub kind: MountKind,
    pub destination: String,
    pub rw: bool,
}

impl Engine {
    pub fn label(&self) -> &'static str {
        match self {
            Engine::Postgres => "postgres",
            Engine::MySql => "mysql",
            Engine::MongoDb => "mongo",
            Engine::Redis => "redis",
            Engine::MinIo => "minio",
        }
    }
}

impl DataKind {
    pub fn label(&self) -> &'static str {
        match self {
            DataKind::Engine(engine) => engine.label(),
            DataKind::Volumes => "volumes",
            DataKind::Stateless => "stateless",
        }
    }
}

impl MountInfo {
    pub(crate) fn type_label(&self) -> &str {
        match &self.kind {
            MountKind::Volume { .. } => "volume",
            MountKind::Bind { .. } => "bind",
            MountKind::Other(typ) => typ,
        }
    }

    pub(crate) fn display_name(&self) -> &str {
        match &self.kind {
            MountKind::Volume { name } => name,
            MountKind::Bind { source } => source,
            MountKind::Other(_) => "-",
        }
    }

    pub(crate) fn writable_volume(&self) -> Option<&str> {
        match &self.kind {
            MountKind::Volume { name } if self.rw => Some(name),
            _ => None,
        }
    }

    pub(crate) fn is_anonymous(&self) -> bool {
        matches!(&self.kind, MountKind::Volume { name }
            if name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(name: &str, rw: bool) -> MountInfo {
        MountInfo {
            kind: MountKind::Volume {
                name: name.to_string(),
            },
            destination: "/data".to_string(),
            rw,
        }
    }

    #[test]
    fn key_depends_on_origin() {
        let compose = ContainerInfo::for_test(
            "shop-db-1",
            Origin::Compose {
                project: "shop".into(),
                service: "db".into(),
            },
            DataKind::Stateless,
            Vec::new(),
            true,
        );
        assert_eq!(
            compose.key(),
            ServiceKey::Compose {
                project: "shop".into(),
                service: "db".into()
            }
        );

        let swarm = ContainerInfo::for_test(
            "stack_db.1.abc",
            Origin::Swarm {
                stack: Some("stack".into()),
                service: "stack_db".into(),
            },
            DataKind::Stateless,
            Vec::new(),
            true,
        );
        assert_eq!(
            swarm.key(),
            ServiceKey::Swarm {
                service: "stack_db".into()
            }
        );

        let standalone = ContainerInfo::for_test(
            "pg",
            Origin::Standalone,
            DataKind::Stateless,
            Vec::new(),
            true,
        );
        assert_eq!(
            standalone.key(),
            ServiceKey::Standalone { name: "pg".into() }
        );
    }

    #[test]
    fn folder_names_are_safe() {
        let compose = ServiceKey::Compose {
            project: "my app".into(),
            service: "db".into(),
        };
        assert_eq!(compose.folder_name(), "my_app_db");
        let swarm = ServiceKey::Swarm {
            service: "stack/svc".into(),
        };
        assert_eq!(swarm.folder_name(), "stack_svc");
        let standalone = ServiceKey::Standalone {
            name: "../etc".into(),
        };
        assert_eq!(standalone.folder_name(), ".._etc");
    }

    #[test]
    fn anonymous_volumes() {
        let hex64 = "ae6c6120d788399570448178317b8842722d12fcb7566eeae81abc3d871055d7";
        assert!(volume(hex64, true).is_anonymous());
        assert!(!volume(&hex64[..63], true).is_anonymous());
        assert!(!volume(&format!("{}g", &hex64[..63]), true).is_anonymous());
        assert!(!volume("pgdata", true).is_anonymous());
        let bind = MountInfo {
            kind: MountKind::Bind {
                source: hex64.to_string(),
            },
            destination: "/x".to_string(),
            rw: true,
        };
        assert!(!bind.is_anonymous());
    }

    #[test]
    fn only_writable_volumes_are_backed_up() {
        assert_eq!(volume("a", true).writable_volume(), Some("a"));
        assert_eq!(volume("a", false).writable_volume(), None);
    }
}
