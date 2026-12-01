use crate::config::Notify;
use std::process::Stdio;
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
        let mark = if self.success() { "✅" } else { "❌" };
        let mut text = format!("{mark} dockvault on {host}: {}", self.headline());
        for line in self.lines.iter().take(20) {
            text.push('\n');
            text.push_str(line);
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
}
