use std::collections::{BTreeMap, BTreeSet};
use oaktree_core::{FileMutation, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_derive::{FileEntry, TreeStager};
use oaktree_merge::{
    BisectStep, ConflictedEntry, MergeOutcome, PathConflict, RebaseStackOutcome, Signer,
    TextMergeOptions, TextMergeResult, ThreeWayMerger, bisect_step, has_conflict_markers,
    merge_text_three_way_opts, rebase_changeset_stack,
};
use serde::{Deserialize, Serialize};
use crate::local::{NewChange, upsert};
use crate::state::{
    BisectState, Checkpoint, Pending, PendingAction, RefEdit, WorkspaceState,
};
use crate::workspace::{OperationDraft, Workspace};
use crate::worktree::read_content;
use crate::{IoContext, WorkspaceError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationResult {
    AlreadyUpToDate,
    FastForwarded,
    Completed,
    Conflicted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrationReport {
    pub result: IntegrationResult,
    pub head: Option<ObjectId>,
    pub merge_base: Option<ObjectId>,
    pub mapping: Vec<(ObjectId, ObjectId)>,
    pub conflicts: Vec<PathConflict>,
}

impl IntegrationReport {
    pub(crate) fn done(result: IntegrationResult, head: Option<ObjectId>) -> Self {
        Self {
            result,
            head,
            merge_base: None,
            mapping: Vec::new(),
            conflicts: Vec::new(),
        }
    }

    pub fn is_clean(&self) -> bool {
        self.result != IntegrationResult::Conflicted
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Working,
    Mine,
    Theirs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BisectMark {
    Good,
    Bad,
    Skip,
}

#[derive(Clone, Copy)]
pub struct Act<'a> {
    pub signer: Option<Signer<'a>>,
    pub timestamp_ns: i64,
    pub dry_run: bool,
}

pub(crate) struct Origin {
    pub head: ObjectId,
    pub detached: bool,
}

struct Halt {
    command: String,
    action: PendingAction,
    message: String,
    base: ObjectId,
    conflicts: Vec<PathConflict>,
    entries: Vec<ConflictedEntry>,
    clean: BTreeMap<RepoPath, FileMutation>,
}

pub(crate) struct Replay<'a> {
    pub command: &'a str,
    pub stack: Vec<ObjectId>,
    pub onto: ObjectId,
    pub origin: Origin,
    pub before_tree: Option<ObjectId>,
}

fn subject(message: &str) -> &str {
    message.lines().next().unwrap_or_default()
}

fn brings_in_mine(command: &str) -> bool {
    matches!(command, "sync" | "rebase")
}

fn seen_from(command: &str, conflicts: Vec<PathConflict>) -> Vec<PathConflict> {
    if brings_in_mine(command) {
        conflicts.into_iter().map(PathConflict::from_the_other_side).collect()
    } else {
        conflicts
    }
}

impl Workspace {
    pub(crate) fn origin(&self) -> Result<Origin, WorkspaceError> {
        Ok(Origin {
            head: self.require_head()?,
            detached: self.state().detached_at.is_some(),
        })
    }

    fn merge_tree(
        &self,
        base: Option<ObjectId>,
        ours: ObjectId,
        theirs: ObjectId,
    ) -> Result<MergeOutcome, WorkspaceError> {
        let mut stager = TreeStager::new(self.cas());
        let outcome =
            ThreeWayMerger::merge_trees(&mut stager, base.as_ref(), &ours, &theirs, None)?;
        self.cas().put_batch(&stager.take_pending())?;
        Ok(outcome)
    }

    pub(crate) fn known_tree(&self, changeset: ObjectId) -> Result<ObjectId, WorkspaceError> {
        Ok(self.derivation().derive_tree_manifest(&changeset)?)
    }

    fn halt(
        &mut self,
        halt: Halt,
        origin: &Origin,
        before_tree: Option<ObjectId>,
        act: Act<'_>,
    ) -> Result<(), WorkspaceError> {
        if self.state().pending.is_none() {
            let dirty = self.status()?.changed_paths();
            if !dirty.is_empty() {
                return Err(WorkspaceError::LocalChanges(dirty));
            }
        }
        if act.dry_run {
            return Ok(());
        }
        let mut stager = TreeStager::new(self.cas());
        let mut mutations = halt.clean;
        let marking = TextMergeOptions {
            theirs_is_mine: brings_in_mine(&halt.command),
            ..TextMergeOptions::default()
        };
        let is_text = |path: &RepoPath| {
            halt.conflicts
                .iter()
                .any(|c| c.path() == path && matches!(c, PathConflict::ContentConflict { .. }))
        };
        for entry in &halt.entries {
            let rendered = match (&entry.ours, &entry.theirs) {
                (Some(ours), Some(theirs)) if ours.mode == theirs.mode && is_text(&entry.path) => {
                    let base = match &entry.base {
                        Some(base) => stager.blob_bytes(&base.blob_id)?,
                        None => Vec::new(),
                    };
                    let ours_bytes = stager.blob_bytes(&ours.blob_id)?;
                    let theirs_bytes = stager.blob_bytes(&theirs.blob_id)?;
                    match merge_text_three_way_opts(&base, &ours_bytes, &theirs_bytes, marking) {
                        TextMergeResult::Conflicted {
                            rendered_with_markers,
                            ..
                        } => {
                            let size = rendered_with_markers.len() as u64;
                            Some(FileMutation::Upsert {
                                blob_id: stager.stage_blob(rendered_with_markers),
                                mode: ours.mode,
                                size,
                            })
                        }
                        _ => None,
                    }
                }
                (None, Some(theirs)) if entry.base.is_some() => Some(upsert(*theirs)),
                _ => None,
            };
            if let Some(mutation) = rendered {
                mutations.insert(entry.path.clone(), mutation);
            }
        }
        let base_tree = self.known_tree(halt.base)?;
        let tree = stager.apply(Some(base_tree), &mutations)?;
        self.cas().put_batch(&stager.take_pending())?;

        let unresolved: BTreeSet<RepoPath> =
            halt.conflicts.iter().map(|c| c.path().clone()).collect();
        let mut state = self.state().clone();
        if halt.base != origin.head {
            state.detached_at = Some(halt.base);
        }
        state.pending = Some(Pending {
            command: halt.command.clone(),
            action: halt.action,
            message: halt.message,
            origin_head: origin.head,
            origin_detached: origin.detached,
            conflicts: halt.conflicts,
            touched: mutations
                .into_keys()
                .chain(unresolved.iter().cloned())
                .chain(halt.entries.iter().map(|entry| entry.path.clone()))
                .collect(),
            entries: halt.entries,
            unresolved,
        });
        self.execute(OperationDraft {
            command: halt.command,
            timestamp_ns: act.timestamp_ns,
            before_tree,
            after: Checkpoint {
                state,
                tree: Some(tree),
            },
            refs: Vec::new(),
        })
    }

    pub(crate) fn finish_at(
        &mut self,
        command: &str,
        tip: ObjectId,
        origin: &Origin,
        before_tree: Option<ObjectId>,
        extra_refs: Vec<RefEdit>,
        act: Act<'_>,
    ) -> Result<(), WorkspaceError> {
        let mut state = WorkspaceState {
            detached_at: origin.detached.then_some(origin.head),
            pending: None,
            ..self.state().clone()
        };
        let mut refs = self.head_moves(&mut state, Some(origin.head), tip);
        refs.extend(extra_refs);
        let tree = self.tree_of(Some(tip))?;
        let draft = OperationDraft {
            command: command.to_string(),
            timestamp_ns: act.timestamp_ns,
            before_tree,
            after: Checkpoint { state, tree },
            refs,
        };
        self.perform(draft, act.dry_run)
    }

    pub fn merge(
        &mut self,
        source: &str,
        message: Option<&str>,
        act: Act<'_>,
    ) -> Result<IntegrationReport, WorkspaceError> {
        self.require_idle()?;
        let origin = self.origin()?;
        let ours = origin.head;
        let theirs = self.resolve_revision(source)?;
        let message = message
            .map(str::to_owned)
            .unwrap_or_else(|| format!("merge {source} into {}", self.state().active_branch));
        self.join("merge", ours, theirs, message, origin, act)
    }

    pub(crate) fn join(
        &mut self,
        command: &str,
        ours: ObjectId,
        theirs: ObjectId,
        message: String,
        origin: Origin,
        act: Act<'_>,
    ) -> Result<IntegrationReport, WorkspaceError> {
        let before_tree = Some(self.known_tree(origin.head)?);
        if self.derivation().is_ancestor(&theirs, &ours)? {
            return Ok(IntegrationReport::done(
                IntegrationResult::AlreadyUpToDate,
                Some(ours),
            ));
        }
        if self.derivation().is_ancestor(&ours, &theirs)? {
            self.finish_at(command, theirs, &origin, before_tree, Vec::new(), act)?;
            return Ok(IntegrationReport::done(
                IntegrationResult::FastForwarded,
                Some(theirs),
            ));
        }
        match ThreeWayMerger::merge_changesets(self.derivation(), &ours, &theirs)? {
            MergeOutcome::Clean {
                lca,
                mutations_from_ours,
            } => {
                let changeset = self.build_change(NewChange {
                    parents: vec![ours, theirs],
                    message: &message,
                    timestamp_ns: act.timestamp_ns,
                    mutations: mutations_from_ours,
                    signer: act.signer,
                    helpers: &[],
                })?;
                let merged = self.save_change(&changeset, None)?;
                self.finish_at(command, merged, &origin, before_tree, Vec::new(), act)?;
                Ok(IntegrationReport {
                    merge_base: lca,
                    ..IntegrationReport::done(IntegrationResult::Completed, Some(merged))
                })
            }
            MergeOutcome::Conflicted {
                lca,
                conflicts,
                entries,
                clean_mutations_from_ours,
            } => {
                let conflicts = seen_from(command, conflicts);
                let halt = Halt {
                    command: command.to_string(),
                    action: PendingAction::Merge { theirs },
                    message,
                    base: ours,
                    conflicts: conflicts.clone(),
                    entries,
                    clean: clean_mutations_from_ours,
                };
                self.halt(halt, &origin, before_tree, act)?;
                Ok(IntegrationReport {
                    merge_base: lca,
                    conflicts,
                    ..IntegrationReport::done(IntegrationResult::Conflicted, Some(ours))
                })
            }
        }
    }

    pub fn own_stack(
        &self,
        head: &ObjectId,
        onto: &ObjectId,
    ) -> Result<Vec<ObjectId>, WorkspaceError> {
        let mut stack = Vec::new();
        let mut current = *head;
        while !self.derivation().is_ancestor(&current, onto)? {
            stack.push(current);
            match self.cas().get_changeset(&current)?.parents.first() {
                Some(parent) => current = *parent,
                None => break,
            }
        }
        stack.reverse();
        Ok(stack)
    }

    pub fn rebase(
        &mut self,
        onto: &str,
        act: Act<'_>,
    ) -> Result<IntegrationReport, WorkspaceError> {
        self.require_idle()?;
        let origin = self.origin()?;
        let onto = self.resolve_revision(onto)?;
        let before_tree = Some(self.known_tree(origin.head)?);
        if self.derivation().is_ancestor(&onto, &origin.head)? {
            return Ok(IntegrationReport::done(
                IntegrationResult::AlreadyUpToDate,
                Some(origin.head),
            ));
        }
        let stack = self.own_stack(&origin.head, &onto)?;
        if stack.is_empty() {
            self.finish_at("rebase", onto, &origin, before_tree, Vec::new(), act)?;
            return Ok(IntegrationReport::done(
                IntegrationResult::FastForwarded,
                Some(onto),
            ));
        }
        self.replay(
            Replay {
                command: "rebase",
                stack,
                onto,
                origin,
                before_tree,
            },
            act,
        )
    }

    pub fn cherry_pick(
        &mut self,
        revisions: &[&str],
        act: Act<'_>,
    ) -> Result<IntegrationReport, WorkspaceError> {
        self.require_idle()?;
        let origin = self.origin()?;
        let stack = revisions
            .iter()
            .map(|rev| self.resolve_revision(rev))
            .collect::<Result<Vec<_>, _>>()?;
        let before_tree = Some(self.known_tree(origin.head)?);
        self.replay(
            Replay {
                command: "cherry-pick",
                stack,
                onto: origin.head,
                origin,
                before_tree,
            },
            act,
        )
    }

    pub(crate) fn replay(
        &mut self,
        replay: Replay<'_>,
        act: Act<'_>,
    ) -> Result<IntegrationReport, WorkspaceError> {
        let outcome = rebase_changeset_stack(
            self.derivation(),
            &replay.stack,
            &replay.onto,
            act.signer,
            act.timestamp_ns,
        )?;
        match outcome {
            RebaseStackOutcome::Rebased { mapping, new_tip } => {
                self.finish_at(
                    replay.command,
                    new_tip,
                    &replay.origin,
                    replay.before_tree,
                    Vec::new(),
                    act,
                )?;
                Ok(IntegrationReport {
                    mapping,
                    ..IntegrationReport::done(IntegrationResult::Completed, Some(new_tip))
                })
            }
            RebaseStackOutcome::HaltedOnConflict {
                failed_changeset,
                completed_mapping,
                conflicts,
                entries,
                clean_mutations,
            } => {
                let conflicts = seen_from(replay.command, conflicts);
                let base = completed_mapping
                    .last()
                    .map_or(replay.onto, |(_, rebased)| *rebased);
                let remaining = replay
                    .stack
                    .iter()
                    .skip_while(|id| **id != failed_changeset)
                    .skip(1)
                    .copied()
                    .collect();
                let halt = Halt {
                    command: replay.command.to_string(),
                    action: PendingAction::Replay {
                        original: failed_changeset,
                        remaining,
                    },
                    message: self.cas().get_changeset(&failed_changeset)?.message,
                    base,
                    conflicts: conflicts.clone(),
                    entries,
                    clean: clean_mutations,
                };
                self.halt(halt, &replay.origin, replay.before_tree, act)?;
                Ok(IntegrationReport {
                    mapping: completed_mapping,
                    conflicts,
                    ..IntegrationReport::done(IntegrationResult::Conflicted, Some(base))
                })
            }
        }
    }

    pub fn revert(
        &mut self,
        revision: &str,
        act: Act<'_>,
    ) -> Result<IntegrationReport, WorkspaceError> {
        self.require_idle()?;
        let origin = self.origin()?;
        let target = self.resolve_revision(revision)?;
        let reverted = self.cas().get_changeset(&target)?;
        let ours_tree = self.known_tree(origin.head)?;
        self.known_tree(target)?;
        let message = format!(
            "revert \"{}\"\n\nThis undoes changeset {target}.",
            subject(&reverted.message)
        );
        match ThreeWayMerger::revert_changeset(self.derivation(), &origin.head, &target)? {
            MergeOutcome::Clean {
                mutations_from_ours,
                ..
            } => {
                if mutations_from_ours.is_empty() {
                    return Ok(IntegrationReport::done(
                        IntegrationResult::AlreadyUpToDate,
                        Some(origin.head),
                    ));
                }
                let changeset = self.build_change(NewChange {
                    parents: vec![origin.head],
                    message: &message,
                    timestamp_ns: act.timestamp_ns,
                    mutations: mutations_from_ours,
                    signer: act.signer,
                    helpers: &[],
                })?;
                let id = self.save_change(&changeset, None)?;
                self.finish_at("revert", id, &origin, Some(ours_tree), Vec::new(), act)?;
                Ok(IntegrationReport::done(IntegrationResult::Completed, Some(id)))
            }
            MergeOutcome::Conflicted {
                conflicts,
                entries,
                clean_mutations_from_ours,
                ..
            } => {
                let halt = Halt {
                    command: "revert".to_string(),
                    action: PendingAction::Commit,
                    message,
                    base: origin.head,
                    conflicts: conflicts.clone(),
                    entries,
                    clean: clean_mutations_from_ours,
                };
                self.halt(halt, &origin, Some(ours_tree), act)?;
                Ok(IntegrationReport {
                    conflicts,
                    ..IntegrationReport::done(IntegrationResult::Conflicted, Some(origin.head))
                })
            }
        }
    }

    pub fn unstash(
        &mut self,
        name: Option<&str>,
        act: Act<'_>,
    ) -> Result<IntegrationReport, WorkspaceError> {
        self.require_idle()?;
        let origin = self.origin()?;
        let (stash_ref, stash) = self.find_stash(name)?;
        let changeset = self.cas().get_changeset(&stash)?;
        let base = self.tree_of(changeset.parents.first().copied())?;
        let ours_tree = self.known_tree(origin.head)?;
        let stash_tree = self.known_tree(stash)?;
        match self.merge_tree(base, ours_tree, stash_tree)? {
            MergeOutcome::Clean {
                mutations_from_ours,
                ..
            } => {
                let mut stager = TreeStager::new(self.cas());
                let tree = stager.apply(Some(ours_tree), &mutations_from_ours)?;
                self.cas().put_batch(&stager.take_pending())?;
                let draft = OperationDraft {
                    command: "stash apply".to_string(),
                    timestamp_ns: act.timestamp_ns,
                    before_tree: Some(ours_tree),
                    after: Checkpoint {
                        state: self.state().clone(),
                        tree: Some(tree),
                    },
                    refs: vec![RefEdit {
                        name: stash_ref,
                        from: Some(stash),
                        to: None,
                    }],
                };
                self.perform(draft, act.dry_run)?;
                Ok(IntegrationReport::done(
                    IntegrationResult::Completed,
                    Some(origin.head),
                ))
            }
            MergeOutcome::Conflicted {
                conflicts,
                entries,
                clean_mutations_from_ours,
                ..
            } => {
                let halt = Halt {
                    command: "stash apply".to_string(),
                    action: PendingAction::Unstash { stash_ref },
                    message: changeset.message,
                    base: origin.head,
                    conflicts: conflicts.clone(),
                    entries,
                    clean: clean_mutations_from_ours,
                };
                self.halt(halt, &origin, Some(ours_tree), act)?;
                Ok(IntegrationReport {
                    conflicts,
                    ..IntegrationReport::done(IntegrationResult::Conflicted, Some(origin.head))
                })
            }
        }
    }

    fn require_pending(&self) -> Result<Pending, WorkspaceError> {
        self.state()
            .pending
            .clone()
            .ok_or(WorkspaceError::NoOperationInProgress)
    }

    pub fn resolve(
        &mut self,
        path: &RepoPath,
        resolution: Resolution,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<Vec<RepoPath>, WorkspaceError> {
        let mut pending = self.require_pending()?;
        let Some(conflict) = pending.conflicts.iter().find(|c| c.path() == path).cloned() else {
            return Err(WorkspaceError::PathNotFound(path.clone()));
        };
        let entries = pending.entries.clone();
        pending.unresolved.remove(path);
        let swapped = brings_in_mine(&pending.command);
        let left: Vec<RepoPath> = pending.unresolved.iter().cloned().collect();
        let state = WorkspaceState {
            pending: Some(pending),
            ..self.state().clone()
        };
        let takes_ours = match resolution {
            Resolution::Mine => !swapped,
            Resolution::Theirs => swapped,
            Resolution::Working => {
                let full = self.root().join(path.as_str());
                if full.is_file() {
                    let bytes = read_content(&full, oaktree_core::FileMode::Regular).at(&full)?;
                    if has_conflict_markers(&bytes) {
                        return Err(WorkspaceError::StillConflicted(path.clone()));
                    }
                }
                self.perform(
                    OperationDraft {
                        command: format!("resolve {path}"),
                        timestamp_ns,
                        before_tree: None,
                        after: Checkpoint { state, tree: None },
                        refs: Vec::new(),
                    },
                    dry_run,
                )?;
                return Ok(left);
            }
        };
        let is_whole_place = matches!(conflict, PathConflict::FileDirectoryCollision { .. });
        let chosen: BTreeMap<RepoPath, Option<FileEntry>> = entries
            .into_iter()
            .filter(|entry| {
                entry.path == *path || (is_whole_place && entry.path.matches_prefix(path))
            })
            .map(|entry| (entry.path, if takes_ours { entry.ours } else { entry.theirs }))
            .collect();
        self.restore_entries(
            &format!("resolve {path}"),
            &chosen,
            state,
            timestamp_ns,
            dry_run,
        )?;
        Ok(left)
    }

    pub fn continue_operation(
        &mut self,
        message: Option<&str>,
        act: Act<'_>,
    ) -> Result<IntegrationReport, WorkspaceError> {
        let pending = self.require_pending()?;
        if !pending.unresolved.is_empty() {
            return Err(WorkspaceError::Unresolved(
                pending.unresolved.into_iter().collect(),
            ));
        }
        let origin = Origin {
            head: pending.origin_head,
            detached: pending.origin_detached,
        };
        let head = self.require_head()?;
        let snapshot = self.snapshot(!act.dry_run)?;
        if act.dry_run {
            return Ok(IntegrationReport::done(IntegrationResult::Completed, None));
        }
        let message = message.unwrap_or(&pending.message);
        let command = pending.command.as_str();
        let parents = match &pending.action {
            PendingAction::Unstash { stash_ref } => {
                let from = self.get_ref(stash_ref)?;
                self.execute(OperationDraft {
                    command: "stash apply --continue".to_string(),
                    timestamp_ns: act.timestamp_ns,
                    before_tree: None,
                    after: Checkpoint {
                        state: WorkspaceState {
                            pending: None,
                            ..self.state().clone()
                        },
                        tree: None,
                    },
                    refs: vec![RefEdit {
                        name: stash_ref.clone(),
                        from,
                        to: None,
                    }],
                })?;
                return Ok(IntegrationReport::done(
                    IntegrationResult::Completed,
                    Some(head),
                ));
            }
            PendingAction::Merge { theirs } => vec![head, *theirs],
            PendingAction::Commit | PendingAction::Replay { .. } => vec![head],
        };
        let is_merge = parents.len() > 1;
        let tip = if snapshot.mutations.is_empty() && !is_merge {
            head
        } else {
            let changeset = self.build_change(NewChange {
                parents,
                message,
                timestamp_ns: act.timestamp_ns,
                mutations: snapshot.mutations,
                signer: act.signer,
                helpers: &[],
            })?;
            self.save_change(&changeset, snapshot.tree)?
        };
        match pending.action {
            PendingAction::Replay {
                original,
                remaining,
            } if !remaining.is_empty() => {
                let mut report = self.replay(
                    Replay {
                        command,
                        stack: remaining,
                        onto: tip,
                        origin,
                        before_tree: snapshot.tree,
                    },
                    act,
                )?;
                report.mapping.insert(0, (original, tip));
                Ok(report)
            }
            _ => {
                self.finish_at(command, tip, &origin, snapshot.tree, Vec::new(), act)?;
                Ok(IntegrationReport::done(IntegrationResult::Completed, Some(tip)))
            }
        }
    }

    pub fn abort_operation(
        &mut self,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<ObjectId, WorkspaceError> {
        let pending = self.require_pending()?;
        let head_tree = self.tree_of(self.current_head()?)?;
        let mut working = self.working_changes()?.changed;
        working.retain(|path, _| pending.touched.contains(path));
        let before_tree = self.store_changes(head_tree, &working, true)?.tree;
        let state = WorkspaceState {
            detached_at: pending.origin_detached.then_some(pending.origin_head),
            pending: None,
            ..self.state().clone()
        };
        let draft = OperationDraft {
            command: format!("{} --abort", pending.command),
            timestamp_ns,
            before_tree,
            after: Checkpoint {
                state,
                tree: self.tree_of(Some(pending.origin_head))?,
            },
            refs: Vec::new(),
        };
        self.perform(draft, dry_run)?;
        Ok(pending.origin_head)
    }

    pub fn bisect_mark(
        &mut self,
        mark: BisectMark,
        revision: Option<&str>,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<Option<BisectStep>, WorkspaceError> {
        self.require_idle()?;
        let id = self.resolve_revision(revision.unwrap_or("HEAD"))?;
        let mut state = self.state().clone();
        let mut bisect = state.bisect.take().unwrap_or_else(|| BisectState {
            origin_branch: self.state().active_branch.clone(),
            origin_detached_at: self.state().detached_at,
            good: Vec::new(),
            bad: None,
            skipped: Vec::new(),
        });
        match mark {
            BisectMark::Good => bisect.good.push(id),
            BisectMark::Bad => bisect.bad = Some(id),
            BisectMark::Skip => bisect.skipped.push(id),
        }
        let step = match (&bisect.bad, bisect.good.is_empty()) {
            (Some(bad), false) => Some(bisect_step(
                self.derivation(),
                &bisect.good,
                bad,
                &bisect.skipped,
            )?),
            _ => None,
        };
        state.bisect = Some(bisect);
        let head = self.current_head()?;
        let destination = match &step {
            Some(BisectStep::Test { changeset, .. } | BisectStep::Found(changeset)) => {
                state.detached_at = Some(*changeset);
                Some(*changeset)
            }
            _ => head,
        };
        let draft = OperationDraft {
            command: "bisect".to_string(),
            timestamp_ns,
            before_tree: self.tree_of(head)?,
            after: Checkpoint {
                state,
                tree: self.tree_of(destination)?,
            },
            refs: Vec::new(),
        };
        self.perform(draft, dry_run)?;
        Ok(step)
    }

    pub fn bisect_reset(
        &mut self,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<Option<ObjectId>, WorkspaceError> {
        self.require_idle()?;
        let mut state = self.state().clone();
        let bisect = state
            .bisect
            .take()
            .ok_or(WorkspaceError::NoOperationInProgress)?;
        state.active_branch = bisect.origin_branch;
        state.detached_at = bisect.origin_detached_at;
        let destination = match state.detached_at {
            Some(id) => Some(id),
            None => self.get_ref(&state.active_branch)?,
        };
        let draft = OperationDraft {
            command: "bisect reset".to_string(),
            timestamp_ns,
            before_tree: self.tree_of(self.current_head()?)?,
            after: Checkpoint {
                state,
                tree: self.tree_of(destination)?,
            },
            refs: Vec::new(),
        };
        self.perform(draft, dry_run)?;
        Ok(destination)
    }
}
