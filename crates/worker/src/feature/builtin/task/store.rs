//! Bounded displays are not recovery evidence.
mod recovery;
use std::sync::{Arc, Mutex};

use agen::Item;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Pending,
    Inprogress,
    Completed,
    Deleted,
}

impl TaskStatus {
    pub fn is_retained(self) -> bool {
        !matches!(self, Self::Deleted)
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Pending => "pending",
            Self::Inprogress => "inprogress",
            Self::Completed => "completed",
            Self::Deleted => "deleted",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TaskEntry {
    pub taskid: u64,
    pub status: TaskStatus,
    pub subject: String,
    pub description: String,
}

// Mutation order is part of the success receipt only, never TaskGet/List.
// Earlier results contain the same flattened task without an order.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TaskMutation {
    #[serde(flatten)]
    pub task: TaskEntry,
    pub mutation_order: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Inner {
    high_water: u64,
    pending_calls: Vec<session_store::LoggedSessionHistoryEntryId>,
    covered_results: Vec<session_store::LoggedSessionHistoryEntryId>,
    mutation_order: u64,
    uncertain_order: bool,
    missing_prefix: bool,
    unverified: bool,
    unknown_id: bool,
    tasks: Vec<TaskEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct TaskStore {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TaskSnapshot {
    pub tasks: Vec<TaskEntry>,
}

pub const DEFAULT_TASK_LIST_LIMIT: usize = 20;

impl TaskStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn create(
        &self,
        subject: String,
        description: String,
    ) -> Result<TaskMutation, TaskStoreError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.missing_prefix || inner.unknown_id {
            return Err(TaskStoreError::UnknownHighWater);
        }
        let order = inner
            .mutation_order
            .checked_add(1)
            .ok_or(TaskStoreError::Exhausted)?;
        let task = TaskEntry {
            taskid: inner
                .high_water
                .checked_add(1)
                .ok_or(TaskStoreError::Exhausted)?,
            status: TaskStatus::Pending,
            subject,
            description,
        };
        inner.high_water = task.taskid;
        inner.tasks.push(task.clone());
        inner.mutation_order = order;
        Ok(TaskMutation {
            task,
            mutation_order: Some(order),
        })
    }

    pub fn list(&self) -> Vec<TaskEntry> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tasks
            .clone()
    }

    pub fn get(&self, taskid: u64) -> Option<TaskEntry> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tasks
            .iter()
            .find(|t| t.taskid == taskid)
            .cloned()
    }

    pub(crate) fn update(
        &self,
        taskid: u64,
        status: Option<TaskStatus>,
        subject: Option<String>,
        description: Option<String>,
    ) -> Result<TaskMutation, TaskStoreError> {
        if status.is_none() && subject.is_none() && description.is_none() {
            return Err(TaskStoreError::NoFields);
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let task_position = inner
            .tasks
            .iter()
            .position(|t| t.taskid == taskid)
            .ok_or(TaskStoreError::Missing(taskid))?;
        let order = inner
            .mutation_order
            .checked_add(1)
            .ok_or(TaskStoreError::Exhausted)?;
        let task = &mut inner.tasks[task_position];
        if let Some(status) = status {
            task.status = status;
        }
        if let Some(subject) = subject {
            task.subject = subject;
        }
        if let Some(description) = description {
            task.description = description;
        }
        let updated = task.clone();
        if !updated.status.is_retained() {
            inner.tasks.remove(task_position);
        }
        inner.mutation_order = order;
        Ok(TaskMutation {
            task: updated,
            mutation_order: Some(order),
        })
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStoreError {
    Missing(u64),
    NoFields,
    UnknownHighWater,
    Exhausted,
}

impl std::fmt::Display for TaskStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownHighWater => {
                f.write_str("Incomplete task history: cannot safely allocate task IDs")
            }
            Self::Exhausted => f.write_str("Task IDs exhausted"),
            Self::Missing(id) => write!(f, "taskid {id} not found"),
            Self::NoFields => {
                f.write_str("at least one of status, subject, description is required")
            }
        }
    }
}

impl std::error::Error for TaskStoreError {}

pub fn snapshot_overview(tasks: &[TaskEntry]) -> String {
    let pending = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Pending)
        .count();
    let inprogress = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Inprogress)
        .count();
    let completed = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Completed)
        .count();
    format!(
        "TaskStore: {} task(s) (pending: {pending}, inprogress: {inprogress}, completed: {completed})",
        tasks.len()
    )
}

impl TaskStore {
    pub fn replace(&self, restored: Self) {
        let state = restored
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }

    pub fn describe(&self, mut text: String) -> String {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.missing_prefix {
            text.push_str(" Incomplete task history: inherited segment lacks a recovery checkpoint; earlier tasks and IDs may be missing.");
        }
        if state.uncertain_order {
            text.push_str(" Incomplete task history: overlapping legacy mutations lack execution order; using saved result order.");
        }
        if !state.pending_calls.is_empty() {
            text.push_str(" Pending task calls without terminal results are not included.");
        }
        if state.unverified {
            text.push_str(" Incomplete task history: missing, ambiguous or unverifiable mutation results were excluded.");
        }
        if state.missing_prefix || state.unknown_id {
            text.push_str(" TaskCreate unavailable: allocation high-water mark unknown.");
        }
        text
    }

    pub fn overview(&self) -> String {
        let tasks = self.list();
        let mut text = snapshot_overview(&tasks);
        if tasks.len() > DEFAULT_TASK_LIST_LIMIT {
            text.push_str(&format!(
                " First {DEFAULT_TASK_LIST_LIMIT} shown; {} omitted.",
                tasks.len() - DEFAULT_TASK_LIST_LIMIT
            ));
        }
        self.describe(text)
    }

    pub fn snapshot_text(&self) -> String {
        let tasks = self
            .list()
            .into_iter()
            .take(DEFAULT_TASK_LIST_LIMIT)
            .collect();
        let json = serde_json::to_string_pretty(&TaskSnapshot { tasks })
            .expect("serializable task display");
        format!("{}\n\n```json\n{json}\n```\n", self.overview())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_task_is_retained_until_deleted() {
        let store = TaskStore::new();
        store.create("step".into(), "description".into()).unwrap();
        store
            .update(1, Some(TaskStatus::Completed), None, None)
            .unwrap();
        assert_eq!(store.list()[0].status, TaskStatus::Completed);

        let deleted = store
            .update(1, Some(TaskStatus::Deleted), None, None)
            .unwrap();
        assert_eq!(deleted.task.status, TaskStatus::Deleted);
        assert!(store.list().is_empty());
    }
}
