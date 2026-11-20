use rpc::proto::UpdateSyntaxIndexProgress;
use std::{
    borrow::Cow,
    collections::VecDeque,
    fmt,
    ops::Range,
    time::{Duration, Instant},
};

const LOG_LIMIT: usize = 2_000;
const UPDATE_INTERVAL: Duration = Duration::from_millis(100);
const LOG_BATCH_SIZE: usize = 128;

pub(super) fn display_file<'a>(root: &'a str, path: &str) -> Cow<'a, str> {
    if path.is_empty() {
        Cow::Borrowed(root)
    } else {
        Cow::Owned(format!("{root}/{path}"))
    }
}

#[derive(Default)]
pub(super) struct SyntaxIndexActivity {
    pub progress: Option<(u64, Option<u64>)>,
    pub status: Option<String>,
    lines: VecDeque<String>,
    next_line: u64,
    cleared_at: u64,
}

impl SyntaxIndexActivity {
    pub fn apply(&mut self, update: &UpdateSyntaxIndexProgress) -> bool {
        let progress = update.active.then_some((update.processed, update.total));
        let changed = self.progress != progress
            || self.status != update.status
            || !update.log_lines.is_empty();
        self.progress = progress;
        self.status.clone_from(&update.status);
        for line in &update.log_lines {
            if self.lines.len() == LOG_LIMIT {
                self.lines.pop_front();
            }
            self.lines.push_back(line.clone());
            self.next_line += 1;
        }
        changed
    }

    pub fn log_since(&self, cursor: u64) -> (Range<u64>, bool, Vec<String>) {
        let first_line = self.next_line - self.lines.len() as u64;
        let offset = cursor.clamp(first_line, self.next_line) - first_line;
        (
            first_line..self.next_line,
            first_line > self.cleared_at,
            self.lines.iter().skip(offset as usize).cloned().collect(),
        )
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.cleared_at = self.next_line;
    }
}

#[derive(Default)]
pub(super) struct IndexCounts {
    pub disk: u64,
    pub memory: u64,
    pub indexed: u64,
    pub skipped: u64,
    pub failed: u64,
}

impl fmt::Display for IndexCounts {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} disk reused, {} memory reused, {} indexed, {} skipped, {} failed",
            self.disk, self.memory, self.indexed, self.skipped, self.failed
        )
    }
}

pub(super) struct IndexProgress {
    sender: async_channel::Sender<UpdateSyntaxIndexProgress>,
    started: Instant,
    last_update: Instant,
    update: UpdateSyntaxIndexProgress,
    counts: IndexCounts,
    first_file: bool,
}

impl IndexProgress {
    pub fn new(sender: async_channel::Sender<UpdateSyntaxIndexProgress>) -> Self {
        let started = Instant::now();
        Self {
            sender,
            started,
            last_update: started,
            update: UpdateSyntaxIndexProgress {
                active: true,
                ..Default::default()
            },
            counts: IndexCounts::default(),
            first_file: true,
        }
    }

    pub fn log(&mut self, line: impl Into<String>) {
        let line = line.into();
        let line = line.replace(['\n', '\r'], " ");
        self.update.log_lines.push(line);
    }

    pub async fn phase(&mut self, status: impl Into<String>) {
        self.update.status = Some(status.into());
        self.flush().await;
    }

    pub async fn start_files(&mut self, total: u64) {
        self.update.total = Some(total);
        self.phase("Checking files for Tree-sitter index").await;
    }

    pub async fn start_worktree(&mut self, root: &str) {
        self.first_file = true;
        self.phase(format!("Checking files in {root}")).await;
    }

    pub async fn periodic(&mut self, processed: u64, root: &str, path: Option<&str>) {
        if self.last_update.elapsed() < UPDATE_INTERVAL
            && self.update.log_lines.len() < LOG_BATCH_SIZE
            && !(self.first_file && path.is_some())
        {
            return;
        }

        self.update.processed = processed;
        if let Some(path) = path {
            self.first_file = false;
            self.phase(format!("Processing {}", display_file(root, path)))
                .await;
        } else {
            self.phase(format!("Checking files in {root}")).await;
        }
    }

    pub async fn finish_worktree(&mut self, processed: u64, root: &str, counts: IndexCounts) {
        self.counts.disk += counts.disk;
        self.counts.memory += counts.memory;
        self.counts.indexed += counts.indexed;
        self.counts.skipped += counts.skipped;
        self.counts.failed += counts.failed;
        self.update.processed = processed;
        self.log(format!("{root}: {counts}"));
        self.phase(format!("Checked {root}")).await;
    }

    pub async fn complete(&mut self, with_warnings: bool) {
        let result = if with_warnings {
            "completed with warnings"
        } else {
            "complete"
        };
        let elapsed = self.started.elapsed().as_secs_f64();
        self.finish(format!(
            "Tree-sitter index {result} in {elapsed:.2}s: {} files checked, {}",
            self.update.processed, self.counts
        ))
        .await;
    }

    pub async fn finish(&mut self, status: impl Into<String>) {
        let status = status.into();
        self.update.active = false;
        self.log(status.clone());
        self.phase(status).await;
    }

    async fn flush(&mut self) {
        let update = UpdateSyntaxIndexProgress {
            status: self.update.status.clone(),
            log_lines: std::mem::take(&mut self.update.log_lines),
            ..self.update
        };
        if self.sender.send(update).await.is_ok() {
            self.last_update = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_index_log_retains_latest_entries_and_clears_independently_of_status() {
        let mut activity = SyntaxIndexActivity::default();
        let mut update = UpdateSyntaxIndexProgress {
            active: true,
            processed: 2000,
            total: Some(2001),
            status: Some("Checking files".to_owned()),
            log_lines: (0..=LOG_LIMIT).map(|index| index.to_string()).collect(),
            ..Default::default()
        };
        assert!(activity.apply(&update));
        let (range, truncated, lines) = activity.log_since(0);
        assert_eq!(range, 1..2001);
        assert!(truncated);
        assert_eq!(lines.len(), LOG_LIMIT);
        assert_eq!(lines.first().map(String::as_str), Some("1"));

        activity.clear();
        let (range, truncated, lines) = activity.log_since(0);
        assert_eq!(range, 2001..2001);
        assert!(!truncated);
        assert!(lines.is_empty());
        assert_eq!(activity.progress, Some((2000, Some(2001))));
        assert_eq!(activity.status.as_deref(), Some("Checking files"));

        update.active = false;
        update.status = Some("Complete".to_owned());
        update.log_lines = vec!["Complete".to_owned()];
        assert!(activity.apply(&update));
        assert_eq!(
            activity.log_since(2001),
            (2001..2002, false, vec!["Complete".to_owned()])
        );
        assert_eq!(activity.progress, None);
    }
}
