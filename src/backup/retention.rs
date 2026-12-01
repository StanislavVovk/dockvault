use anyhow::Context;
use chrono::{Duration, NaiveDateTime};
use std::path::{Path, PathBuf};

const STAMP_FORMAT: &str = "%Y-%m-%d_%H%M%S";
const STAMP_LEN: usize = "2026-01-01_000000".len();

fn stamp_of(dir_name: &str, folder: &str) -> Option<NaiveDateTime> {
    let stamp = dir_name.strip_prefix(folder)?.strip_prefix("_backup_")?;
    if stamp.len() != STAMP_LEN {
        return None;
    }
    NaiveDateTime::parse_from_str(stamp, STAMP_FORMAT).ok()
}

pub(crate) fn old_dirs(
    listing: &str,
    folder: &str,
    keep_days: u32,
    now: NaiveDateTime,
    keep: &[String],
) -> Vec<String> {
    let cutoff = now - Duration::days(i64::from(keep_days));
    let mut old: Vec<String> = listing
        .lines()
        .map(|l| l.trim().trim_end_matches('/'))
        .filter(|name| !keep.iter().any(|k| k == name))
        .filter(|name| stamp_of(name, folder).is_some_and(|stamp| stamp < cutoff))
        .map(String::from)
        .collect();
    old.sort();
    old
}

pub(crate) fn prune(
    dest: &Path,
    folder: &str,
    keep_days: u32,
    now: NaiveDateTime,
    keep: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    if keep_days == 0 {
        return Ok(Vec::new());
    }
    let cutoff = now - Duration::days(i64::from(keep_days));
    let mut removed = Vec::new();
    let entries =
        std::fs::read_dir(dest).with_context(|| format!("cannot read {}", dest.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path == keep {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        let Some(stamp) = stamp_of(&name, folder) else {
            continue;
        };
        if stamp >= cutoff {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.file_type().is_dir() {
            continue;
        }
        std::fs::remove_dir_all(&path)
            .with_context(|| format!("cannot remove {}", path.display()))?;
        removed.push(path);
    }
    removed.sort();
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, STAMP_FORMAT).unwrap()
    }

    #[test]
    fn old_remote_dirs() {
        let listing = "shop_backup_2026-11-01_030000/\nshop_backup_2026-11-28_030000/\nshop_db_backup_2026-11-01_030000/\nshop_backup_2026-11-29_030000/\n";
        let keep = vec!["shop_backup_2026-11-29_030000".to_string()];
        assert_eq!(
            old_dirs(listing, "shop", 7, at("2026-11-29_030000"), &keep),
            vec!["shop_backup_2026-11-01_030000".to_string()]
        );
    }

    #[test]
    fn stamp_matches_only_this_service() {
        assert!(stamp_of("shop_backup_2026-11-01_030000", "shop").is_some());
        assert!(stamp_of("shop_db_backup_2026-11-01_030000", "shop").is_none());
        assert!(stamp_of("shop_backup_2026-11-01_030000.old", "shop").is_none());
        assert!(stamp_of("shop_backup_not-a-date-at-all", "shop").is_none());
        assert!(stamp_of("other_backup_2026-11-01_030000", "shop").is_none());
    }

    #[test]
    fn prunes_old_folders_of_one_service_only() {
        let dest = std::env::temp_dir().join(format!("ic-retention-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::create_dir_all(&dest).unwrap();
        let make = |name: &str| {
            let p = dest.join(name);
            std::fs::create_dir_all(&p).unwrap();
            p
        };
        let old = make("shop_backup_2026-11-01_030000");
        let fresh = make("shop_backup_2026-11-25_030000");
        let current = make("shop_backup_2026-11-29_030000");
        let other = make("shop_db_backup_2026-11-01_030000");
        let notes = make("notes");
        let link = dest.join("shop_backup_2026-10-01_030000");
        std::os::unix::fs::symlink(&notes, &link).unwrap();

        let removed = prune(&dest, "shop", 7, at("2026-11-29_030000"), &current).unwrap();

        assert_eq!(removed, vec![old.clone()]);
        assert!(!old.exists());
        assert!(fresh.exists() && current.exists() && other.exists() && notes.exists());
        assert!(link.symlink_metadata().is_ok());
        assert!(
            prune(&dest, "shop", 0, at("2030-01-01_000000"), &current)
                .unwrap()
                .is_empty()
        );
        std::fs::remove_dir_all(&dest).unwrap();
    }
}
