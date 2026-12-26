use std::collections::BTreeSet;
use oaktree_core::{PathConflict, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_derive::View;
use oaktree_merge::ConflictedEntry;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HydrationMode {
    Full,
    Sparse {
        cones: Vec<RepoPath>,
    },
}

impl HydrationMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Sparse { .. } => "sparse",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAddress {
    pub server: String,
    pub org: String,
    pub repo: String,
    pub default_branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    pub author: String,
    pub remote: Option<RemoteAddress>,
}

impl WorkspaceConfig {
    pub fn local(author: &str) -> Self {
        Self {
            author: author.to_string(),
            remote: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingAction {
    Merge {
        theirs: ObjectId,
    },
    Replay {
        original: ObjectId,
        remaining: Vec<ObjectId>,
    },
    Commit,
    Unstash {
        stash_ref: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub command: String,
    pub action: PendingAction,
    pub message: String,
    pub origin_head: ObjectId,
    pub origin_detached: bool,
    pub conflicts: Vec<PathConflict>,
    pub entries: Vec<ConflictedEntry>,
    pub touched: BTreeSet<RepoPath>,
    pub unresolved: BTreeSet<RepoPath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BisectState {
    pub origin_branch: String,
    pub origin_detached_at: Option<ObjectId>,
    pub good: Vec<ObjectId>,
    pub bad: Option<ObjectId>,
    pub skipped: Vec<ObjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceState {
    pub active_branch: String,
    pub detached_at: Option<ObjectId>,
    pub hydration: HydrationMode,
    #[serde(default)]
    pub hidden: Vec<RepoPath>,
    pub pending: Option<Pending>,
    pub bisect: Option<BisectState>,
}

impl WorkspaceState {
    pub fn on_branch(branch: &str, hydration: HydrationMode) -> Self {
        Self {
            active_branch: branch_ref(branch),
            detached_at: None,
            hydration,
            hidden: Vec::new(),
            pending: None,
            bisect: None,
        }
    }

    pub fn view(&self) -> View<'_> {
        View {
            cones: match &self.hydration {
                HydrationMode::Full => &[],
                HydrationMode::Sparse { cones } => cones,
            },
            hidden: &self.hidden,
        }
    }

    pub fn shows(&self, path: &RepoPath) -> bool {
        self.view().shows(path)
            || (matches!(self.hydration, HydrationMode::Sparse { .. })
                && self.pending.as_ref().is_some_and(|p| p.touched.contains(path)))
    }
}

pub fn branch_ref(name: &str) -> String {
    if name.starts_with("heads/") {
        name.to_string()
    } else {
        format!("heads/{name}")
    }
}

pub fn tag_ref(name: &str) -> String {
    if name.starts_with("tags/") {
        name.to_string()
    } else {
        format!("tags/{name}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub state: WorkspaceState,
    pub tree: Option<ObjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefEdit {
    pub name: String,
    pub from: Option<ObjectId>,
    pub to: Option<ObjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: u64,
    pub command: String,
    pub timestamp_ns: i64,
    pub before: Checkpoint,
    pub after: Checkpoint,
    pub refs: Vec<RefEdit>,
    pub undone: bool,
}

impl Operation {
    pub fn inverse(&self, timestamp_ns: i64) -> Self {
        Self {
            id: self.id,
            command: format!("undo {}", self.command),
            timestamp_ns,
            before: self.after.clone(),
            after: self.before.clone(),
            refs: self
                .refs
                .iter()
                .map(|edit| RefEdit {
                    name: edit.name.clone(),
                    from: edit.to,
                    to: edit.from,
                })
                .collect(),
            undone: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogEffect {
    Append,
    SetUndone(bool),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalEntry {
    pub operation: Operation,
    pub effect: LogEffect,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OperationLog {
    pub operations: Vec<Operation>,
}

const MAX_LOGGED_OPERATIONS: usize = 256;

impl OperationLog {
    pub fn next_id(&self) -> u64 {
        self.operations.last().map_or(1, |op| op.id + 1)
    }

    pub fn record(&mut self, entry: &JournalEntry) {
        let id = entry.operation.id;
        match entry.effect {
            LogEffect::SetUndone(undone) => {
                if let Some(op) = self.operations.iter_mut().find(|op| op.id == id) {
                    op.undone = undone;
                }
            }
            LogEffect::Append => {
                self.operations.retain(|op| !op.undone && op.id != id);
                self.operations.push(entry.operation.clone());
                let excess = self.operations.len().saturating_sub(MAX_LOGGED_OPERATIONS);
                self.operations.drain(..excess);
            }
        }
    }
}
