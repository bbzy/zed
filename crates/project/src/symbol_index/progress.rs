use rpc::proto::UpdateSyntaxIndexProgress;
use std::{collections::VecDeque, ops::Range};
const LOG_LIMIT: usize = 2_000;

#[derive(Default)]
pub(super) struct SyntaxIndexActivity {
    pub activity: Option<String>,
    pub status: Option<String>,
    lines: VecDeque<String>,
    next_line: u64,
    cleared_at: u64,
}

impl SyntaxIndexActivity {
    pub fn apply(&mut self, update: &UpdateSyntaxIndexProgress) -> bool {
        if !update.diagnostics_only {
            let activity = update.active.then(|| {
                let status = update.status.as_deref().unwrap_or("Indexing");
                match update.total {
                    Some(total) => format!("{}/{total} · {status}", update.processed),
                    None => status.to_owned(),
                }
            });
            let changed = self.activity != activity;
            self.activity = activity;
            return changed;
        }
        let changed = self.status != update.status || !update.log_lines.is_empty();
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

pub(super) fn file_update(
    action: &str,
    path: &str,
    processed: u64,
    total: u64,
) -> UpdateSyntaxIndexProgress {
    UpdateSyntaxIndexProgress {
        active: true,
        processed,
        total: Some(total),
        status: Some(format!("{action} {path}")),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_progress_does_not_replace_diagnostics_or_append_log_lines() {
        let mut activity = SyntaxIndexActivity::default();
        activity.apply(&UpdateSyntaxIndexProgress {
            diagnostics_only: true,
            status: Some("cache unavailable".into()),
            log_lines: vec!["cache unavailable".into()],
            ..Default::default()
        });
        assert!(activity.apply(&file_update("Indexing", "src/main.cpp", 2, 3)));
        assert_eq!(
            activity.activity.as_deref(),
            Some("2/3 · Indexing src/main.cpp")
        );
        assert!(activity.apply(&Default::default()));
        assert!(activity.activity.is_none());
        assert_eq!(activity.status.as_deref(), Some("cache unavailable"));
        assert_eq!(activity.log_since(0).2, ["cache unavailable"]);
    }
}
