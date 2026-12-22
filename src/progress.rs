use crate::backup::{human_bytes, strip_control};
use serde::Deserialize;
use std::cell::Cell;
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

const LIVE_EVERY: Duration = Duration::from_millis(500);
const LOG_EVERY: Duration = Duration::from_secs(60);

/// Prints progress: one changing line in a terminal, a plain line per minute in a log file.
pub(crate) struct Meter {
    live: bool,
    last: Cell<Instant>,
    shown: Cell<bool>,
}

impl Meter {
    pub(crate) fn new() -> Self {
        Meter {
            live: std::io::stderr().is_terminal(),
            last: Cell::new(Instant::now()),
            shown: Cell::new(false),
        }
    }

    pub(crate) fn update(&self, text: &str) {
        let every = if self.live { LIVE_EVERY } else { LOG_EVERY };
        if text.is_empty() || self.last.get().elapsed() < every {
            return;
        }
        self.last.set(Instant::now());
        if self.live {
            let width = ratatui::crossterm::terminal::size().map_or(80, |(w, _)| w);
            eprint!("\r\x1b[2K{}", fit(text, width.into()));
            let _ = std::io::stderr().flush();
            self.shown.set(true);
        } else {
            println!("{text}");
        }
    }

    pub(crate) fn clear(&self) {
        if self.shown.replace(false) {
            eprint!("\r\x1b[2K");
            let _ = std::io::stderr().flush();
        }
    }

    pub(crate) fn out(&self, text: &str) {
        self.clear();
        println!("{text}");
    }

    pub(crate) fn err(&self, text: &str) {
        self.clear();
        eprintln!("{text}");
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Cuts the line so it never wraps: a wrapped line cannot be erased with `\r`.
fn fit(text: &str, width: usize) -> String {
    if text.chars().count() < width {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(width.saturating_sub(2)).collect();
    cut.push('…');
    cut
}

pub(crate) fn clock(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub(crate) struct Dump {
    pub(crate) file: String,
    pub(crate) bytes: u64,
    since: Instant,
}

impl Dump {
    pub(crate) fn new() -> Self {
        Dump {
            file: String::new(),
            bytes: 0,
            since: Instant::now(),
        }
    }

    pub(crate) fn text(&self, name: &str) -> String {
        dump_text(name, &self.file, self.bytes, self.since.elapsed())
    }
}

fn dump_text(name: &str, file: &str, bytes: u64, elapsed: Duration) -> String {
    let mut text = format!("[{name}] ");
    if !file.is_empty() {
        text.push_str(&format!("{file} · "));
    }
    // MinIO reports its size only at the end, "0 B/s" would look stuck
    if bytes == 0 {
        text.push_str(&clock(elapsed.as_secs()));
        return text;
    }
    let speed = bytes as f64 / elapsed.as_secs_f64().max(0.001);
    text.push_str(&format!(
        "{} · {}/s · {}",
        human_bytes(bytes),
        human_bytes(speed as u64),
        clock(elapsed.as_secs())
    ));
    text
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CopyStats {
    bytes: u64,
    total_bytes: u64,
    speed: f64,
    eta: Option<u64>,
}

impl CopyStats {
    pub(crate) fn text(&self) -> String {
        let mut text = String::new();
        if self.total_bytes > 0 {
            let percent = (self.bytes as f64 / self.total_bytes as f64 * 100.0).min(100.0);
            text.push_str(&format!("{percent:.0}% · "));
        }
        text.push_str(&format!(
            "{} of {} · {}/s",
            human_bytes(self.bytes),
            human_bytes(self.total_bytes),
            human_bytes(self.speed as u64)
        ));
        if let Some(eta) = self.eta {
            text.push_str(&format!(" · {} left", clock(eta)));
        }
        text
    }
}

/// One line of `rclone --use-json-log`: transfer stats, or a message worth keeping for errors.
pub(crate) fn rclone_line(line: &str) -> Result<CopyStats, String> {
    #[derive(Deserialize)]
    struct Line {
        msg: String,
        object: Option<String>,
        stats: Option<CopyStats>,
    }
    match serde_json::from_str::<Line>(line) {
        Ok(Line { stats: Some(s), .. }) => Ok(s),
        Ok(Line {
            msg,
            object: Some(file),
            ..
        }) => Err(strip_control(&format!("{file}: {msg}"))),
        Ok(Line { msg, .. }) => Err(strip_control(&msg)),
        Err(_) => Err(strip_control(line)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rclone_stats_are_readable() {
        let line = r#"{"level":"notice","msg":"x","stats":{"bytes":52428800,"totalBytes":104857600,"speed":1048576.5,"eta":50,"errors":0}}"#;
        assert_eq!(
            rclone_line(line).unwrap().text(),
            "50% · 50.0 MB of 100.0 MB · 1.0 MB/s · 0:50 left"
        );
        let start = r#"{"msg":"x","stats":{"bytes":0,"totalBytes":0,"speed":0,"eta":null}}"#;
        assert_eq!(rclone_line(start).unwrap().text(), "0 B of 0 B · 0 B/s");
    }

    #[test]
    fn rclone_errors_are_kept() {
        let line = r#"{"level":"error","msg":"AccessDenied: no"}"#;
        assert_eq!(rclone_line(line), Err("AccessDenied: no".to_string()));
        let line = r#"{"level":"error","msg":"Failed to copy: no\u001b[2J","object":"a.dump"}"#;
        assert_eq!(
            rclone_line(line),
            Err("a.dump: Failed to copy: no [2J".to_string())
        );
        assert_eq!(rclone_line("plain"), Err("plain".to_string()));
    }

    #[test]
    fn dump_line_has_size_speed_and_time() {
        assert_eq!(
            dump_text("db", "a.dump", 10 * 1024 * 1024, Duration::from_secs(10)),
            "[db] a.dump · 10.0 MB · 1.0 MB/s · 0:10"
        );
        assert_eq!(
            dump_text("s3", "objects", 0, Duration::from_secs(70)),
            "[s3] objects · 1:10"
        );
        assert_eq!(clock(3723), "1:02:03");
    }

    #[test]
    fn long_lines_are_cut_to_the_terminal() {
        assert_eq!(fit("short", 80), "short");
        assert_eq!(fit("абвгдежз", 6), "абвг…");
    }
}
