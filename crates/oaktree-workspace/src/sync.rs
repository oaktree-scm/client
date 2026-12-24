use crate::integrate::{Act, IntegrationReport, IntegrationResult, Replay};
use crate::state::{
    Checkpoint, HydrationMode, RefEdit, RemoteAddress, WorkspaceConfig, WorkspaceState, branch_ref,
};
use crate::workspace::{OperationDraft, Workspace};
use crate::WorkspaceError;
use oaktree_client::ClientError;
use oaktree_client::remote::Remote;
use oaktree_core::{Changeset, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_merge::{LandedChangeset, Signer};
use oaktree_platform::history::History;
use oaktree_platform::landing::LandReport;
use oaktree_storage::StorageError;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

const HISTORY_AT_ONCE: usize = 2000;
const TRACKING: &str = "remote/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReport {
    pub follows: Option<String>,
    pub remote_head: Option<ObjectId>,
    pub outcome: IntegrationReport,
    pub landed: Vec<LandedChangeset>,
    pub waiting_to_land: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandedLocally {
    pub branch: String,
    pub changes: Vec<ObjectId>,
    pub uploaded_objects: u64,
    pub report: LandReport,
    pub updated_files: bool,
    pub not_synced: Option<String>,
}

struct Upstream {
    branch: String,
    history: History,
}

fn short(branch: &str) -> &str {
    branch.strip_prefix("heads/").unwrap_or(branch)
}

impl Workspace {
    pub fn attach(&self, remote: &Arc<Remote>) -> Result<(), WorkspaceError> {
        for (name, change) in self.list_refs(TRACKING)? {
            if name.starts_with(TRACKING)
                && let Some(tree) = self.derivation().known_tree(&change)?
            {
                remote.note_tree(change, tree, &self.state().hidden);
            }
        }
        remote.serve(self.cas());
        Ok(())
    }

    pub fn clone_into(
        root: &Path,
        remote: &Arc<Remote>,
        address: &RemoteAddress,
        author: &str,
        branch: Option<&str>,
        cones: Vec<RepoPath>,
        now_ns: i64,
    ) -> Result<(Self, SyncReport), WorkspaceError> {
        let branch = branch.unwrap_or(&address.default_branch);
        let config = WorkspaceConfig {
            author: author.to_string(),
            remote: Some(address.clone()),
        };
        let mut workspace = if root.join(".oak").exists() {
            let held = Self::open(root)?;
            let unfinished = held.config().remote.as_ref() == Some(address)
                && held.current_head()?.is_none();
            if !unfinished {
                return Err(WorkspaceError::AlreadyInitialized(root.display().to_string()));
            }
            held
        } else {
            let hydration = if cones.is_empty() {
                HydrationMode::Full
            } else {
                HydrationMode::Sparse { cones }
            };
            Self::create(root, &config, &WorkspaceState::on_branch(branch, hydration))?
        };
        workspace.attach(remote)?;
        let report = workspace.sync(
            remote,
            Act {
                signer: None,
                timestamp_ns: now_ns,
                dry_run: false,
            },
        )?;
        Ok((workspace, report))
    }

    fn followed(&self) -> Result<impl Iterator<Item = &str>, WorkspaceError> {
        let address = self.config().remote.as_ref().ok_or(WorkspaceError::NotConnected)?;
        let (own, usual) = (short(&self.state().active_branch), address.default_branch.as_str());
        Ok(std::iter::once(own).chain((own != usual).then_some(usual)))
    }

    fn upstream(
        &self,
        remote: &Remote,
        have: &[ObjectId],
        onto: Option<&str>,
    ) -> Result<Option<Upstream>, WorkspaceError> {
        for branch in onto.into_iter().chain(self.followed()?) {
            let found = remote.history(&format!("heads/{branch}"), have, HISTORY_AT_ONCE)?;
            if let Some(history) = found {
                return Ok(Some(Upstream {
                    branch: branch.to_string(),
                    history,
                }));
            }
        }
        Ok(None)
    }

    pub fn connect_to(&mut self, author: String, address: RemoteAddress, now_ns: i64) -> Result<(), WorkspaceError> {
        let place = |held: &RemoteAddress| (held.server.clone(), held.org.clone(), held.repo.clone());
        if self.config().remote.as_ref().map(place) != Some(place(&address)) {
            for (name, _) in self.list_refs(TRACKING)? {
                self.set_tracking_ref(&name, None, now_ns)?;
            }
        }
        self.update_config(WorkspaceConfig {
            author,
            remote: Some(address),
        })
    }

    fn take_in(&mut self, upstream: &Upstream, act: Act<'_>) -> Result<(), WorkspaceError> {
        let now_ns = act.timestamp_ns;
        let history = &upstream.history;
        self.derivation().learn(history.changes.clone())?;
        self.derivation().record_tree(&history.head, &history.tree)?;
        if act.dry_run {
            return Ok(());
        }
        self.set_tracking_ref(
            &format!("{TRACKING}{}", branch_ref(&upstream.branch)),
            Some(history.head),
            now_ns,
        )?;
        if self.state().hidden == history.hidden {
            return Ok(());
        }
        let tree = self.tree_of(self.current_head()?)?;
        self.execute(OperationDraft {
            command: "change of access".to_string(),
            timestamp_ns: now_ns,
            before_tree: tree,
            after: Checkpoint {
                state: WorkspaceState {
                    hidden: history.hidden.clone(),
                    ..self.state().clone()
                },
                tree,
            },
            refs: Vec::new(),
        })
    }

    fn published(&self) -> Result<Vec<ObjectId>, WorkspaceError> {
        Ok(self.list_refs(TRACKING)?.into_iter().map(|(_, id)| id).collect())
    }

    fn unlanded(&self) -> Result<Vec<ObjectId>, WorkspaceError> {
        match self.current_head()? {
            Some(head) => Ok(self.derivation().ahead_of(&head, &self.published()?)?),
            None => Ok(Vec::new()),
        }
    }

    fn is_straight(&self, stack: &[ObjectId]) -> Result<bool, WorkspaceError> {
        let mut below = None;
        for id in stack {
            let parents = self.derivation().position(id)?.parents;
            if parents.len() > 1 || below.is_some_and(|below| parents.first() != Some(&below)) {
                return Ok(false);
            }
            below = Some(*id);
        }
        Ok(true)
    }

    pub fn waiting_to_land(&self) -> Result<usize, WorkspaceError> {
        if self.config().remote.is_some()
            && let Some(head) = self.current_head()?
        {
            for branch in self.followed()? {
                if let Some(tip) = self.get_ref(&format!("{TRACKING}{}", branch_ref(branch)))? {
                    return Ok(self.derivation().ahead_of(&head, &[tip])?.len());
                }
            }
        }
        Ok(self.unlanded()?.len())
    }

    pub fn is_published(&self, id: &ObjectId) -> Result<bool, WorkspaceError> {
        for (_, tip) in self.list_refs(TRACKING)? {
            if self.derivation().is_ancestor(id, &tip)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn sync(&mut self, remote: &Remote, act: Act<'_>) -> Result<SyncReport, WorkspaceError> {
        self.require_idle()?;
        if self.state().detached_at.is_some() {
            return Err(WorkspaceError::NotOnABranch);
        }
        let mut have = self.unlanded()?;
        have.extend(self.published()?);
        let Some(upstream) = self.upstream(remote, &have, None)? else {
            return Ok(SyncReport {
                follows: None,
                remote_head: None,
                outcome: IntegrationReport::done(
                    IntegrationResult::AlreadyUpToDate,
                    self.current_head()?,
                ),
                landed: Vec::new(),
                waiting_to_land: self.unlanded()?.len(),
            });
        };
        self.take_in(&upstream, act)?;
        let onto = upstream.history.head;
        let report = |outcome: IntegrationReport, waiting: usize| SyncReport {
            follows: Some(upstream.branch.clone()),
            remote_head: Some(onto),
            outcome,
            landed: upstream.history.landed.clone(),
            waiting_to_land: waiting,
        };
        if self.current_head()?.is_none() {
            if !act.dry_run {
                self.adopt(onto, act.timestamp_ns)?;
            }
            return Ok(report(
                IntegrationReport::done(IntegrationResult::FastForwarded, Some(onto)),
                0,
            ));
        }
        let origin = self.origin()?;
        let stack = self.derivation().ahead_of(&origin.head, &[onto])?;
        let landed: HashSet<ObjectId> =
            upstream.history.landed.iter().map(|one| one.submitted_id).collect();
        let first_waiting =
            stack.iter().rposition(|id| landed.contains(id)).map_or(0, |last| last + 1);
        let is_straight = self.is_straight(&stack)?;
        let waiting = if is_straight || first_waiting == stack.len() {
            stack[first_waiting..].to_vec()
        } else {
            stack.iter().filter(|id| !landed.contains(id)).copied().collect()
        };
        let count = waiting.len();
        if count == stack.len() && self.derivation().is_ancestor(&onto, &origin.head)? {
            return Ok(report(
                IntegrationReport::done(IntegrationResult::AlreadyUpToDate, Some(origin.head)),
                count,
            ));
        }
        let before_tree = Some(self.known_tree(origin.head)?);
        if waiting.is_empty() {
            self.finish_at("sync", onto, &origin, before_tree, Vec::new(), act)?;
            return Ok(report(
                IntegrationReport::done(IntegrationResult::FastForwarded, Some(onto)),
                0,
            ));
        }
        let outcome = if is_straight {
            let replay = Replay {
                command: "sync",
                stack: waiting,
                onto,
                origin,
                before_tree,
            };
            self.replay(replay, act)?
        } else {
            let (branch, head) = (&upstream.branch, origin.head);
            let message = format!("merge {} with {branch}", self.state().active_branch);
            self.join("sync", onto, head, message, origin, act)?
        };
        Ok(report(outcome, count))
    }

    fn sign_stack(
        &mut self,
        stack: Vec<ObjectId>,
        signer: Signer<'_>,
        now_ns: i64,
        keep: bool,
    ) -> Result<Vec<ObjectId>, WorkspaceError> {
        let mut renamed: HashMap<ObjectId, ObjectId> = HashMap::new();
        let mut signed = Vec::with_capacity(stack.len());
        for id in &stack {
            let original = self.cas().get_changeset(id)?;
            let mut change = original.clone();
            let mut moved = false;
            for parent in &mut change.parents {
                if let Some(new) = renamed.get(parent) {
                    *parent = *new;
                    moved = true;
                }
            }
            if !moved && change.signature.is_some() {
                signed.push(*id);
                continue;
            }
            signer.sign_again(&mut change, &original);
            change.validate_hygiene()?;
            let new = self.save_change(&change, self.tree_of(Some(*id))?)?;
            renamed.insert(*id, new);
            signed.push(new);
        }
        let (Some(last), false) = (signed.last().copied(), renamed.is_empty()) else {
            return Ok(signed);
        };
        if !keep {
            return Ok(signed);
        }
        let head = self.current_head()?;
        let mut state = self.state().clone();
        let refs: Vec<RefEdit> = self.head_moves(&mut state, head, last);
        let tree = self.tree_of(Some(last))?;
        self.execute(OperationDraft {
            command: "sign".to_string(),
            timestamp_ns: now_ns,
            before_tree: tree,
            after: Checkpoint { state, tree },
            refs,
        })?;
        Ok(signed)
    }

    pub fn upload(&self, remote: &Remote, stack: &[ObjectId]) -> Result<u64, WorkspaceError> {
        let changes: Vec<Changeset> = stack
            .iter()
            .map(|id| self.cas().get_changeset(id))
            .collect::<Result<_, _>>()?;
        let blobs: BTreeSet<ObjectId> = changes
            .iter()
            .flat_map(|change| change.mutations.values())
            .filter_map(|mutation| mutation.file_entry().map(|(blob, _, _)| blob))
            .collect();
        let blobs: Vec<ObjectId> = blobs.into_iter().collect();
        let mut wanted: BTreeSet<ObjectId> = remote.missing(&blobs)?.into_iter().collect();
        self.cas().bring_blobs(&wanted.iter().copied().collect::<Vec<_>>())?;
        let mut parts = BTreeSet::new();
        for blob in blobs.iter().filter(|blob| self.cas().contains(blob)) {
            parts.extend(self.cas().blob_descriptor(blob)?.chunk_ids());
        }
        let held: Vec<ObjectId> =
            parts.into_iter().filter(|part| self.cas().contains(part)).collect();
        wanted.extend(remote.missing(&held)?);
        wanted.extend(remote.missing(stack)?);
        Ok(remote.upload(wanted.iter().map(|id| {
            self.cas()
                .get_raw_wire_frame(id)
                .map_err(|error| ClientError::Platform(error.into()))
        }))?)
    }

    pub fn share(
        &mut self,
        remote: &Remote,
        onto: Option<&str>,
        act: Act<'_>,
    ) -> Result<(String, Vec<ObjectId>, u64), WorkspaceError> {
        self.require_idle()?;
        let (branch, stack) = match self.upstream(remote, &self.published()?, onto)? {
            Some(upstream) => {
                self.take_in(&upstream, act)?;
                let head = self.require_head()?;
                let stack = self.derivation().ahead_of(&head, &[upstream.history.head])?;
                (onto.map_or(upstream.branch, str::to_string), stack)
            }
            None => {
                let address =
                    self.config().remote.as_ref().ok_or(WorkspaceError::NotConnected)?;
                let branch = onto.unwrap_or(&address.default_branch).to_string();
                self.require_head()?;
                (branch, self.unlanded()?)
            }
        };
        if stack.is_empty() {
            return Err(WorkspaceError::NothingToLand(branch));
        }
        let stack = match act.signer {
            Some(signer) => self.sign_stack(stack, signer, act.timestamp_ns, !act.dry_run)?,
            None => stack,
        };
        let uploaded = self.upload(remote, &stack)?;
        Ok((branch, stack, uploaded))
    }

    pub fn land(
        &mut self,
        remote: &Remote,
        onto: Option<&str>,
        act: Act<'_>,
    ) -> Result<LandedLocally, WorkspaceError> {
        let (branch, changes, uploaded_objects) = self.share(remote, onto, act)?;
        let own = short(&self.state().active_branch);
        let is_followed = branch == own
            || self.get_ref(&format!("{TRACKING}{}", branch_ref(own)))?.is_none()
                && self.followed()?.any(|name| name == branch);
        let input = json!({ "branch": branch, "changes": changes });
        let mut landed = LandedLocally {
            branch: branch.clone(),
            uploaded_objects,
            report: remote.try_out("change.land", input, act.dry_run)?,
            updated_files: false,
            not_synced: None,
            changes,
        };
        let is_there = matches!(
            landed.report,
            LandReport::Landed { .. } | LandReport::AlreadyLanded { .. }
        );
        if is_there && is_followed && !act.dry_run {
            match self.sync(remote, act) {
                Ok(report) => landed.updated_files = report.outcome.is_clean(),
                Err(error) => landed.not_synced = Some(error.to_string()),
            }
        }
        Ok(landed)
    }

    pub fn find_remotely(
        &self,
        remote: &Remote,
        name: &str,
        act: Act<'_>,
    ) -> Result<Option<ObjectId>, WorkspaceError> {
        let Some(history) = remote.history(name, &[], HISTORY_AT_ONCE)? else {
            return Ok(None);
        };
        self.derivation().learn(history.changes)?;
        self.derivation().record_tree(&history.head, &history.tree)?;
        if !act.dry_run
            && name.parse::<ObjectId>().is_err()
            && remote.history(&branch_ref(name), &[], 1)?.is_some() {
            let tracking = format!("{TRACKING}{}", branch_ref(name));
            self.set_tracking_ref(&tracking, Some(history.head), act.timestamp_ns)?;
        }
        match self.cas().bring(&[history.head]) {
            Ok(()) => Ok(Some(history.head)),
            Err(StorageError::NotFound(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}
