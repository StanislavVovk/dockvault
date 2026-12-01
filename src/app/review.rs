use super::*;

pub(crate) struct ReviewState {
    pub(crate) dest: PathBuf,
    pub(super) keys: HashSet<ServiceKey>,
    pub(super) pending: Vec<Job>,
    pub(crate) preflight: Option<Preflight>,
    pub(crate) cursor: usize,
    pub(super) rx: Option<oneshot::Receiver<Refreshed>>,
}

impl ReviewState {
    pub(crate) fn rows(&self) -> Vec<(&Job, Option<&JobPreview>)> {
        match &self.preflight {
            Some(p) => p.items.iter().map(|i| (&i.job, Some(&i.preview))).collect(),
            None => self.pending.iter().map(|job| (job, None)).collect(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.preflight
            .as_ref()
            .map_or(self.pending.len(), |p| p.items.len())
    }

    pub(super) fn jobs(&self) -> Vec<Job> {
        self.rows()
            .into_iter()
            .map(|(job, _)| job.clone())
            .collect()
    }
}

impl App {
    pub(super) fn open_review(&mut self) {
        if self.dest_input.trim().is_empty() {
            self.message = Some("enter a destination folder".to_string());
            return;
        }
        let jobs = self.plan();
        if jobs.is_empty() {
            self.message = Some("nothing selected".to_string());
            return;
        }
        self.review = Some(ReviewState {
            dest: self.dest_path(),
            keys: self.selected.clone(),
            pending: jobs,
            preflight: None,
            cursor: 0,
            rx: None,
        });
        self.rerun_preflight();
        self.screen = Screen::Review;
    }

    pub(super) fn rerun_preflight(&mut self) {
        let Some(review) = self.review.as_mut() else {
            return;
        };
        review.pending = review.jobs();
        let (tx, rx) = oneshot::channel();
        let task = backup::preflight::refresh(
            self.client.clone(),
            review.keys.clone(),
            review.pending.clone(),
            review.dest.clone(),
        );
        tokio::spawn(async move {
            let _ = tx.send(task.await);
        });
        review.preflight = None;
        review.rx = Some(rx);
    }

    pub(super) fn review_move(&mut self, down: bool) {
        let Some(review) = self.review.as_mut() else {
            return;
        };
        review.cursor = step_cursor(review.cursor, review.len(), down);
    }

    pub(super) fn skip_job(&mut self) {
        let Some(review) = self.review.as_mut() else {
            return;
        };
        if review.len() <= 1 {
            self.message = Some("cannot skip the last service, press esc to go back".to_string());
            return;
        }
        let mut jobs = review.jobs();
        let job = jobs.remove(review.cursor);
        review.keys.remove(&job.key);
        review.preflight = None;
        review.pending = jobs;
        review.cursor = review.cursor.min(review.pending.len() - 1);
        self.rerun_preflight();
    }

    pub(crate) fn profile_input(&self) -> Option<&str> {
        self.profile_input.as_deref()
    }

    pub(crate) fn parallel(&self) -> usize {
        self.parallel
    }

    pub(super) fn change_parallel(&mut self, up: bool) {
        self.parallel = if up {
            (self.parallel + 1).min(crate::config::MAX_JOBS)
        } else {
            self.parallel.saturating_sub(1).max(1)
        };
        self.message = Some(format!("{} service(s) at a time", self.parallel));
    }

    pub(super) fn save_profile(&mut self, name: &str) {
        let Some(review) = self.review.as_ref() else {
            return;
        };
        let services: Vec<String> = match review.preflight.as_ref() {
            Some(p) => p.items.iter().map(|i| i.job.key.folder_name()).collect(),
            None => review.pending.iter().map(|j| j.key.folder_name()).collect(),
        };
        let dest = std::path::absolute(&review.dest).unwrap_or_else(|_| review.dest.clone());
        self.message = Some(
            match crate::config::save_profile(name, &services, &dest, self.parallel) {
                Ok(path) => format!(
                    "saved: dockvault backup --profile {name}  ({})",
                    path.display()
                ),
                Err(e) => format!("not saved: {e:#}"),
            },
        );
    }

    pub(super) fn start_from_review(&mut self) {
        let Some(review) = self.review.as_ref() else {
            return;
        };
        let Some(preflight) = review.preflight.as_ref() else {
            self.message = Some("preflight is still running".to_string());
            return;
        };
        if preflight.items.is_empty() {
            self.message = Some("nothing to back up, press esc to go back".to_string());
            return;
        }
        if preflight.has_failures() {
            self.message =
                Some("fix the failed checks, skip the service with x, or press p".to_string());
            return;
        }
        let items = preflight
            .items
            .iter()
            .map(|i| (i.job.clone(), i.preview.est_bytes))
            .collect();
        let dest = review.dest.clone();
        self.start_run(items, dest);
    }
}
