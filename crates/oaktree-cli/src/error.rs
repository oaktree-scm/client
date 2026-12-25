use crate::output::Exit;
use oaktree_api::{ApiError, ErrorKind};
use oaktree_api::orgs::Role;
use oaktree_auth::{AuthError, Permissions};
use oaktree_client::ClientError;
use oaktree_core::CoreError;
use oaktree_crypto::CryptoError;
use oaktree_storage::StorageError;
use oaktree_workspace::WorkspaceError;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("could not read JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    Advised(Box<CliError>, String),
    #[error("you are not signed in to {0}")]
    NotSignedIn(String),
    #[error("no server is set")]
    NoServer,
    #[error("{0}: {1}")]
    File(String, std::io::Error),
}

pub type Done<T> = Result<T, CliError>;

pub fn usage<T>(text: impl Into<String>) -> Done<T> {
    Err(CliError::Usage(text.into()))
}

pub trait At<T> {
    fn at(self, path: &Path) -> Done<T>;
}

impl<T> At<T> for std::io::Result<T> {
    fn at(self, path: &Path) -> Done<T> {
        self.map_err(|error| CliError::File(path.display().to_string(), error))
    }
}

fn of_status(status: u16) -> (&'static str, Exit) {
    match status {
        400 | 422 => ("invalid", Exit::Usage),
        401 => ("unauthenticated", Exit::Denied),
        403 => ("forbidden", Exit::Denied),
        404 => ("not_found", Exit::NotFound),
        409 => ("conflict", Exit::NeedsAction),
        413 => ("too_large", Exit::Failed),
        429 => ("rate_limited", Exit::Unreachable),
        503 => ("unavailable", Exit::Unreachable),
        507 => ("out_of_space", Exit::Failed),
        _ => ("internal", Exit::Failed),
    }
}

fn of_kind(kind: ErrorKind) -> (&'static str, Exit) {
    of_status(kind.status())
}

fn of_storage(error: &StorageError) -> (&'static str, Exit) {
    match error {
        StorageError::Unavailable(_) => ("unreachable", Exit::Unreachable),
        StorageError::StoreBusy(_) => ("busy", Exit::Failed),
        StorageError::NotFound(_) => ("not_found", Exit::NotFound),
        StorageError::InsufficientStorage { .. } => ("out_of_space", Exit::Failed),
        _ => ("internal", Exit::Failed),
    }
}

fn of_client(error: &ClientError) -> (&'static str, Exit) {
    match error {
        ClientError::Unreachable(_) => ("unreachable", Exit::Unreachable),
        ClientError::Refused(status, _) => of_status(status.as_u16()),
        ClientError::BadInput(_) => ("invalid", Exit::Usage),
        ClientError::Api(inner) => of_kind(inner.kind()),
        ClientError::Storage(inner) => of_storage(inner),
        _ => ("internal", Exit::Failed),
    }
}

fn of_workspace(error: &WorkspaceError) -> (&'static str, Exit) {
    match error {
        WorkspaceError::Client(inner) => of_client(inner),
        WorkspaceError::Storage(inner) => of_storage(inner),
        WorkspaceError::Derive(oaktree_derive::DeriveError::Storage(inner)) => of_storage(inner),
        WorkspaceError::Merge(oaktree_merge::MergeError::Storage(inner)) => of_storage(inner),
        WorkspaceError::NotFound(_) => ("no_workspace", Exit::NotFound),
        WorkspaceError::RevisionNotFound(_) | WorkspaceError::PathNotFound(_) => {
            ("not_found", Exit::NotFound)
        }
        WorkspaceError::Core(_)
        | WorkspaceError::InvalidIgnoreRule(_)
        | WorkspaceError::AmbiguousRevision(..) => ("invalid", Exit::Usage),
        WorkspaceError::LocalChanges(_) => ("local_changes", Exit::NeedsAction),
        WorkspaceError::Untrackable(_) => ("untrackable", Exit::NeedsAction),
        WorkspaceError::OperationInProgress(_) => ("in_progress", Exit::NeedsAction),
        WorkspaceError::Unresolved(_) | WorkspaceError::StillConflicted(_) => {
            ("conflicts", Exit::NeedsAction)
        }
        WorkspaceError::NotConnected => ("not_connected", Exit::NeedsAction),
        WorkspaceError::NotMounted => ("not_mounted", Exit::NeedsAction),
        WorkspaceError::UnmergedBranch(_) => ("unmerged", Exit::NeedsAction),
        WorkspaceError::NothingToCommit | WorkspaceError::NothingToLand(_) => {
            ("nothing_to_do", Exit::Failed)
        }
        WorkspaceError::AlreadyExists(_) | WorkspaceError::AlreadyInitialized(_) => {
            ("already_exists", Exit::Failed)
        }
        _ => ("failed", Exit::Failed),
    }
}

fn missing_role(message: &str) -> Option<String> {
    let needed = Permissions::parse(message.strip_prefix("you need '")?.split_once('\'')?.0)?;
    Some(match Role::ALL.iter().find(|role| role.permissions().contains(needed)) {
        Some(role) => format!("ask an administrator for the '{}' role", role.name()),
        None => "ask whoever runs this server".to_string(),
    })
}

impl CliError {
    pub fn class(&self) -> (&'static str, Exit) {
        match self {
            Self::Workspace(inner) => of_workspace(inner),
            Self::Client(inner) => of_client(inner),
            Self::Storage(inner) => of_storage(inner),
            Self::Api(inner) => of_kind(inner.kind()),
            Self::Advised(inner, _) => inner.class(),
            Self::Usage(_) | Self::Core(_) | Self::Json(_) => ("invalid", Exit::Usage),
            Self::NotSignedIn(_) => ("unauthenticated", Exit::Denied),
            Self::NoServer => ("no_server", Exit::Usage),
            Self::File(_, error) if error.kind() == std::io::ErrorKind::NotFound => {
                ("not_found", Exit::NotFound)
            }
            Self::Auth(_) | Self::Crypto(_) | Self::Failed(_) | Self::File(..) => {
                ("failed", Exit::Failed)
            }
        }
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Client(error) | Self::Workspace(WorkspaceError::Client(error)) => error.status(),
            _ => None,
        }
    }

    pub fn advise(self, step: impl Into<String>) -> Self {
        Self::Advised(Box::new(self), step.into())
    }

    pub fn next(&self) -> Vec<String> {
        if let Self::Advised(inner, step) = self {
            return [inner.next(), vec![step.clone()]].concat();
        }
        let steps: &[&str] = match self {
            Self::NotSignedIn(_) => &["oak login"],
            Self::NoServer => &["oak --server https://<host> ...", "export OAK_SERVER=https://<host>"],
            Self::Client(error) | Self::Workspace(WorkspaceError::Client(error)) => {
                match error {
                    ClientError::Unreachable(why) if why.contains("UnknownIssuer") => {
                        &["if you know its certificate, add: --trust <certificate.pem>"]
                    }
                    ClientError::Refused(status, why) => match status.as_u16() {
                        401 => &["oak login"],
                        403 => return missing_role(&why.message).into_iter().collect(),
                        _ => &[],
                    },
                    _ => &[],
                }
            }
            Self::Workspace(error) => match error {
                WorkspaceError::NotFound(_) => &["oak init", "oak clone <org>/<repo>"],
                WorkspaceError::LocalChanges(_) => &["oak commit -m <message>", "oak stash"],
                WorkspaceError::OperationInProgress(_) | WorkspaceError::Unresolved(_) => {
                    &["oak resolve <path>", "oak continue", "oak abort"]
                }
                WorkspaceError::StillConflicted(_) => {
                    &["edit the file, then: oak resolve <path>"]
                }
                WorkspaceError::NotConnected => &["oak connect <org>/<repo> --create"],
                WorkspaceError::NotMounted => &["oak mount"],
                WorkspaceError::RevisionNotFound(_) => &["oak branch", "oak log"],
                WorkspaceError::UnmergedBranch(_) => &["oak branch <name> --delete --force"],
                WorkspaceError::NothingToCommit => &["oak status"],
                _ => &[],
            },
            _ => &[],
        };
        steps.iter().map(|step| (*step).to_string()).collect()
    }

    pub fn envelope(&self) -> Value {
        json!({
            "ok": false,
            "error": {
                "kind": self.class().0,
                "message": self.to_string(),
                "next": self.next(),
            },
        })
    }
}
