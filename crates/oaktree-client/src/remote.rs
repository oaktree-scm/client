use crate::{Client, ClientError, Options};
use oaktree_core::RepoPath;
use oaktree_crypto::ObjectId;
use oaktree_derive::{DirEntry, DirectoryNode};
use oaktree_platform::PlatformError;
use oaktree_platform::history::History;
use oaktree_protocol::{FetchRequest, LARGEST_FETCH, WantedObject};
use oaktree_storage::{ObjectKind, ObjectSource, Past, RawCasWireFrame, SegmentCas, StorageError};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use tokio::runtime::Handle;

const ASK_ABOUT: usize = 64;

#[derive(Debug, Clone)]
struct Place {
    change: ObjectId,
    path: Option<RepoPath>,
}

#[derive(Default)]
struct Map {
    hidden: Vec<RepoPath>,
    roots: Vec<(ObjectId, ObjectId)>,
    places: HashMap<ObjectId, Place>,
}

pub struct Remote {
    client: Arc<Client>,
    runtime: Handle,
    org: String,
    repo: String,
    store: OnceLock<Weak<SegmentCas>>,
    map: Mutex<Map>,
}

impl From<ClientError> for StorageError {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::Platform(PlatformError::Storage(inner)) => inner,
            other => Self::Unavailable(other.to_string()),
        }
    }
}

impl Remote {
    pub fn new(client: impl Into<Arc<Client>>, runtime: Handle, org: &str, repo: &str) -> Self {
        Self {
            client: client.into(),
            runtime,
            org: org.to_string(),
            repo: repo.to_string(),
            store: OnceLock::new(),
            map: Mutex::new(Map::default()),
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn org(&self) -> &str {
        &self.org
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub fn serve(self: &Arc<Self>, cas: &Arc<SegmentCas>) {
        if self.store.set(Arc::downgrade(cas)).is_ok() {
            cas.upstream().install(Arc::clone(self) as Arc<dyn ObjectSource>);
        }
    }

    pub fn wait<T>(
        &self,
        work: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, ClientError> {
        self.runtime.block_on(work)
    }

    pub fn ask<T: DeserializeOwned>(&self, name: &str, input: Value) -> Result<T, ClientError> {
        self.try_out(name, input, false)
    }

    pub fn try_out<T: DeserializeOwned>(
        &self,
        name: &str,
        mut input: Value,
        dry_run: bool,
    ) -> Result<T, ClientError> {
        if let Some(fields) = input.as_object_mut() {
            fields.insert("org".to_string(), json!(self.org));
            fields.insert("repo".to_string(), json!(self.repo));
        }
        let answer = self.wait(self.client.call(name, input, &Options { dry_run }))?;
        Ok(serde_json::from_value(answer)?)
    }

    pub fn history(
        &self,
        revision: &str,
        have: &[ObjectId],
        limit: usize,
    ) -> Result<Option<History>, ClientError> {
        let mut parts = have.chunks(ASK_ABOUT);
        let ask = |have: &[ObjectId], limit: usize| -> Result<Option<History>, ClientError> {
            let input = json!({ "revision": revision, "have": have, "limit": limit });
            match self.ask::<History>("change.history", input) {
                Ok(history) => Ok(Some(history)),
                Err(error) if error.status() == Some(404) => Ok(None),
                Err(error) => Err(error),
            }
        };
        let Some(mut history) = ask(parts.next().unwrap_or_default(), limit)? else {
            return Ok(None);
        };
        for part in parts {
            let more = ask(part, 1)?;
            history.landed.extend(more.into_iter().flat_map(|more| more.landed));
        }
        self.note_tree(history.head, history.tree, &history.hidden);
        Ok(Some(history))
    }

    pub fn note_tree(&self, change: ObjectId, tree: ObjectId, hidden: &[RepoPath]) {
        let mut map = self.map();
        map.hidden = hidden.to_vec();
        if !hidden.is_empty() && !map.roots.contains(&(change, tree)) {
            map.roots.push((change, tree));
            map.places.insert(tree, Place { change, path: None });
        }
    }

    pub fn missing(&self, ids: &[ObjectId]) -> Result<Vec<ObjectId>, ClientError> {
        self.wait(self.client.missing_objects(&self.org, &self.repo, ids))
    }

    pub fn upload(
        &self,
        frames: impl IntoIterator<Item = Result<RawCasWireFrame, ClientError>>,
    ) -> Result<u64, ClientError> {
        self.wait(self.client.upload_objects(&self.org, &self.repo, frames))
    }

    fn map(&self) -> MutexGuard<'_, Map> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn requests(&self, wanted: &[ObjectId]) -> Result<Vec<FetchRequest>, StorageError> {
        let mut by_change: BTreeMap<Option<ObjectId>, Vec<WantedObject>> = BTreeMap::new();
        let mut map = self.map();
        if !map.hidden.is_empty()
            && wanted.iter().any(|id| !map.places.contains_key(id))
            && let Some(cas) = self.store.get().and_then(Weak::upgrade)
        {
            map.look_through_trees(&cas)?;
        }
        for id in wanted {
            let place = map.places.get(id);
            by_change
                .entry(place.map(|place| place.change))
                .or_default()
                .push(WantedObject {
                    id: *id,
                    path: place.and_then(|place| place.path.clone()),
                });
        }
        Ok(by_change
            .into_iter()
            .flat_map(|(change, mut objects)| {
                let mut requests = Vec::new();
                while !objects.is_empty() {
                    let rest = objects.split_off(objects.len().min(LARGEST_FETCH));
                    requests.push(FetchRequest {
                        change,
                        objects: std::mem::replace(&mut objects, rest),
                        with_contents: true,
                        held: Vec::new(),
                    });
                }
                requests
            })
            .collect())
    }

    fn note_children(&self, frames: &[(ObjectId, ObjectKind)]) -> Result<(), StorageError> {
        let mut map = self.map();
        if map.hidden.is_empty() {
            return Ok(());
        }
        let Some(cas) = self.store.get().and_then(Weak::upgrade) else {
            return Ok(());
        };
        for (id, kind) in frames {
            if let Some(place) = map.places.get(id).cloned() {
                map.open(&cas, id, *kind, &place)?;
            }
        }
        Ok(())
    }
}

impl Map {
    fn open(
        &mut self,
        cas: &SegmentCas,
        id: &ObjectId,
        kind: ObjectKind,
        place: &Place,
    ) -> Result<Vec<(ObjectId, ObjectKind)>, StorageError> {
        let mut children = Vec::new();
        match kind {
            ObjectKind::TreeNode => {
                let node = DirectoryNode::decode_canonical(&cas.get(id)?.data)
                    .map_err(|e| StorageError::CorruptFrame(e.to_string()))?;
                for (name, entry) in node.entries {
                    let path = match &place.path {
                        Some(above) => RepoPath::new(format!("{above}/{name}"))?,
                        None => RepoPath::new(name)?,
                    };
                    let (child, kind) = match entry {
                        DirEntry::Subdir { tree_id } => (tree_id, ObjectKind::TreeNode),
                        DirEntry::File(file) => (file.blob_id, ObjectKind::BlobDescriptor),
                    };
                    let below = |hidden: &RepoPath| path.matches_prefix(hidden);
                    if !self.hidden.iter().any(below) {
                        self.places.entry(child).or_insert(Place {
                            change: place.change,
                            path: Some(path),
                        });
                        children.push((child, kind));
                    }
                }
            }
            ObjectKind::BlobDescriptor => {
                for part in cas.blob_descriptor(id)?.chunk_ids() {
                    self.places.entry(part).or_insert_with(|| place.clone());
                }
            }
            _ => {}
        }
        Ok(children)
    }

    fn look_through_trees(&mut self, cas: &SegmentCas) -> Result<(), StorageError> {
        let mut waiting: Vec<(ObjectId, ObjectKind)> = self
            .roots
            .iter()
            .map(|(_, tree)| (*tree, ObjectKind::TreeNode))
            .collect();
        while let Some((id, kind)) = waiting.pop() {
            if cas.contains(&id)
                && let Some(place) = self.places.get(&id).cloned()
            {
                waiting.extend(self.open(cas, &id, kind, &place)?);
            }
        }
        Ok(())
    }
}

impl ObjectSource for Remote {
    fn fetch(
        &self,
        wanted: &[ObjectId],
        keep: &mut dyn FnMut(&[RawCasWireFrame]) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        for request in self.requests(wanted)? {
            let mut kept = Vec::new();
            self.wait(self.client.fetch_objects(
                &self.org,
                &self.repo,
                &request,
                |frames| {
                    keep(&frames).map_err(PlatformError::from)?;
                    kept.extend(frames.iter().map(|frame| (frame.id, frame.kind)));
                    Ok(())
                },
            ))?;
            self.note_children(&kept)?;
        }
        Ok(())
    }

    fn past(&self, change: &ObjectId, limit: usize) -> Result<Option<Past>, StorageError> {
        Ok(self.history(&change.to_hex(), &[], limit)?.map(|history| Past {
            tree: history.tree,
            changes: history.changes,
        }))
    }
}
