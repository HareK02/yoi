//! Report one local prune invocation. The input list fixes identity and order;
//! the unvisited suffix needs no additional store access.

use std::fmt::{Display, Write};

const MAX_REPORT_ITEMS: usize = 50;

pub enum Outcome {
    Deleted(&'static str),
    WouldDelete(&'static str),
    Kept(&'static str),
    Absent,
    Referenced,
    Refused(&'static str),
}

// Unlike a per-item refusal, these errors stop the batch. Do not forward
// storage diagnostics: they can contain paths or parts of the failing record.
pub enum Stop {
    CheckFailed(&'static str),
    DeleteFailed(&'static str),
    DeleteUnknown,
}

pub enum Scope {
    Worker,
    Session,
}

#[derive(Clone, Copy)]
struct Item {
    index: usize,
    action: &'static str,
    reason: &'static str,
}

#[derive(Default)]
pub struct PruneReport {
    deleted: usize,
    would_delete: usize,
    kept: usize,
    absent: usize,
    referenced: usize,
    refused: usize,
    prefix: Vec<Item>,
    last_deleted: Option<Item>,
    last_refused: Option<Item>,
    stop: Option<Item>,
}

impl PruneReport {
    // Return false on a terminal error, before inspecting the next target.
    pub fn record(&mut self, index: usize, result: Result<Outcome, Stop>) -> bool {
        let item = |action, reason| Item {
            index,
            action,
            reason,
        };
        let entry = match result {
            Ok(Outcome::Deleted(reason)) => {
                self.deleted += 1;
                let entry = item("deleted", reason);
                self.last_deleted = Some(entry);
                entry
            }
            Ok(Outcome::WouldDelete(reason)) => {
                self.would_delete += 1;
                item("would_delete", reason)
            }
            Ok(Outcome::Kept(reason)) => {
                self.kept += 1;
                item("kept", reason)
            }
            Ok(Outcome::Referenced) => {
                self.referenced += 1;
                item("kept", "referenced by worker metadata")
            }
            Ok(Outcome::Absent) => {
                self.absent += 1;
                item("absent", "session already absent")
            }
            Ok(Outcome::Refused(reason)) => {
                self.refused += 1;
                let entry = item("refused", reason);
                self.last_refused = Some(entry);
                entry
            }
            Err(stop) => {
                self.stop = Some(match stop {
                    Stop::CheckFailed(reason) => item("check_failed", reason),
                    Stop::DeleteFailed(reason) => item("delete_failed", reason),
                    Stop::DeleteUnknown => {
                        item("delete_unknown", "deletion may have had partial effects")
                    }
                });
                return false;
            }
        };
        if index < MAX_REPORT_ITEMS {
            self.prefix.push(entry);
        }
        true
    }

    pub fn failed(&self) -> bool {
        self.refused > 0 || self.stop.is_some()
    }

    fn items(&self, total: usize) -> Vec<Item> {
        // Reserve the failure boundary before filling the rest of the budget
        // with the earliest results, then report in the original order.
        let mut items = std::collections::BTreeMap::new();
        if self.failed() {
            for item in [self.last_deleted, self.last_refused, self.stop]
                .into_iter()
                .flatten()
            {
                items.insert(item.index, item);
            }
        }
        if let Some(stop) = self.stop {
            let first = stop.index + 1;
            let unvisited = (first..total).map(|index| Item {
                index,
                action: "not_started",
                reason: "prune stopped",
            });
            for item in unvisited.take(MAX_REPORT_ITEMS.saturating_sub(first).max(1)) {
                items.insert(item.index, item);
            }
        }
        for item in &self.prefix {
            if items.len() == MAX_REPORT_ITEMS {
                break;
            }
            items.insert(item.index, *item);
        }
        items.into_values().collect()
    }

    pub fn append(&self, stdout: &mut String, scope: Scope, targets: &[impl Display]) {
        let items = self.items(targets.len());
        for item in &items {
            let target = targets[item.index].to_string();
            writeln!(
                stdout,
                "{}: {} ({})",
                item.action,
                target.escape_default(),
                item.reason
            )
            .unwrap();
        }
        if items.len() < targets.len() {
            writeln!(
                stdout,
                "... {} items omitted from bounded report ...",
                targets.len() - items.len()
            )
            .unwrap();
        }
        write!(
            stdout,
            "summary: deleted={} would_delete={}",
            self.deleted, self.would_delete
        )
        .unwrap();
        match scope {
            Scope::Worker => write!(stdout, " kept={}", self.kept),
            Scope::Session => write!(
                stdout,
                " kept_referenced={} kept_newer={}",
                self.referenced, self.kept
            ),
        }
        .unwrap();
        write!(stdout, " refused={}", self.refused).unwrap();
        if self.absent > 0 {
            write!(stdout, " absent={}", self.absent).unwrap();
        }
        if let Some(stop) = self.stop {
            write!(
                stdout,
                " {}=1 not_started={}",
                stop.action,
                targets.len() - stop.index - 1
            )
            .unwrap();
        }
        stdout.push('\n');
        if self.failed() {
            let location = match scope {
                Scope::Worker => "workers/<name>/metadata.json (names use Rust escapes)",
                Scope::Session => "sessions/<id>/ for presence and remaining files",
            };
            writeln!(stdout, "verify read-only: inspect {location} under the same local data root; do not repeat deletion to verify.").unwrap();
        }
    }
}
