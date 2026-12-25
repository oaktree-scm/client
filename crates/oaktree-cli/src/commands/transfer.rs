use crate::error::{At, CliError, Done};
use crate::output::Report;
use crate::session::Session;
use oaktree_client::{Call, ClientError, Options, Payload, Reply, read_json};
use oaktree_core::{BlobDescriptor, ChunkSlice, ChunkerParams, FastCdcChunker};
use oaktree_crypto::ObjectId;
use oaktree_storage::{ObjectKind, RawCasWireFrame};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use url::form_urlencoded::byte_serialize;

const ARCHIVE_TYPE: &str = "application/x-oak-archive";

fn escaped(text: &str) -> String {
    byte_serialize(text.as_bytes()).collect::<String>().replace('+', "%20")
}

struct Parts {
    file: File,
    blob: ObjectId,
    descriptor: BlobDescriptor,
}

impl Parts {
    fn of(mut file: File) -> io::Result<Self> {
        let (blob, descriptor) = FastCdcChunker::new(ChunkerParams::default())
            .scan(&mut file, |_| Ok::<_, io::Error>(()))?;
        Ok(Self {
            file,
            blob,
            descriptor,
        })
    }

    fn slices(&self) -> Vec<ChunkSlice> {
        match &self.descriptor {
            BlobDescriptor::Inline { chunk_id, size } => vec![ChunkSlice {
                chunk_id: *chunk_id,
                offset: 0,
                len: *size as u32,
            }],
            BlobDescriptor::Chunked { chunks, .. } => chunks.clone(),
        }
    }

    fn ids(&self) -> Vec<ObjectId> {
        self.descriptor.chunk_ids().into_iter().chain([self.blob]).collect()
    }

    fn frames(
        &self,
        wanted: HashSet<ObjectId>,
    ) -> impl Iterator<Item = Result<RawCasWireFrame, ClientError>> {
        let mut left = wanted;
        let has_all = !left.remove(&self.blob);
        let whole = (!has_all).then(|| {
            Ok(RawCasWireFrame::plain(ObjectKind::BlobDescriptor, self.descriptor.encode_canonical()))
        });
        let slices = self.slices().into_iter().filter(move |slice| left.remove(&slice.chunk_id));
        let read = |slice: ChunkSlice| {
            let mut bytes = vec![0; slice.len as usize];
            let read = self.file.read_exact_at(&mut bytes, slice.offset);
            let frame = RawCasWireFrame::plain(ObjectKind::Chunk, bytes);
            match read {
                Ok(()) if frame.id == slice.chunk_id => Ok(frame),
                Ok(()) => Err(ClientError::BadInput("the file changed while it was sent".to_string())),
                Err(error) => Err(ClientError::BadInput(format!("could not read the file: {error}"))),
            }
        };
        slices.map(read).chain(whole)
    }
}

pub fn upload(
    session: &Session,
    tag: &str,
    file: &Path,
    name: Option<String>,
    content_type: &str,
) -> Done<Report> {
    let (org, repo) = session.repo_place()?;
    let client = session.signed_in(&session.default_server()?)?;
    let full = session.dir()?.join(file);
    let parts = File::open(&full).and_then(Parts::of).at(&full)?;
    let name = match name.or_else(|| Some(full.file_name()?.to_str()?.to_string())) {
        Some(name) => name,
        None => return crate::error::usage("give the file a name with --name"),
    };
    let input = json!({
        "org": org,
        "repo": repo,
        "tag": tag,
        "name": name,
        "from": { "blob": parts.blob },
        "content_type": content_type,
    });
    let options = Options {
        dry_run: session.global.dry_run,
    };
    let added = session.wait(async {
        if !options.dry_run {
            let missing = client.missing_objects(&org, &repo, &parts.ids()).await?;
            let missing = missing.into_iter().collect();
            client.upload_objects(&org, &repo, parts.frames(missing)).await?;
            return client.call("release.add_asset", input, &options).await;
        }
        client.call("release.get", json!({ "org": org, "repo": repo, "tag": tag }), &options).await
    })?;
    let text = format!("added {name} ({} bytes) to {tag}", parts.descriptor.total_size());
    Ok(Report::new(&added, text)?.then(format!("oak release publish {tag}")))
}

async fn save(mut answer: Reply, to: &Path) -> Result<u64, ClientError> {
    let failed = |e: std::io::Error| ClientError::BadInput(format!("{}: {e}", to.display()));
    let folder = to.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(folder).map_err(failed)?;
    let mut size = 0;
    while let Some(part) = answer.next().await? {
        file.write_all(&part).map_err(failed)?;
        size += part.len() as u64;
    }
    if let Some(expected) = answer
        .headers
        .get("content-length")
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
        && expected != size
    {
        return Err(ClientError::Unreachable(format!("the download stopped at {size} of {expected} bytes")));
    }
    file.as_file().sync_all().map_err(failed)?;
    file.persist_noclobber(to).map_err(|e| failed(e.error))?;
    Ok(size)
}

fn saved(session: &Session, path: &str, to: &Path, what: &str) -> Done<Report> {
    session.for_real(what)?;
    let to = session.dir()?.join(to);
    if to.exists() {
        return Err(CliError::Failed(format!("{} already exists", to.display())));
    }
    let client = session.client(&session.default_server()?)?;
    let size = session.wait(async { save(client.send(Call::get(path)).await?, &to).await })?;
    let text = format!("saved {} ({size} bytes)", to.display());
    Ok(Report::new(&json!({ "file": to, "size": size }), text)?)
}

pub fn download(session: &Session, tag: &str, name: &str, output: Option<PathBuf>) -> Done<Report> {
    let (org, repo) = session.repo_place()?;
    let path = format!("/v1/repos/{org}/{repo}/release-files/{}/{}", escaped(tag), escaped(name));
    let to = match output {
        Some(output) => output,
        None => Path::new(name)
            .file_name()
            .map(PathBuf::from)
            .ok_or_else(|| CliError::Usage("say where to save it with --output".to_string()))?,
    };
    saved(session, &path, &to, "download")
}

pub fn export(session: &Session, output: &Path) -> Done<Report> {
    let (org, repo) = session.repo_place()?;
    session.signed_in(&session.default_server()?)?;
    saved(session, &format!("/v1/repos/{org}/{repo}/archive"), output, "export")
}

pub fn import(
    session: &Session,
    archive: &Path,
    org: Option<String>,
    name: Option<String>,
) -> Done<Report> {
    session.for_real("import")?;
    let org = org
        .or(session.place()?.org)
        .ok_or_else(|| CliError::Usage("say which organization with --org".to_string()))?;
    let client = session.signed_in(&session.default_server()?)?;
    let query = name.map(|name| format!("?name={}", escaped(&name))).unwrap_or_default();
    let path = format!("/v1/orgs/{}/archives{query}", escaped(&org));
    let file = session.dir()?.join(archive);
    let call = Call {
        body: Payload::File(file),
        ..Call::post(&path, ARCHIVE_TYPE, Vec::new())
    };
    let repo: Value = session.wait(async { read_json(client.send(call).await?).await })?;
    let made = repo.get("name").and_then(Value::as_str).unwrap_or_default();
    Ok(Report::new(&repo, format!("imported {org}/{made}"))?.then(format!("oak clone {org}/{made}")))
}

#[cfg(test)]
mod tests {
    use super::escaped;

    #[test]
    fn names_are_escaped_for_addresses() {
        assert_eq!(escaped("v1.0 beta/2?"), "v1.0%20beta%2F2%3F");
    }
}
