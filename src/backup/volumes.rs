use super::{Output, Reporter, exec};
use anyhow::Context;
use bollard::Docker;
use std::collections::HashSet;
use std::path::Path;

const HELPER_IMAGE: &str = super::helper::ALPINE_IMAGE;
const BIND_EXCLUDES: [&str; 6] = [".env", ".env.*", "*.pem", "*.key", "id_rsa*", "id_ed25519*"];

pub(super) async fn backup(
    client: &Docker,
    volumes: &[String],
    dir: &Path,
    report: &Reporter,
) -> anyhow::Result<Output> {
    super::helper::ensure_image(client, HELPER_IMAGE, |m| report.log(m)).await?;
    let out_dir = dir.join("volumes");
    super::create_private_dir(&out_dir).await?;

    let mut output = Output::default();
    let mut used = HashSet::new();
    let mut done_before: u64 = 0;
    for volume in volumes {
        let file_name = super::unique_name(&super::sanitize(volume), ".tar.gz", &mut used);
        let shown = format!("volumes/{file_name}");
        report.set_file(&shown);
        let what = if volume.starts_with('/') {
            "folder"
        } else {
            "volume"
        };
        report.log(format!("tar {what} {volume} → {shown}"));
        let written = tar_volume(
            client,
            volume,
            &out_dir.join(&file_name),
            report.cancel(),
            |b| report.progress(done_before + b),
        )
        .await
        .with_context(|| format!("backup of volume {volume} failed"))?;
        let bytes = written.bytes;
        report.log(format!("{shown} ✓ {}", super::human_bytes(bytes)));
        done_before += written.raw;
        output
            .files
            .push(super::FileEntry::new(&shown, &written).from(volume));
    }
    Ok(output)
}

async fn tar_volume(
    client: &Docker,
    volume: &str,
    path: &Path,
    cancel: super::CancelReceiver,
    on_progress: impl FnMut(u64),
) -> anyhow::Result<exec::Written> {
    let mut cmd = vec!["tar", "-C", "/data", "-cf", "-"];
    if volume.starts_with('/') {
        cmd.extend(BIND_EXCLUDES.iter().flat_map(|e| ["--exclude", e]));
    }
    cmd.push(".");
    let spec = super::helper::Spec {
        image: HELPER_IMAGE,
        binds: vec![format!("{volume}:/data:ro")],
        network: Some("none"),
        user: None,
    };
    let helper = super::helper::start(client, spec).await?;
    let result = exec::to_file(client, &helper, &cmd, &[], path, cancel, on_progress).await;
    super::helper::remove(client, &helper).await;
    result
}
