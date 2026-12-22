use anyhow::Context;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Deserialize)]
pub(crate) struct ManifestFile {
    pub(crate) name: String,
    pub(crate) bytes: u64,
    #[serde(default)]
    pub(crate) sha256: Option<String>,
    #[serde(default)]
    pub(crate) source: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ManifestRead {
    pub(crate) service: String,
    #[serde(default)]
    pub(crate) container: String,
    #[serde(default)]
    pub(crate) image: String,
    #[serde(default)]
    pub(crate) kind: Option<String>,
    #[serde(default)]
    pub(crate) strategy: String,
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) files: Vec<ManifestFile>,
}

#[derive(Debug)]
pub(crate) struct Report {
    pub(crate) service: String,
    pub(crate) files: usize,
    pub(crate) bytes: u64,
    pub(crate) problems: Vec<String>,
}

impl Report {
    pub(crate) fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

pub(crate) fn read_manifest(dir: &Path) -> anyhow::Result<ManifestRead> {
    let path = dir.join("manifest.json");
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("{} is not valid", path.display()))
}

pub(crate) fn verify_dir(dir: &Path) -> Report {
    let mut report = Report {
        service: String::new(),
        files: 0,
        bytes: 0,
        problems: Vec::new(),
    };
    let manifest = match read_manifest(dir) {
        Ok(m) => m,
        Err(e) => {
            report.problems.push(format!("{e:#}"));
            return report;
        }
    };
    report.service = manifest.service.clone();
    if manifest.status != "ok" && manifest.status != "partial" {
        report
            .problems
            .push(format!("backup status is `{}`", manifest.status));
    }
    report.problems.extend(match kind_tag(&manifest) {
        Ok(kind) => check_files(dir, kind, &manifest.files),
        Err(e) => vec![format!("{e:#}")],
    });
    if report.problems.is_empty()
        && kind_tag(&manifest).ok() == Some("minio")
        && let Err(e) = super::minio::deep_check(dir)
    {
        report.problems.push(format!("{e:#}"));
    }
    report.files = manifest.files.len();
    report.bytes = manifest.files.iter().map(|f| f.bytes).sum();
    report
}

pub(crate) const KINDS: [&str; 7] = [
    "postgres", "mysql", "mongo", "redis", "minio", "volumes", "nothing",
];

pub(crate) fn kind_tag(manifest: &ManifestRead) -> anyhow::Result<&'static str> {
    if let Some(kind) = &manifest.kind {
        return KINDS
            .iter()
            .find(|k| **k == kind.as_str())
            .copied()
            .with_context(|| format!("unknown backup kind `{kind}` (made by a newer dockvault?)"));
    }
    let s = manifest.strategy.as_str();
    let legacy = [
        ("pg_dump", "postgres"),
        ("mysqldump", "mysql"),
        ("mongodump", "mongo"),
        ("minio", "minio"),
        ("redis", "redis"),
        ("tar", "volumes"),
        ("nothing", "nothing"),
    ];
    legacy
        .iter()
        .find(|(prefix, _)| s.starts_with(prefix))
        .map(|(_, kind)| *kind)
        .with_context(|| format!("unknown backup strategy `{s}`"))
}

pub(crate) fn check_files(dir: &Path, kind: &str, files: &[ManifestFile]) -> Vec<String> {
    let mut problems = Vec::new();
    for file in files {
        if let Err(e) = check_file(dir, kind, file) {
            problems.push(format!("{}: {e:#}", file.name));
        }
    }
    problems
}

fn check_file(dir: &Path, kind: &str, file: &ManifestFile) -> anyhow::Result<()> {
    if file.name.contains("..") || file.name.starts_with('/') {
        anyhow::bail!("unsafe file name");
    }
    let path = dir.join(&file.name);
    let meta = std::fs::symlink_metadata(&path).context("missing")?;
    if !meta.file_type().is_file() {
        anyhow::bail!("not a regular file");
    }
    if meta.len() != file.bytes {
        anyhow::bail!("size is {} bytes, manifest says {}", meta.len(), file.bytes);
    }
    if let Some(expected) = &file.sha256 {
        let actual = sha256_of(&path)?;
        if &actual != expected {
            anyhow::bail!("sha256 mismatch (file changed or corrupted)");
        }
    }
    check_content(&path, kind, &file.name)
}

fn sha256_of(path: &Path) -> anyhow::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn base_name(name: &str) -> &str {
    name.strip_suffix(".gz").unwrap_or(name)
}

fn open_plain(path: &Path) -> anyhow::Result<Box<dyn Read>> {
    let file = std::io::BufReader::new(File::open(path)?);
    if path.extension().is_some_and(|e| e == "gz") {
        Ok(Box::new(flate2::read::GzDecoder::new(file)))
    } else {
        Ok(Box::new(file))
    }
}

fn head(path: &Path, n: usize) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(n);
    open_plain(path)?.take(n as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn tail(path: &Path, n: u64) -> anyhow::Result<Vec<u8>> {
    if path.extension().is_some_and(|e| e == "gz") {
        let mut reader = open_plain(path)?;
        let mut keep: Vec<u8> = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let read = reader
                .read(&mut buf)
                .context("compressed file is damaged")?;
            if read == 0 {
                break;
            }
            keep.extend_from_slice(&buf[..read]);
            let n = n as usize;
            if keep.len() > n * 4 {
                keep.drain(..keep.len() - n);
            }
        }
        let start = keep.len().saturating_sub(n as usize);
        return Ok(keep[start..].to_vec());
    }
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(n)))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(buf)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn check_content(path: &Path, kind: &str, name: &str) -> anyhow::Result<()> {
    let name = base_name(name);
    if name.ends_with(".dump") {
        if head(path, 5)? != b"PGDMP" {
            anyhow::bail!("not a pg_dump custom-format archive");
        }
    } else if name == "globals.sql" && kind == "postgres" {
        if !contains(&head(path, 512)?, b"PostgreSQL database cluster dump") {
            anyhow::bail!("not a pg_dumpall output");
        }
    } else if name.ends_with(".sql") && kind == "mysql" {
        if !contains(&tail(path, 512)?, b"-- Dump completed") {
            anyhow::bail!("dump is incomplete (no `Dump completed` line at the end)");
        }
    } else if name == super::minio::LIST && kind == "minio" {
        let dir = path.parent().context("no parent folder")?;
        super::minio::check_list(dir)?;
    } else if name == "dump.rdb" {
        if !head(path, 5)?.starts_with(b"REDIS") {
            anyhow::bail!("not a redis RDB file");
        }
    } else if name == "dump.archive" && kind == "mongo" {
        if head(path, 4)? != super::mongo::MAGIC {
            anyhow::bail!("not a mongodump archive");
        }
    } else if name.ends_with(".tar") {
        let entries = check_tar(&mut open_plain(path)?).context("archive is damaged")?;
        if entries == 0 {
            anyhow::bail!("archive is empty");
        }
    }
    Ok(())
}

fn octal(field: &[u8]) -> Option<u64> {
    let text: String = field
        .iter()
        .take_while(|b| **b != 0)
        .map(|b| *b as char)
        .collect();
    let text = text.trim();
    if text.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(text, 8).ok()
}

fn header_size(header: &[u8; 512]) -> anyhow::Result<u64> {
    let field = &header[124..136];
    if field[0] & 0x80 != 0 {
        let mut value: u64 = 0;
        for b in &field[1..] {
            value = value.checked_mul(256).context("size too large")? + u64::from(*b);
        }
        return Ok(value);
    }
    octal(field).context("bad size field")
}

pub(crate) fn check_tar(reader: &mut impl Read) -> anyhow::Result<usize> {
    let mut entries = 0;
    let mut header = [0u8; 512];
    loop {
        match read_block(reader, &mut header)? {
            false => anyhow::bail!("archive ends without the end-of-archive marker"),
            true if header.iter().all(|b| *b == 0) => return Ok(entries),
            true => {}
        }
        let stored = octal(&header[148..156]).context("bad header checksum field")?;
        let computed: u64 = header
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    u64::from(*b)
                }
            })
            .sum();
        if stored != computed {
            anyhow::bail!("corrupted header after {entries} entries");
        }
        let size = header_size(&header)?;
        let padded = size.div_ceil(512) * 512;
        let copied = std::io::copy(&mut reader.take(padded), &mut std::io::sink())?;
        if copied != padded {
            anyhow::bail!("archive is truncated inside entry {}", entries + 1);
        }
        entries += 1;
    }
}

fn read_block(reader: &mut impl Read, block: &mut [u8; 512]) -> anyhow::Result<bool> {
    let mut filled = 0;
    while filled < 512 {
        let n = reader.read(&mut block[filled..])?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            anyhow::bail!("archive is truncated inside a header");
        }
        filled += n;
    }
    Ok(true)
}

pub(crate) fn backup_dirs(path: &Path, latest: bool) -> anyhow::Result<Vec<std::path::PathBuf>> {
    if path.join("manifest.json").is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut dirs: Vec<std::path::PathBuf> = std::fs::read_dir(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.join("manifest.json").is_file())
        .filter(|p| p.extension().is_none_or(|e| e != "partial"))
        .collect();
    dirs.sort();
    if latest {
        let mut newest: std::collections::BTreeMap<String, std::path::PathBuf> = Default::default();
        for dir in dirs {
            let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            let service = name
                .rsplit_once("_backup_")
                .map_or(name, |(s, _)| s)
                .to_string();
            newest.insert(service, dir);
        }
        dirs = newest.into_values().collect();
    }
    Ok(dirs)
}

#[derive(Debug, Clone)]
pub(crate) struct HistoryEntry {
    pub(crate) dir: std::path::PathBuf,
    pub(crate) service: String,
    pub(crate) when: String,
    pub(crate) strategy: String,
    pub(crate) status: String,
    pub(crate) files: usize,
    pub(crate) bytes: u64,
}

pub(crate) fn history(dest: &Path) -> anyhow::Result<Vec<HistoryEntry>> {
    let mut entries: Vec<HistoryEntry> = backup_dirs(dest, false)?
        .into_iter()
        .map(|dir| {
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let (folder, stamp) = name.rsplit_once("_backup_").unwrap_or((&name, ""));
            let when = chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d_%H%M%S")
                .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|_| stamp.to_string());
            match read_manifest(&dir) {
                Ok(m) => HistoryEntry {
                    service: folder.to_string(),
                    when,
                    strategy: m.strategy,
                    status: m.status,
                    files: m.files.len(),
                    bytes: m.files.iter().map(|f| f.bytes).sum(),
                    dir,
                },
                Err(_) => HistoryEntry {
                    service: folder.to_string(),
                    when,
                    strategy: String::new(),
                    status: "unreadable".to_string(),
                    files: 0,
                    bytes: 0,
                    dir,
                },
            }
        })
        .collect();
    entries.sort_by(|a, b| b.when.cmp(&a.when).then(a.service.cmp(&b.service)));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_entry(name: &str, data: &[u8]) -> Vec<u8> {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000644");
        h[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
        h[156] = b'0';
        h[148..156].copy_from_slice(b"        ");
        let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        let mut out = h.to_vec();
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
        out
    }

    fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out: Vec<u8> = entries.iter().flat_map(|(n, d)| tar_entry(n, d)).collect();
        out.extend_from_slice(&[0u8; 1024]);
        out
    }

    #[test]
    fn tar_checks() {
        let good = archive(&[("a.txt", b"hello"), ("b.bin", &[7u8; 700])]);
        assert_eq!(check_tar(&mut good.as_slice()).unwrap(), 2);

        let truncated = &good[..good.len() - 1024 - 100];
        assert!(check_tar(&mut &truncated[..]).is_err());

        let mut corrupted = good.clone();
        corrupted[0] = b'X';
        assert!(check_tar(&mut corrupted.as_slice()).is_err());

        let no_end = &good[..good.len() - 1024];
        assert!(check_tar(&mut &no_end[..]).is_err());
    }

    fn gz(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn compressed_files_are_checked_after_decompression() {
        let dir = std::env::temp_dir().join(format!("ic-verify-gz-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, data: &[u8]| std::fs::write(dir.join(name), data).unwrap();
        write("ok.tar.gz", &gz(&archive(&[("a", b"x")])));
        write(
            "ok.sql.gz",
            &gz(b"CREATE TABLE t;\n-- Dump completed on 2026-11-30\n"),
        );
        write("cut.sql.gz", &gz(b"CREATE TABLE t;\nINSERT INTO t VALUES"));
        write(
            "old.sql",
            b"CREATE TABLE t;\n-- Dump completed on 2026-11-30\n",
        );
        let my = "mysql";
        assert!(check_content(&dir.join("ok.tar.gz"), "volumes", "ok.tar.gz").is_ok());
        assert!(check_content(&dir.join("ok.sql.gz"), my, "ok.sql.gz").is_ok());
        assert!(check_content(&dir.join("cut.sql.gz"), my, "cut.sql.gz").is_err());
        assert!(check_content(&dir.join("old.sql"), my, "old.sql").is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verifies_a_backup_folder() {
        let dir = std::env::temp_dir().join(format!("ic-verify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("volumes")).unwrap();
        let tar = archive(&[("x", b"data")]);
        std::fs::write(dir.join("volumes/v.tar"), &tar).unwrap();
        std::fs::write(dir.join("shop.dump"), b"PGDMP\x01\x0e").unwrap();
        let sha = |b: &[u8]| format!("{:x}", Sha256::digest(b));
        let manifest = serde_json::json!({
            "service": "svc", "strategy": "pg_dump all databases + globals", "status": "ok",
            "files": [
                {"name": "volumes/v.tar", "bytes": tar.len(), "sha256": sha(&tar)},
                {"name": "shop.dump", "bytes": 7, "sha256": sha(b"PGDMP\x01\x0e")}
            ]
        });
        std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
        assert!(verify_dir(&dir).ok(), "{:?}", verify_dir(&dir).problems);

        std::fs::write(dir.join("shop.dump"), b"PGDMX\x01\x0e").unwrap();
        let report = verify_dir(&dir);
        assert!(report.problems.iter().any(|p| p.contains("sha256")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unfinished_downloads_are_not_backups() {
        let root = std::env::temp_dir().join(format!("ic-partial-{}", std::process::id()));
        for name in [
            "a_backup_2026-12-01_030000",
            "a_backup_2026-12-02_030000.partial",
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("manifest.json"), "{}").unwrap();
        }
        let dirs = backup_dirs(&root, true).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(dirs, [root.join("a_backup_2026-12-01_030000")]);
    }
}
