use super::*;

#[derive(Debug, Clone)]
pub(crate) enum JobStatus {
    Waiting,
    Running {
        started: Instant,
        dir: PathBuf,
        file: Option<String>,
        bytes: u64,
    },
    Done {
        dir: PathBuf,
        took: Duration,
        outcome: Outcome,
    },
    Failed {
        dir: Option<PathBuf>,
        took: Option<Duration>,
        error: String,
    },
    Cancelled {
        dir: Option<PathBuf>,
    },
}

impl JobStatus {
    pub(super) fn dir(&self) -> Option<&Path> {
        match self {
            JobStatus::Waiting => None,
            JobStatus::Running { dir, .. } | JobStatus::Done { dir, .. } => Some(dir),
            JobStatus::Failed { dir, .. } | JobStatus::Cancelled { dir } => dir.as_deref(),
        }
    }

    pub(super) fn started(&self) -> Option<Instant> {
        match self {
            JobStatus::Running { started, .. } => Some(*started),
            _ => None,
        }
    }

    pub(super) fn finished(self, result: Result<Outcome, Failure>) -> JobStatus {
        let took = self.started().map(|s| s.elapsed());
        let dir = self.dir().map(Path::to_path_buf);
        match result {
            Ok(outcome) => JobStatus::Done {
                dir: dir.unwrap_or_default(),
                took: took.unwrap_or_default(),
                outcome,
            },
            Err(Failure::Cancelled) => JobStatus::Cancelled { dir },
            Err(Failure::Error(error)) => JobStatus::Failed { dir, took, error },
        }
    }
}

pub(crate) struct JobView {
    pub(crate) job: Job,
    pub(crate) est_bytes: Option<u64>,
    pub(crate) status: JobStatus,
}

impl JobView {
    pub(crate) fn bytes(&self) -> u64 {
        match &self.status {
            JobStatus::Running { bytes, .. } => *bytes,
            JobStatus::Done { outcome, .. } => outcome.bytes,
            _ => 0,
        }
    }

    pub(crate) fn file(&self) -> Option<&str> {
        match &self.status {
            JobStatus::Running { file, .. } => file.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn dir(&self) -> Option<&Path> {
        self.status.dir()
    }

    pub(crate) fn took(&self) -> Option<Duration> {
        match &self.status {
            JobStatus::Done { took, .. } => Some(*took),
            JobStatus::Failed { took, .. } => *took,
            _ => None,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        matches!(self.status, JobStatus::Waiting | JobStatus::Running { .. })
    }

    pub(crate) fn needs_attention(&self) -> bool {
        match &self.status {
            JobStatus::Failed { .. } | JobStatus::Cancelled { .. } => true,
            JobStatus::Done { outcome, .. } => !outcome.warnings.is_empty(),
            _ => false,
        }
    }
}

pub(crate) struct LogLine {
    pub(crate) time: String,
    pub(crate) service: String,
    pub(crate) message: String,
}

pub(crate) struct RunState {
    pub(crate) dest: PathBuf,
    pub(crate) jobs: Vec<JobView>,
    pub(crate) log: Vec<LogLine>,
    pub(crate) finished: bool,
    pub(crate) cancelling: bool,
    pub(super) started: Instant,
    pub(super) elapsed_before: Duration,
    pub(crate) elapsed: Duration,
    pub(crate) cursor: usize,
    pub(super) index_map: Vec<usize>,
    pub(super) rx: UnboundedReceiver<Event>,
    pub(super) cancel: CancelSender,
}

impl RunState {
    pub(crate) fn ok_count(&self) -> usize {
        self.jobs
            .iter()
            .filter(|j| matches!(j.status, JobStatus::Done { .. }))
            .count()
    }

    pub(crate) fn partial_count(&self) -> usize {
        self.jobs
            .iter()
            .filter(|j| matches!(&j.status, JobStatus::Done { outcome, .. } if !outcome.warnings.is_empty()))
            .count()
    }

    pub(crate) fn failed_count(&self) -> usize {
        self.jobs
            .iter()
            .filter(|j| matches!(j.status, JobStatus::Failed { .. }))
            .count()
    }

    pub(crate) fn cancelled_count(&self) -> usize {
        self.jobs
            .iter()
            .filter(|j| matches!(j.status, JobStatus::Cancelled { .. }))
            .count()
    }

    pub(crate) fn written_bytes(&self) -> u64 {
        self.jobs
            .iter()
            .filter(|j| matches!(j.status, JobStatus::Done { .. }))
            .map(JobView::bytes)
            .sum()
    }

    pub(super) fn view(&mut self, job: usize) -> Option<&mut JobView> {
        let i = *self.index_map.get(job)?;
        self.jobs.get_mut(i)
    }

    pub(super) fn apply(&mut self, event: Event) {
        match event {
            Event::Started { job, dir } => {
                if let Some(view) = self.view(job) {
                    view.status = JobStatus::Running {
                        started: Instant::now(),
                        dir,
                        file: None,
                        bytes: 0,
                    };
                }
            }
            Event::Log { job, message } => {
                let service = self
                    .view(job)
                    .map(|v| v.job.folder.clone())
                    .unwrap_or_default();
                self.log.push(LogLine {
                    time: chrono::Local::now().format("%H:%M:%S").to_string(),
                    service,
                    message,
                });
                if self.log.len() > LOG_LIMIT {
                    self.log.remove(0);
                }
            }
            Event::Progress { job, bytes: now } => {
                if let Some(JobStatus::Running { bytes, .. }) =
                    self.view(job).map(|v| &mut v.status)
                {
                    *bytes = now;
                }
            }
            Event::File { job, name } => {
                if let Some(JobStatus::Running { file, .. }) = self.view(job).map(|v| &mut v.status)
                {
                    *file = Some(name);
                }
            }
            Event::Done { job, result } => {
                if let Some(view) = self.view(job) {
                    let status = std::mem::replace(&mut view.status, JobStatus::Waiting);
                    view.status = status.finished(result);
                }
            }
            Event::Finished => self.finish(),
        }
    }

    pub(super) fn finish(&mut self) {
        for &i in &self.index_map {
            if let Some(view) = self.jobs.get_mut(i)
                && view.is_active()
            {
                let status = std::mem::replace(&mut view.status, JobStatus::Waiting);
                view.status = status.finished(Err(Failure::Error(TASK_DIED.to_string())));
            }
        }
        self.finished = true;
        self.cancelling = false;
        self.cursor = self
            .jobs
            .iter()
            .position(JobView::needs_attention)
            .unwrap_or(0);
    }
}

impl App {
    pub(super) fn spawn_backup(
        &self,
        jobs: Vec<Job>,
        dest: PathBuf,
    ) -> (UnboundedReceiver<Event>, CancelSender) {
        let (tx, rx) = unbounded_channel();
        let (cancel_tx, cancel_rx) = backup::cancel_channel();
        tokio::spawn(backup::run(
            self.client.clone(),
            jobs,
            dest,
            tx,
            cancel_rx,
            self.parallel,
        ));
        (rx, cancel_tx)
    }

    pub(super) fn start_run(&mut self, items: Vec<(Job, Option<u64>)>, dest: PathBuf) {
        if let Err(e) = std::fs::create_dir_all(&dest) {
            self.message = Some(format!("cannot create {}: {e}", dest.display()));
            return;
        }
        let jobs: Vec<Job> = items.iter().map(|(job, _)| job.clone()).collect();
        let (rx, cancel) = self.spawn_backup(jobs, dest.clone());
        let count = items.len();
        self.run = Some(RunState {
            dest,
            jobs: items
                .into_iter()
                .map(|(job, est_bytes)| JobView {
                    job,
                    est_bytes,
                    status: JobStatus::Waiting,
                })
                .collect(),
            log: Vec::new(),
            finished: false,
            cancelling: false,
            started: Instant::now(),
            elapsed_before: Duration::ZERO,
            elapsed: Duration::ZERO,
            cursor: 0,
            index_map: (0..count).collect(),
            rx,
            cancel,
        });
        self.screen = Screen::Progress;
    }

    pub(super) fn cancel_run(&mut self) -> bool {
        let Some(run) = self.run.as_mut() else {
            return false;
        };
        if run.finished || run.cancelling {
            return false;
        }
        run.cancelling = true;
        let _ = run.cancel.send(true);
        self.message = Some("cancelling, cleaning up… press ctrl+c again to quit now".to_string());
        true
    }

    pub(super) fn summary_move(&mut self, down: bool) {
        let Some(run) = self.run.as_mut() else {
            return;
        };
        run.cursor = step_cursor(run.cursor, run.jobs.len(), down);
    }

    pub(super) fn retry_failed(&mut self) {
        let Some(run) = self.run.as_ref() else {
            return;
        };
        let failed: Vec<usize> = run
            .jobs
            .iter()
            .enumerate()
            .filter(|(_, j)| {
                matches!(
                    j.status,
                    JobStatus::Failed { .. } | JobStatus::Cancelled { .. }
                )
            })
            .map(|(i, _)| i)
            .collect();
        if failed.is_empty() {
            self.message = Some("nothing failed".to_string());
            return;
        }
        let jobs = failed.iter().map(|&i| run.jobs[i].job.clone()).collect();
        let (rx, cancel) = self.spawn_backup(jobs, run.dest.clone());

        let Some(run) = self.run.as_mut() else {
            return;
        };
        for &i in &failed {
            run.jobs[i].status = JobStatus::Waiting;
        }
        run.index_map = failed;
        run.rx = rx;
        run.cancel = cancel;
        run.finished = false;
        run.elapsed_before = run.elapsed;
        run.started = Instant::now();
        self.screen = Screen::Progress;
    }

    pub(super) fn back_to_select(&mut self) {
        self.run = None;
        self.review = None;
        self.screen = Screen::Select;
    }
}
