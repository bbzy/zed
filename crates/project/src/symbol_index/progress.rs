use rpc::proto::UpdateSyntaxIndexProgress;
use std::{collections::VecDeque, ops::Range};
const LOG_LIMIT: usize = 2_000;

#[derive(Default)]
pub(super) struct SyntaxIndexActivity {
    pub status: Option<String>,
    lines: VecDeque<String>,
    next_line: u64,
    cleared_at: u64,
}

impl SyntaxIndexActivity {
    pub fn apply(&mut self, update: &UpdateSyntaxIndexProgress) -> bool {
        if !update.diagnostics_only {
            return false;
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
