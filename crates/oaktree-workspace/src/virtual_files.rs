use crate::state::{Checkpoint, HydrationMode, RefEdit, WorkspaceConfig, WorkspaceState};
use crate::transition::{Change, stage};
use crate::workspace::{WorkingChanges, Workspace};
use crate::worktree::{DirCache, OnDisk, Tracked, WorkingTree, now_ns};
use crate::{IoContext, WorkspaceError};
use oaktree_core::{ChunkerParams, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_derive::{DirEntry, FileEntry, TreeDiffChange, TreeManifestEngine, TreeStager, View};
use oaktree_mount::{Becomes, FileStamp, Looked, Point, Set, Step, own_files};
use oaktree_storage::{SYNC_EACH_BELOW, sync_all_within};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Path, PathBuf};

const VIEW: &str = "view";
const MOST_UNLANDED: usize = 10_000;
const TOGETHER: usize = 1024;

pub struct VirtualFiles {
    dir: PathBuf,
}

struct Side<'a> {
    stager: &'a TreeStager<'a>,
    tree: Option<ObjectId>,
    view: View<'a>,
}

impl Side<'_> {
    fn entry(&self, path: &RepoPath) -> Result<Option<DirEntry>, WorkspaceError> {
        if self.view.is_hidden(path) {
            return Ok(None);
        }
        Ok(self.stager.entry_at(self.tree.as_ref(), path.as_str())?)
    }

    fn file(&self, path: &RepoPath) -> Result<Option<FileEntry>, WorkspaceError> {
        Ok(match self.entry(path)? {
            Some(DirEntry::File(file)) => Some(file),
            _ => None,
        })
    }

    fn files_from(&self, place: &RepoPath) -> Result<BTreeMap<RepoPath, FileEntry>, WorkspaceError> {
        let Some(tree) = &self.tree else {
            return Ok(BTreeMap::new());
        };
        let view = View {
            cones: std::slice::from_ref(place),
            ..self.view
        };
        Ok(TreeManifestEngine::enumerate(self.stager.cas(), tree, &view)?)
    }
}

#[derive(Default)]
struct Plan {
    sets: Vec<Set>,
    stage: Vec<(RepoPath, FileEntry)>,
    blocked: BTreeSet<RepoPath>,
}

struct Planner<'a> {
    own: PathBuf,
    cache: &'a DirCache,
    params: ChunkerParams,
    before: Side<'a>,
    after: Side<'a>,
    below_now: Side<'a>,
    below: Side<'a>,
    gone: &'a [RepoPath],
    seen: BTreeSet<RepoPath>,
    covered: BTreeSet<RepoPath>,
    plan: Plan,
}

pub struct Move {
    point: Option<Point>,
    hidden: Vec<RepoPath>,
    plan: Plan,
}

fn is_under(path: &RepoPath, gone: &[RepoPath]) -> bool {
    gone.iter().any(|gone| path.matches_prefix(gone))
}

impl Planner<'_> {
    fn can_be_below(&self, path: &RepoPath, wanted: &FileEntry) -> Result<bool, WorkspaceError> {
        let above_is_gone =
            self.gone.iter().any(|gone| gone != path && path.matches_prefix(gone));
        Ok(!above_is_gone && self.below.file(path)? == Some(*wanted))
    }

    fn put(
        &mut self,
        path: &RepoPath,
        to: Option<FileEntry>,
        expected: Option<FileStamp>,
    ) -> Result<(), WorkspaceError> {
        let becomes = match to {
            None => Becomes::Nothing,
            Some(file) if self.can_be_below(path, &file)? => Becomes::AsBelow,
            Some(file) => {
                self.plan.stage.push((path.clone(), file));
                Becomes::Moved(PathBuf::from((self.plan.stage.len() - 1).to_string()))
            }
        };
        self.plan.sets.push(Set {
            path: path.clone(),
            becomes,
            expected,
        });
        Ok(())
    }

    fn decide(&mut self, path: RepoPath) -> Result<(), WorkspaceError> {
        let (from, to) = (self.before.file(&path)?, self.after.file(&path)?);
        let in_the_way = to.is_none() && self.something_lands_below(&path)?;
        match self.cache.observe(&self.own, &path, self.params)? {
            OnDisk::File { entry, stamp, .. } => {
                if Some(entry) == to {
                    if self.can_be_below(&path, &entry)? {
                        self.plan.sets.push(Set {
                            path: path.clone(),
                            becomes: Becomes::SameBelow,
                            expected: Some(stamp),
                        });
                    }
                } else if (from != to || in_the_way) && Some(entry) != from {
                    self.plan.blocked.insert(path.clone());
                } else if from != to {
                    self.put(&path, to, Some(stamp))?;
                }
            }
            OnDisk::Unsupported if from != to || in_the_way => {
                self.plan.blocked.insert(path.clone());
            }
            _ => {}
        }
        let leaves = self.plan.sets.last().is_some_and(|set| {
            set.path == path && set.becomes == Becomes::Nothing
        });
        if !leaves {
            self.covered.insert(path.clone());
        }
        self.seen.insert(path);
        Ok(())
    }

    fn something_lands_below(&self, path: &RepoPath) -> Result<bool, WorkspaceError> {
        let after = self.after.entry(path)?;
        if after.is_none() || after == self.before.entry(path)? {
            return Ok(false);
        }
        let view = View {
            cones: std::slice::from_ref(path),
            ..self.after.view
        };
        let differ = TreeManifestEngine::diff_view(
            self.after.stager,
            self.before.tree.as_ref(),
            self.after.tree.as_ref(),
            &view,
        )?;
        Ok(differ.values().any(|change| !matches!(change, TreeDiffChange::Deleted(_))))
    }

    fn free_directory(&mut self, directory: &RepoPath) -> Result<(), WorkspaceError> {
        for (path, is_directory) in self.children(Some(directory))? {
            if is_directory {
                self.free_directory(&path)?;
            } else if self.before.file(&path)?.is_none() {
                self.plan.blocked.insert(path.clone());
                self.seen.insert(path);
            } else {
                self.decide(path)?;
            }
        }
        Ok(())
    }

    fn children(&self, of: Option<&RepoPath>) -> Result<Vec<(RepoPath, bool)>, WorkspaceError> {
        let directory = of.map_or_else(|| self.own.clone(), |path| self.own.join(path.as_str()));
        let mut found = Vec::new();
        for child in fs::read_dir(&directory).at(&directory)? {
            let child = child.at(&directory)?;
            let kind = child.file_type().at(&child.path())?;
            let name = child.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = match of {
                Some(of) => of.join(name),
                None => RepoPath::new(name),
            };
            found.extend(path.ok().map(|path| (path, kind.is_dir())));
        }
        Ok(found)
    }

    fn walk(&mut self, directory: Option<&RepoPath>) -> Result<(), WorkspaceError> {
        for (path, is_directory) in self.children(directory)? {
            if !is_directory {
                self.decide(path)?;
                continue;
            }
            match (self.before.entry(&path)?, self.after.entry(&path)?) {
                (None, None) => {}
                (Some(DirEntry::File(old)), Some(DirEntry::File(new))) if old == new => {
                    self.walk(Some(&path))?;
                    self.seen.insert(path);
                }
                (_, Some(DirEntry::File(file))) => {
                    self.free_directory(&path)?;
                    self.put(&path, Some(file), None)?;
                    self.seen.insert(path);
                }
                _ => self.walk(Some(&path))?,
            }
        }
        Ok(())
    }

    fn look_under_gone(&mut self) -> Result<(), WorkspaceError> {
        for gone in self.gone {
            let mut from = self.before.files_from(gone)?;
            for (path, to) in self.after.files_from(gone)? {
                let from = from.remove(&path);
                if !self.seen.insert(path.clone()) || from == Some(to) {
                    continue;
                }
                match from {
                    None => self.put(&path, Some(to), None)?,
                    Some(_) => drop(self.plan.blocked.insert(path)),
                }
            }
            self.seen.extend(from.into_keys());
        }
        Ok(())
    }

    fn unseen(&self, from: &Side<'_>, to: &Side<'_>) -> Result<Vec<RepoPath>, WorkspaceError> {
        let differ = TreeManifestEngine::diff_view(
            to.stager,
            from.tree.as_ref(),
            to.tree.as_ref(),
            &to.view,
        )?;
        let unseen = |path: &RepoPath| {
            !self.seen.contains(path)
                && !is_under(path, self.gone)
                && !std::iter::successors(path.parent(), RepoPath::parent)
                    .any(|above| self.covered.contains(&above))
                && FileStamp::at(&self.own.join(path.as_str())).is_none()
        };
        Ok(differ.into_keys().filter(unseen).collect())
    }

    fn look_at_edits_that_match_below(&mut self) -> Result<(), WorkspaceError> {
        for path in self.unseen(&self.before, &self.below_now)? {
            let (from, to) = (self.before.file(&path)?, self.after.file(&path)?);
            let now = self.below_now.file(&path)?;
            let wanted = match (from, to) {
                _ if from == to || now == to => now,
                (_, None) | (None, Some(_)) if now.is_none() => to,
                _ => {
                    self.plan.blocked.insert(path.clone());
                    now
                }
            };
            if self.below.file(&path)? != wanted {
                self.put(&path, wanted, None)?;
            }
            self.seen.insert(path);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Plan, WorkspaceError> {
        self.walk(None)?;
        self.look_under_gone()?;
        self.look_at_edits_that_match_below()?;
        for path in self.unseen(&self.below, &self.after)? {
            let to = self.after.file(&path)?;
            self.put(&path, to, None)?;
        }
        Ok(self.plan)
    }
}

impl VirtualFiles {
    pub fn find(oak_dir: &Path) -> Option<Self> {
        let dir = oak_dir.join(VIEW);
        dir.is_dir().then_some(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn mounted<T>(&self, answer: std::io::Result<T>) -> Result<T, WorkspaceError> {
        answer.map_err(|source| match source.kind() {
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => WorkspaceError::NotMounted,
            _ => WorkspaceError::Io {
                path: self.dir.display().to_string(),
                source,
            },
        })
    }

    pub fn look(&self) -> Result<Looked, WorkspaceError> {
        self.mounted(oaktree_mount::look(&self.dir))
    }

    pub fn changes(
        &self,
        workspace: &Workspace,
        cache: &mut DirCache,
    ) -> Result<WorkingChanges, WorkspaceError> {
        let looked = self.look()?;
        sync_all_within(workspace.root())?;
        let head_tree = workspace.tree_of(workspace.current_head()?)?;
        let stager = TreeStager::new(workspace.cas());
        let side = |tree| Side {
            stager: &stager,
            tree,
            view: workspace.state().view(),
        };
        let head = side(head_tree);
        let tracked = Tracked::Tree {
            stager: &stager,
            tree: head_tree,
            view: workspace.state().view(),
        };
        let own = own_files(&self.dir);
        let params = workspace.cas().config().chunker;
        let WorkingTree {
            files,
            mut untrackable,
            nested,
        } = cache.scan(&own, workspace.root(), &tracked, params)?;
        let mut changed = BTreeMap::new();
        for (path, entry) in &files {
            if head.view.is_hidden(path) {
                untrackable.push(path.to_string());
                continue;
            }
            let from = head.file(path)?;
            if from != Some(*entry) {
                let to = Some(*entry);
                changed.insert(path.clone(), Change { from, to });
            }
        }
        for gone in &looked.gone {
            for (path, file) in head.files_from(gone)? {
                if !files.contains_key(&path) {
                    let from = Some(file);
                    changed.insert(path, Change { from, to: None });
                }
            }
        }
        let below = looked.below.map(|point| point.tree);
        let elsewhere =
            TreeManifestEngine::diff_view(&stager, head_tree.as_ref(), below.as_ref(), &head.view)?;
        for (path, change) in elsewhere {
            if files.contains_key(&path) || is_under(&path, &looked.gone) {
                continue;
            }
            let (from, to) = match change {
                TreeDiffChange::Added(new) => (None, Some(new)),
                TreeDiffChange::Deleted(old) => (Some(old), None),
                TreeDiffChange::Modified { old, new } => (Some(old), Some(new)),
            };
            changed.insert(path, Change { from, to });
        }
        Ok(WorkingChanges {
            changed,
            untrackable,
            nested,
        })
    }

    pub fn plan(
        &self,
        workspace: &Workspace,
        cache: &DirCache,
        (before, after): (&Checkpoint, &Checkpoint),
        refs: &[RefEdit],
    ) -> Result<Option<Move>, WorkspaceError> {
        let same_files = before.tree == after.tree && before.state.hidden == after.state.hidden;
        if same_files && refs.is_empty() {
            return Ok(None);
        }
        let looked = self.look()?;
        let point = match workspace.server_point(after, refs)? {
            Some(point) => point,
            None => looked.below,
        };
        if same_files && (point == looked.below || after.tree.is_none()) {
            return Ok(None);
        }
        sync_all_within(workspace.root())?;
        let stager = TreeStager::new(workspace.cas());
        let planner = Planner {
            own: own_files(&self.dir),
            cache,
            params: workspace.cas().config().chunker,
            before: Side {
                stager: &stager,
                tree: before.tree,
                view: before.state.view(),
            },
            after: Side {
                stager: &stager,
                tree: after.tree,
                view: after.state.view(),
            },
            below_now: Side {
                stager: &stager,
                tree: looked.below.map(|point| point.tree),
                view: before.state.view(),
            },
            below: Side {
                stager: &stager,
                tree: point.map(|point| point.tree),
                view: after.state.view(),
            },
            gone: &looked.gone,
            seen: BTreeSet::new(),
            covered: BTreeSet::new(),
            plan: Plan::default(),
        };
        Ok(Some(Move {
            point,
            hidden: after.state.hidden.clone(),
            plan: planner.finish()?,
        }))
    }

    pub fn apply(
        &self,
        workspace: &Workspace,
        wanted: Move,
        scratch: &Path,
        cache: &mut DirCache,
    ) -> Result<Vec<RepoPath>, WorkspaceError> {
        let Move { point, hidden, plan } = wanted;
        fs::create_dir_all(scratch).at(scratch)?;
        let sync_each = plan.stage.len() < SYNC_EACH_BELOW;
        for (at, part) in plan.stage.chunks(TOGETHER).enumerate() {
            let blobs: Vec<ObjectId> = part.iter().map(|(_, file)| file.blob_id).collect();
            workspace.cas().bring_blobs(&blobs)?;
            part.par_iter().enumerate().try_for_each(|(index, (path, file))| {
                let staged = scratch.join((at * TOGETHER + index).to_string());
                stage(workspace.cas(), (path, file), &staged, sync_each)
            })?;
        }
        if !sync_each {
            sync_all_within(scratch)?;
        }
        let drafts: Vec<Option<FileStamp>> = (0..plan.stage.len())
            .map(|index| FileStamp::at(&scratch.join(index.to_string())))
            .collect();
        let seen_ns = now_ns();
        let mut sets = plan.sets;
        for set in &mut sets {
            if let Becomes::Moved(staged) = &mut set.becomes {
                *staged = scratch.join(&*staged);
            }
        }
        let step = Step {
            below: point,
            hidden,
            sets,
        };
        let mut preserved = plan.blocked;
        preserved.extend(self.mounted(oaktree_mount::take_step(&self.dir, step))?);
        let own = own_files(&self.dir);
        for ((path, file), draft) in plan.stage.into_iter().zip(drafts) {
            if !preserved.contains(&path) {
                cache.record_placed(&path, &own.join(path.as_str()), draft, seen_ns, file.blob_id);
            }
        }
        Ok(preserved.into_iter().collect())
    }
}

impl Move {
    pub fn refuse_if_blocked(self) -> Result<Self, WorkspaceError> {
        if self.plan.blocked.is_empty() {
            Ok(self)
        } else {
            Err(WorkspaceError::LocalChanges(self.plan.blocked.into_iter().collect()))
        }
    }

    pub fn contents(&self) -> impl Iterator<Item = ObjectId> {
        self.plan.stage.iter().map(|(_, file)| file.blob_id)
    }
}

impl Workspace {
    fn server_point(
        &self,
        after: &Checkpoint,
        refs: &[RefEdit],
    ) -> Result<Option<Option<Point>>, WorkspaceError> {
        let moved = refs.iter().find(|edit| edit.name == after.state.active_branch);
        let mut head = match (after.state.detached_at, moved) {
            (Some(head), _) => Some(head),
            (None, Some(edit)) => edit.to,
            (None, None) => self.get_ref(&after.state.active_branch)?,
        };
        if head.is_none() {
            return Ok(Some(None));
        }
        for _ in 0..MOST_UNLANDED {
            let Some(change) = head else {
                break;
            };
            if self.is_published(&change)? {
                let tree = self.derivation().derive_tree_manifest(&change)?;
                return Ok(Some(Some(Point { change, tree })));
            }
            head = self.derivation().position(&change)?.parents.first().copied();
        }
        Ok(None)
    }

    pub fn create_virtual(
        root: &Path,
        config: &WorkspaceConfig,
        branch: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let name = root
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| WorkspaceError::NotFound(root.display().to_string()))?;
        let hidden = format!(".{name}.oak");
        let kept = root.with_file_name(&hidden);
        let taken = |path: &Path| WorkspaceError::AlreadyInitialized(path.display().to_string());
        if kept.exists() {
            return Err(taken(&kept));
        }
        oaktree_storage::make_dir(root).at(root)?;
        if fs::read_dir(root).at(root)?.next().is_some() {
            return Err(taken(root));
        }
        DirBuilder::new().mode(0o700).create(&kept).at(&kept)?;
        let view = kept.join(VIEW);
        let own = own_files(&view);
        fs::create_dir_all(&own).at(&own)?;
        let state = WorkspaceState::on_branch(branch, HydrationMode::Full);
        Self::write_basics(&kept, config, &state)?;
        for place in [own, root.to_path_buf()] {
            let link = place.join(".oak");
            symlink(Path::new("..").join(&hidden), &link).at(&link)?;
        }
        sync_all_within(&kept)?;
        Ok(kept)
    }
}
