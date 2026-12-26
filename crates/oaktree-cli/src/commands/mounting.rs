use crate::error::{At, CliError, Done, usage};
use crate::output::Report;
use crate::session::Session;
use oaktree_mount::LiveMount;
use oaktree_storage::{SegmentCas, SegmentCasConfig};
use oaktree_workspace::virtual_files::VirtualFiles;
use oaktree_workspace::{RemoteAddress, Workspace, WorkspaceConfig, WorkspaceError};
use rustix::fs::statvfs;
use rustix::io::Errno;
use serde_json::json;
use std::fs::{self, File};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};

const LONGEST_START: Duration = Duration::from_secs(30);
const LOOK_EVERY: Duration = Duration::from_millis(20);
const MOST_KEPT: u64 = 20 << 30;
const LOG: &str = "log";
const OBJECTS: &str = "objects";
const MOUNTS: &str = "/proc/self/mountinfo";
const OUR_KIND: &[u8] = b"fuse.oak";

fn release(root: &Path, how: &str) -> Done<()> {
    let done = Command::new("fusermount3")
        .args([how, "--"])
        .arg(root)
        .stdin(Stdio::null())
        .output()
        .at(Path::new("fusermount3"))?;
    if done.status.success() {
        return Ok(());
    }
    Err(CliError::Failed(String::from_utf8_lossy(&done.stderr).trim().to_string()))
}

fn is_dead(root: &Path) -> bool {
    matches!(statvfs(root), Err(Errno::NOTCONN | Errno::CONNABORTED))
}

fn is_ours(mounts: &[u8], root: &Path) -> bool {
    let mut written = Vec::new();
    for byte in root.as_os_str().as_encoded_bytes() {
        match byte {
            b' ' | b'\t' | b'\n' | b'\\' => written.extend(format!("\\{byte:03o}").bytes()),
            _ => written.push(*byte),
        }
    }
    let on_top = mounts.split(|byte| *byte == b'\n').rfind(|line| {
        line.split(|byte| *byte == b' ').nth(4) == Some(written.as_slice())
    });
    on_top.is_some_and(|line| {
        let mut words = line.split(|byte| *byte == b' ').skip_while(|word| *word != b"-");
        words.nth(1) == Some(OUR_KIND)
    })
}

fn dead_mount_of_ours(place: &Path) -> Option<PathBuf> {
    let dead = place.ancestors().filter(|place| is_dead(place)).last()?;
    let dead = dead.parent()?.canonicalize().ok()?.join(dead.file_name()?);
    is_ours(&fs::read(MOUNTS).ok()?, &dead).then_some(dead)
}

fn folder(session: &Session, given: Option<PathBuf>) -> Done<PathBuf> {
    let here = session.dir()?;
    let place = given.as_ref().map_or_else(|| here.clone(), |given| here.join(given));
    if let Some(dead) = dead_mount_of_ours(&place) {
        release(&dead, "-uz")?;
        return Ok(dead);
    }
    match given {
        Some(_) => place.canonicalize().at(&place),
        None => Ok(Workspace::find_root(&here)?),
    }
}

fn files_of(root: &Path) -> Done<VirtualFiles> {
    let kept = root.join(".oak");
    let kept = match kept.canonicalize() {
        Ok(kept) => kept,
        Err(_) => return Err(WorkspaceError::NotFound(root.display().to_string()).into()),
    };
    match VirtualFiles::find(&kept) {
        Some(files) => Ok(files),
        None => usage(format!(
            "{} is an ordinary checkout; 'oak clone --virtual' makes one that loads files on demand",
            root.display()
        )),
    }
}

fn open_objects(place: &Path) -> Done<Arc<SegmentCas>> {
    let open = || SegmentCas::open(place, SegmentCasConfig::default());
    let mut held = open()?;
    if held.total_stored_bytes() > MOST_KEPT {
        drop(held);
        fs::remove_dir_all(place).at(place)?;
        held = open()?;
    }
    Ok(Arc::new(held))
}

fn serve(session: &Session, root: &Path, files: &VirtualFiles) -> Done<()> {
    tracing_subscriber::fmt().with_writer(std::io::stderr).with_ansi(false).init();
    let address = Workspace::read_config(root)?.remote.ok_or(WorkspaceError::NotConnected)?;
    let remote = session.remote(&address.server, &address.org, &address.repo)?;
    let cas = open_objects(&files.dir().join(OBJECTS))?;
    remote.serve(&cas);
    let mount = LiveMount::start(cas, files.dir(), root, move |point, hidden| {
        remote.note_tree(point.change, point.tree, hidden);
    })
    .at(root)?;
    let place = root.to_path_buf();
    session.in_background(async move {
        let (Ok(mut end), Ok(mut interrupt)) =
            (signal(SignalKind::terminate()), signal(SignalKind::interrupt()))
        else {
            return;
        };
        loop {
            tokio::select! {
                _ = end.recv() => {}
                _ = interrupt.recv() => {}
            }
            if let Err(error) = release(&place, "-u") {
                tracing::warn!(%error, "still in use");
            }
        }
    });
    mount.wait().at(root)
}

fn start(session: &Session, root: &Path, files: &VirtualFiles) -> Done<()> {
    let log = files.dir().join(LOG);
    let written = File::create(&log).at(&log)?;
    let own = std::env::current_exe().at(Path::new("oak"))?;
    let mut serving = Command::new(own)
        .args(["mount", "--foreground"])
        .arg(root)
        .current_dir("/")
        .env("OAK_HOME", session.home.dir().canonicalize().at(session.home.dir())?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(written)
        .process_group(0)
        .spawn()
        .at(Path::new("oak"))?;
    let latest = Instant::now() + LONGEST_START;
    loop {
        if files.look().is_ok() {
            return Ok(());
        }
        let ended = serving.try_wait().at(root)?.is_some();
        if ended || Instant::now() > latest {
            let _already_ended = serving.kill();
            let said = fs::read_to_string(&log).unwrap_or_default();
            let last = said.lines().last().unwrap_or("it did not start in time");
            return Err(CliError::Failed(format!("could not mount {}: {last}", root.display())));
        }
        std::thread::sleep(LOOK_EVERY);
    }
}

pub fn prepare(session: &Session, root: &Path, address: &RemoteAddress, author: &str, branch: Option<&str>) -> Done<()> {
    if !root.join(".oak").exists() {
        let config = WorkspaceConfig {
            author: author.to_string(),
            remote: Some(address.clone()),
        };
        Workspace::create_virtual(root, &config, branch.unwrap_or(&address.default_branch))?;
    }
    let root = root.canonicalize().at(root)?;
    let files = files_of(&root)?;
    match files.look() {
        Ok(_) => Ok(()),
        Err(_) => start(session, &root, &files),
    }
}

pub fn mount(session: &Session, dir: Option<PathBuf>, foreground: bool) -> Done<Report> {
    session.for_real("mount")?;
    let root = folder(session, dir)?;
    let files = files_of(&root)?;
    let result = json!({ "root": root });
    if foreground {
        serve(session, &root, &files)?;
        return Ok(Report::new(&result, format!("{} is no longer mounted", root.display()))?);
    }
    if files.look().is_ok() {
        return Ok(Report::new(&result, format!("{} is already mounted", root.display()))?);
    }
    start(session, &root, &files)?;
    Ok(Report::new(&result, format!("mounted {}", root.display()))?)
}

pub fn unmount(session: &Session, dir: Option<PathBuf>) -> Done<Report> {
    session.for_real("unmount")?;
    let root = folder(session, dir)?;
    let files = files_of(&root)?;
    if files.look().is_ok() {
        release(&root, "-u")?;
    }
    let text = format!("{} is no longer mounted; 'oak mount' brings it back", root.display());
    Ok(Report::new(&json!({ "root": root }), text)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_mount_of_oak_itself_counts_as_ours() {
        let mounts = b"30 1 0:26 / / rw shared:1 - btrfs /dev/root rw\n\
            90 30 0:57 / /work/my\\040app rw,nosuid shared:7 master:2 - fuse.oak oak rw\n\
            91 30 0:58 / /work/drive rw,nosuid - fuse.sshfs far:/ rw\n\
            92 30 0:59 / /work/both rw - fuse.oak oak rw\n\
            93 92 0:60 / /work/both rw - fuse.sshfs far:/ rw\n";
        assert!(is_ours(mounts, Path::new("/work/my app")));
        for other in ["/", "/work", "/work/drive", "/work/both", "/work/my"] {
            assert!(!is_ours(mounts, Path::new(other)), "{other}");
        }
    }
}
