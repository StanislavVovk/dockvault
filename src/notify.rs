use crate::backup::human_bytes;
use crate::config::Notify;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Default)]
pub(crate) struct Summary {
    pub(crate) ok: usize,
    pub(crate) partial: usize,
    pub(crate) failed: usize,
    pub(crate) skipped: usize,
    pub(crate) cancelled: usize,
    pub(crate) checked: usize,
    pub(crate) lines: Vec<String>,
    pub(crate) fatal: Option<String>,
    pub(crate) sizes: Vec<(String, u64)>,
    pub(crate) backup_time: Duration,
    pub(crate) copies: Vec<Copy>,
}

#[derive(Debug, Clone)]
pub(crate) struct Copy {
    pub(crate) target: String,
    pub(crate) done: usize,
    pub(crate) total: usize,
    pub(crate) time: Duration,
}

/// Telegram rejects messages over 4096 characters, and then the alert is lost.
const TEXT_LIMIT: usize = 3900;
const LINE_LIMIT: usize = 400;

/// Keeps the start (what failed) and more of the end (the last error).
fn shorten(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let head = max / 3;
    let tail = max - head - 1;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(count - tail).collect();
    format!("{start}…{end}")
}

fn duration(time: Duration) -> String {
    match time.as_secs() {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min", (s + 30) / 60),
        s => format!("{} h {} min", s / 3600, s / 60 % 60),
    }
}

impl Summary {
    pub(crate) fn success(&self) -> bool {
        self.fatal.is_none()
            && self.partial == 0
            && self.failed == 0
            && self.skipped == 0
            && self.cancelled == 0
    }

    pub(crate) fn headline(&self) -> String {
        if let Some(fatal) = &self.fatal {
            return format!("backup failed: {fatal}");
        }
        format!(
            "{} ok, {} failed, {} partial, {} skipped{}",
            self.ok,
            self.failed,
            self.partial,
            self.skipped,
            [
                (self.cancelled > 0).then(|| format!(", {} cancelled", self.cancelled)),
                (self.checked > 0).then(|| format!(", {} verified only", self.checked)),
            ]
            .into_iter()
            .flatten()
            .collect::<String>()
        )
    }

    fn text(&self, host: &str) -> String {
        let mut lines = Vec::new();
        if self.success() && !self.sizes.is_empty() {
            let plural = if self.ok == 1 { "" } else { "s" };
            lines.push(format!("✅ {host}: {} backup{plural} OK", self.ok));
        } else {
            let mark = if self.success() { "✅" } else { "❌" };
            let headline = shorten(&self.headline(), LINE_LIMIT);
            lines.push(format!("{mark} dockvault on {host}: {headline}"));
        }
        // problems first: a message that is too long loses its end
        lines.extend(self.lines.iter().take(6).map(|l| shorten(l, LINE_LIMIT)));
        if self.lines.len() > 6 {
            lines.push(format!("… and {} more, see the log", self.lines.len() - 6));
        }
        if !self.sizes.is_empty() {
            let total = self.sizes.iter().map(|(_, bytes)| bytes).sum();
            lines.push(format!(
                "💾 {} in {}",
                human_bytes(total),
                duration(self.backup_time)
            ));
        }
        for copy in &self.copies {
            lines.push(format!(
                "☁️ {}: {} of {} uploaded in {}",
                copy.target,
                copy.done,
                copy.total,
                duration(copy.time)
            ));
        }
        if !self.sizes.is_empty() {
            lines.push(String::new());
            for (name, bytes) in &self.sizes {
                lines.push(format!("{name}  {}", human_bytes(*bytes)));
            }
        }
        let text = lines.join("\n");
        if text.chars().count() > TEXT_LIMIT {
            let start: String = text.chars().take(TEXT_LIMIT).collect();
            return format!("{start}…");
        }
        text
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_else(|_| "unknown host".to_string())
}

fn quote(value: &str) -> String {
    let escaped: String = value
        .chars()
        .flat_map(|c| match c {
            '\\' => vec!['\\', '\\'],
            '"' => vec!['\\', '"'],
            '\n' => vec!['\\', 'n'],
            '\r' => vec![],
            c => vec![c],
        })
        .collect();
    format!("\"{escaped}\"")
}

fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub(crate) fn ping_url(base: &str, summary: &Summary) -> String {
    let base = base.trim_end_matches('/');
    if base.contains("/api/push/") {
        let status = if summary.success() { "up" } else { "down" };
        let separator = if base.contains('?') { '&' } else { '?' };
        format!(
            "{base}{separator}status={status}&msg={}",
            percent_encode(&summary.headline())
        )
    } else if summary.success() {
        base.to_string()
    } else {
        format!("{base}/fail")
    }
}

fn curl_config(url: &str, json_body: Option<&str>) -> String {
    let mut config = format!("url = {}\n", quote(url));
    if let Some(body) = json_body {
        config.push_str("header = \"Content-Type: application/json\"\n");
        config.push_str(&format!("data = {}\n", quote(body)));
    }
    config
}

async fn curl(config: String) -> anyhow::Result<()> {
    let mut child = tokio::process::Command::new("curl")
        .args([
            "-fsS",
            "--max-time",
            "20",
            "--retry",
            "2",
            "-o",
            "/dev/null",
            "-K",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot run curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(config.as_bytes()).await?;
    }
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        anyhow::bail!(
            "curl failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub(crate) async fn send_problems(notify: &Notify, summary: &Summary) {
    if !summary.success() {
        send(notify, summary).await;
    }
}

pub(crate) async fn send(notify: &Notify, summary: &Summary) {
    if notify.is_empty() {
        return;
    }
    let host = hostname();
    let loud = !summary.success() || notify.on_success;
    let mut problems = Vec::new();

    if let Some(url) = &notify.ping_url
        && let Err(e) = curl(curl_config(&ping_url(url, summary), None)).await
    {
        problems.push(format!("ping: {e:#}"));
    }
    if loud
        && let (Some(token), Some(chat)) = (&notify.telegram_bot_token, &notify.telegram_chat_id)
    {
        let body = serde_json::json!({ "chat_id": chat, "text": summary.text(&host) });
        let url = format!("https://api.telegram.org/bot{token}/sendMessage");
        if let Err(e) = curl(curl_config(&url, Some(&body.to_string()))).await {
            problems.push(format!("telegram: {e:#}"));
        }
    }
    if loud && let Some(url) = &notify.webhook_url {
        let body = serde_json::json!({
            "host": host,
            "success": summary.success(),
            "summary": summary.headline(),
            "ok": summary.ok,
            "failed": summary.failed,
            "partial": summary.partial,
            "skipped": summary.skipped,
            "cancelled": summary.cancelled,
            "text": summary.text(&host),
        });
        if let Err(e) = curl(curl_config(url, Some(&body.to_string()))).await {
            problems.push(format!("webhook: {e:#}"));
        }
    }
    for problem in problems {
        eprintln!("warning: notification failed ({problem})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok() -> Summary {
        Summary {
            ok: 2,
            ..Summary::default()
        }
    }

    fn bad() -> Summary {
        Summary {
            ok: 1,
            failed: 1,
            ..Summary::default()
        }
    }

    #[test]
    fn ping_urls_follow_the_service_convention() {
        let kuma = "https://kuma.example/api/push/AbC";
        assert_eq!(
            ping_url(kuma, &ok()),
            "https://kuma.example/api/push/AbC?status=up&msg=2%20ok%2C%200%20failed%2C%200%20partial%2C%200%20skipped"
        );
        assert!(ping_url(kuma, &bad()).contains("status=down"));
        let hc = "https://hc-ping.com/uuid/";
        assert_eq!(ping_url(hc, &ok()), "https://hc-ping.com/uuid");
        assert_eq!(ping_url(hc, &bad()), "https://hc-ping.com/uuid/fail");
    }

    #[test]
    fn curl_config_escapes_values() {
        let config = curl_config("https://x/y", Some("{\"text\":\"a\\nb\"}"));
        assert!(config.contains("url = \"https://x/y\""));
        assert!(config.contains("data = \"{\\\"text\\\":\\\"a\\\\nb\\\"}\""));
        assert!(!config.contains('\r'));
    }

    #[test]
    fn summary_text() {
        let s = Summary {
            fatal: Some("preflight failed".into()),
            ..Summary::default()
        };
        assert!(!s.success());
        assert!(
            s.text("srv")
                .starts_with("❌ dockvault on srv: backup failed: preflight failed")
        );
        assert!(ok().text("srv").starts_with("✅"));
    }

    fn nightly() -> Summary {
        Summary {
            ok: 2,
            sizes: vec![
                ("qa_db".into(), 1024 * 1024 * 1024),
                ("crm_db".into(), 2048),
            ],
            backup_time: Duration::from_secs(120),
            copies: vec![Copy {
                target: "aws".into(),
                done: 2,
                total: 2,
                time: Duration::from_secs(24 * 60),
            }],
            ..Summary::default()
        }
    }

    #[test]
    fn success_lists_sizes_and_copies() {
        assert_eq!(
            nightly().text("srv"),
            "✅ srv: 2 backups OK\n💾 1.0 GB in 2 min\n☁️ aws: 2 of 2 uploaded in 24 min\n\n\
             qa_db  1.0 GB\ncrm_db  2.0 KB"
        );
    }

    #[test]
    fn long_errors_still_fit_into_telegram() {
        let mut s = nightly();
        s.failed = 30;
        s.lines = vec![format!("offsite aws: {} last error", "ї".repeat(5000)); 30];
        s.sizes = vec![("a_long_service_name".repeat(5), 1); 200];
        let text = s.text("srv");
        assert!(text.chars().count() < 4096);
        assert!(text.starts_with("❌ dockvault on srv: 2 ok, 30 failed"));
        assert!(text.contains("offsite aws: ") && text.contains("last error"));
        assert!(text.contains("and 24 more"));
    }
}
