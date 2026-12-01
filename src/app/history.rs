use super::*;

pub(crate) struct HistoryState {
    pub(crate) dest: PathBuf,
    pub(crate) entries: Vec<crate::backup::verify::HistoryEntry>,
    pub(crate) cursor: usize,
    pub(crate) checks: HashMap<PathBuf, Result<String, String>>,
    pub(crate) checking: Option<PathBuf>,
    pub(super) rx: Option<std::sync::mpsc::Receiver<(PathBuf, Result<String, String>)>>,
}

impl App {
    pub(crate) fn history_state(&self) -> Option<&HistoryState> {
        self.history.as_ref()
    }

    pub(super) fn open_history(&mut self) {
        let dest = expand_home(self.dest_input.trim());
        match crate::backup::verify::history(&dest) {
            Ok(entries) => {
                self.history = Some(HistoryState {
                    dest,
                    entries,
                    cursor: 0,
                    checks: HashMap::new(),
                    checking: None,
                    rx: None,
                });
                self.screen = Screen::History;
            }
            Err(e) => self.message = Some(format!("no history: {e:#}")),
        }
    }

    pub(super) fn history_move(&mut self, down: bool) {
        if let Some(h) = self.history.as_mut() {
            let len = h.entries.len();
            if len > 0 {
                h.cursor = if down {
                    (h.cursor + 1) % len
                } else {
                    (h.cursor + len - 1) % len
                };
            }
        }
    }

    pub(super) fn verify_selected(&mut self) {
        let Some(h) = self.history.as_mut() else {
            return;
        };
        if h.checking.is_some() {
            self.message = Some("a check is already running".to_string());
            return;
        }
        let Some(entry) = h.entries.get(h.cursor) else {
            return;
        };
        let dir = entry.dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        h.checking = Some(dir.clone());
        h.rx = Some(rx);
        std::thread::spawn(move || {
            let report = crate::backup::verify::verify_dir(&dir);
            let result = if report.ok() {
                Ok(format!(
                    "✓ {} file(s), {} verified",
                    report.files,
                    crate::backup::human_bytes(report.bytes)
                ))
            } else {
                Err(report.problems.join("; "))
            };
            let _ = tx.send((dir, result));
        });
    }
}
