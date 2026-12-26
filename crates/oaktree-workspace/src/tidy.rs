use crate::WorkspaceError;
use crate::state::{Checkpoint, PendingAction, WorkspaceState};
use crate::workspace::{Workspace, read_json, write_json};
use oaktree_core::ObjectKind;
use oaktree_crypto::ObjectId;
use oaktree_derive::{DerivationEngine, DirEntry, TreeManifestEngine};
use oaktree_storage::{Collected, DERIVED, derived_subject, parse_object_id};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::Duration;

const TIDIED_FILE: &str = "tidied.json";
const WORTH_TIDYING: u64 = 256 << 20;
const KEPT_AFTER_MAKING_NS: i64 = 30 * 24 * 3600 * 1_000_000_000;
const DELETE_AT_ONCE: usize = 1000;

#[derive(Default, Serialize, Deserialize)]
struct Tidied {
    left_bytes: u64,
}

struct Wanted<'a> {
    engine: &'a DerivationEngine,
    found: HashSet<ObjectId>,
}

impl Wanted<'_> {
    fn is_news(&mut self, id: ObjectId) -> bool {
        self.found.insert(id) && self.engine.cas().contains(&id)
    }

    fn blob(&mut self, id: ObjectId) -> Result<(), WorkspaceError> {
        if self.is_news(id) {
            self.found.extend(self.engine.cas().blob_descriptor(&id)?.chunk_ids());
        }
        Ok(())
    }

    fn tree(&mut self, id: ObjectId) -> Result<(), WorkspaceError> {
        let mut waiting = vec![id];
        while let Some(id) = waiting.pop() {
            if !self.is_news(id) {
                continue;
            }
            for entry in TreeManifestEngine::load_dir(self.engine.cas(), &id)?.entries.into_values() {
                match entry {
                    DirEntry::File(file) => self.blob(file.blob_id)?,
                    DirEntry::Subdir { tree_id } => waiting.push(tree_id),
                }
            }
        }
        Ok(())
    }

    fn history(&mut self, tip: ObjectId) -> Result<(), WorkspaceError> {
        let mut waiting = vec![tip];
        while let Some(id) = waiting.pop() {
            if !self.found.insert(id) {
                continue;
            }
            if let Some(tree) = self.engine.known_tree(&id)? {
                self.tree(tree)?;
            }
            if self.engine.cas().contains(&id) {
                let change = self.engine.cas().get_changeset(&id)?;
                for (blob, _, _) in change.mutations.values().filter_map(|one| one.file_entry()) {
                    self.blob(blob)?;
                }
                waiting.extend(change.parents);
            } else {
                waiting.extend(self.engine.position(&id)?.parents);
            }
        }
        Ok(())
    }

    fn state(&mut self, state: &WorkspaceState) -> Result<(), WorkspaceError> {
        let mut tips: Vec<ObjectId> = state.detached_at.into_iter().collect();
        if let Some(pending) = &state.pending {
            tips.push(pending.origin_head);
            match &pending.action {
                PendingAction::Merge { theirs } => tips.push(*theirs),
                PendingAction::Replay { original, remaining } => {
                    tips.push(*original);
                    tips.extend(remaining);
                }
                PendingAction::Commit | PendingAction::Unstash { .. } => {}
            }
            for entry in &pending.entries {
                for side in [&entry.base, &entry.ours, &entry.theirs].into_iter().flatten() {
                    self.blob(side.blob_id)?;
                }
            }
        }
        if let Some(bisect) = &state.bisect {
            tips.extend(bisect.origin_detached_at.iter().chain(&bisect.bad));
            tips.extend(bisect.good.iter().chain(&bisect.skipped));
        }
        tips.into_iter().try_for_each(|tip| self.history(tip))
    }

    fn checkpoint(&mut self, held: &Checkpoint) -> Result<(), WorkspaceError> {
        held.tree.map_or(Ok(()), |tree| self.tree(tree))?;
        self.state(&held.state)
    }
}

impl Workspace {
    fn wanted(&self, now_ns: i64) -> Result<HashSet<ObjectId>, WorkspaceError> {
        let mut wanted = Wanted {
            engine: self.derivation(),
            found: HashSet::new(),
        };
        wanted.state(self.state())?;
        for (_, tip) in self.list_refs("")? {
            wanted.history(tip)?;
        }
        for operation in self.operations()?.operations {
            wanted.checkpoint(&operation.before)?;
            wanted.checkpoint(&operation.after)?;
            for tip in operation.refs.iter().flat_map(|edit| edit.from.iter().chain(&edit.to)) {
                wanted.history(*tip)?;
            }
        }
        for id in self.cas().ids_of(ObjectKind::Changeset) {
            if !wanted.found.contains(&id) {
                let made = self.cas().get_changeset(&id)?.timestamp_ns;
                if now_ns.saturating_sub(made) < KEPT_AFTER_MAKING_NS {
                    wanted.history(id)?;
                }
            }
        }
        Ok(wanted.found)
    }

    pub fn tidy(&mut self, now_ns: i64) -> Result<Collected, WorkspaceError> {
        let mut wanted = self.wanted(now_ns)?;
        let mut over = Vec::new();
        let mut derived = Vec::new();
        self.catalog().visit(&format!("{DERIVED}\0"), |key, value| {
            if wanted.contains(&derived_subject(key)?) {
                derived.push(parse_object_id(value)?);
            } else {
                over.push(key.to_string());
            }
            Ok::<_, WorkspaceError>(())
        })?;
        wanted.extend(derived);
        let mut unwanted: HashSet<ObjectId> = self.cas().ids().into_iter().collect();
        unwanted.retain(|id| !wanted.contains(id));
        let mut collected = Collected::default();
        if !unwanted.is_empty() {
            for part in over.chunks(DELETE_AT_ONCE) {
                self.catalog().transact(|tx| {
                    part.iter().for_each(|key| tx.write_raw(key.clone(), None));
                    Ok::<_, WorkspaceError>(())
                })?;
            }
            self.cas().seal()?;
            collected = self.cas().collect(&unwanted, Duration::ZERO)?;
        }
        let left_bytes = self.cas().total_stored_bytes();
        write_json(&self.kept_file(TIDIED_FILE), &Tidied { left_bytes })?;
        Ok(collected)
    }

    pub fn tidy_when_due(&mut self, now_ns: i64) -> Result<(), WorkspaceError> {
        let last: Tidied = read_json(&self.kept_file(TIDIED_FILE))?.unwrap_or_default();
        let due_at = WORTH_TIDYING.max(last.left_bytes.saturating_add(last.left_bytes / 2));
        if self.cas().total_stored_bytes() >= due_at {
            self.tidy(now_ns)?;
        }
        Ok(())
    }
}
