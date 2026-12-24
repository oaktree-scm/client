pub mod ignore_rules;
pub mod integrate;
pub mod local;
pub mod state;
pub mod sync;
mod transition;
pub mod virtual_files;
pub mod workspace;
mod worktree;

use std::path::Path;
use oaktree_core::RepoPath;
use oaktree_crypto::ObjectId;

pub use integrate::{
    Act, BisectMark, IntegrationReport, IntegrationResult, Resolution,
};
pub use local::{CommitOptions, CommitReport, Helper, StashEntry};
pub use state::{HydrationMode, Operation, RemoteAddress, WorkspaceConfig, WorkspaceState};
pub use sync::{LandedLocally, SyncReport};
pub use workspace::{ChangesetSummary, Workspace, WorkspaceDiffFile, WorkspaceStatus};

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("{path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("storage error: {0}")]
    Storage(#[from] oaktree_storage::StorageError),
    #[error("derive error: {0}")]
    Derive(#[from] oaktree_derive::DeriveError),
    #[error("merge error: {0}")]
    Merge(#[from] oaktree_merge::MergeError),
    #[error("core error: {0}")]
    Core(#[from] oaktree_core::CoreError),
    #[error("crypto error: {0}")]
    Crypto(#[from] oaktree_crypto::CryptoError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("no .oak workspace found from {0}")]
    NotFound(String),
    #[error("workspace already exists at {0}")]
    AlreadyInitialized(String),
    #[error("workspace metadata is not usable: {0}")]
    Corrupt(String),
    #[error("revision or branch not found: {0}")]
    RevisionNotFound(String),
    #[error("{0} matches several changesets: {1:?}")]
    AmbiguousRevision(String, Vec<ObjectId>),
    #[error("path not found: {0}")]
    PathNotFound(RepoPath),
    #[error("uncommitted changes would be overwritten: {}", list(.0))]
    LocalChanges(Vec<RepoPath>),
    #[error("these files cannot be tracked, rename them or add them to .oakignore: {}", list(.0))]
    Untrackable(Vec<String>),
    #[error(transparent)]
    Client(#[from] oaktree_client::ClientError),
    #[error("this workspace is not connected to a server yet; run 'oak connect'")]
    NotConnected,
    #[error("nothing to land: every change here is already on '{0}'")]
    NothingToLand(String),
    #[error("no branch is checked out; run 'oak switch <branch>' first")]
    NotOnABranch,
    #[error("nothing to commit")]
    NothingToCommit,
    #[error("{0} already exists")]
    AlreadyExists(String),
    #[error("{0} is the current branch")]
    BranchInUse(String),
    #[error("{0} has commits that no other branch or tag contains")]
    UnmergedBranch(String),
    #[error("{0} moved while the command was running")]
    RefMoved(String),
    #[error("a {0} is in progress, continue or abort it first")]
    OperationInProgress(String),
    #[error("no operation is in progress")]
    NoOperationInProgress,
    #[error("unresolved conflicts: {}", list(.0))]
    Unresolved(Vec<RepoPath>),
    #[error("{0} still contains conflict markers")]
    StillConflicted(RepoPath),
    #[error("this virtual checkout is not mounted; run 'oak mount'")]
    NotMounted,
    #[error("a virtual checkout already loads only the files you open")]
    AlreadyVirtual,
    #[error("nothing to undo or redo")]
    NothingToUndo,
    #[error("invalid ignore rule: {0}")]
    InvalidIgnoreRule(String),
}

fn list<T: std::fmt::Display>(items: &[T]) -> String {
    const SHOWN: usize = 20;
    let mut text = items
        .iter()
        .take(SHOWN)
        .map(T::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > SHOWN {
        text.push_str(&format!(" and {} more", items.len() - SHOWN));
    }
    text
}

pub(crate) trait IoContext<T> {
    fn at(self, path: &Path) -> Result<T, WorkspaceError>;
}

impl<T> IoContext<T> for std::io::Result<T> {
    fn at(self, path: &Path) -> Result<T, WorkspaceError> {
        self.map_err(|source| WorkspaceError::Io {
            path: path.display().to_string(),
            source,
        })
    }
}
