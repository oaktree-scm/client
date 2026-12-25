mod remote;

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use oaktree_core::RepoPath;
use oaktree_workspace::{
    Act, BisectMark, CommitOptions, IntegrationResult, Resolution, Workspace, WorkspaceError,
};
use proptest::prelude::*;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
type Files = BTreeMap<String, Vec<u8>>;

const LATER: i64 = 40 * 24 * 3600 * 1_000_000_000;
const NOW: Act<'static> = Act {
    signer: None,
    timestamp_ns: 5,
    dry_run: false,
};

fn path(text: &str) -> TestResult<RepoPath> {
    Ok(RepoPath::new(text)?)
}

fn new_workspace() -> TestResult<(TempDir, Workspace)> {
    let dir = tempfile::tempdir()?;
    let (workspace, _) = Workspace::init(dir.path(), "alice", "main", false)?;
    fs::remove_file(dir.path().join(".oakignore"))?;
    Ok((dir, workspace.ok_or("init returned nothing")?))
}

fn write(ws: &Workspace, file: &str, text: &str) -> TestResult {
    let full = ws.root().join(file);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(fs::write(full, text)?)
}

fn read(ws: &Workspace, file: &str) -> TestResult<String> {
    Ok(fs::read_to_string(ws.root().join(file))?)
}

fn commit(ws: &mut Workspace, message: &str) -> TestResult<String> {
    Ok(ws
        .commit(CommitOptions::new(message, 1))?
        .changeset_id
        .to_hex())
}

fn collect(root: &Path, dir: &Path, out: &mut Files) -> TestResult {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == ".oak" {
            continue;
        }
        if entry.file_type()?.is_dir() {
            collect(root, &entry.path(), out)?;
        } else {
            let name = entry.path().strip_prefix(root)?.display().to_string();
            out.insert(name, fs::read(entry.path())?);
        }
    }
    Ok(())
}

fn on_disk(root: &Path) -> TestResult<Files> {
    let mut out = Files::new();
    collect(root, root, &mut out)?;
    Ok(out)
}

fn blocked(result: Result<impl Sized, WorkspaceError>) -> TestResult<Vec<String>> {
    match result {
        Err(WorkspaceError::LocalChanges(paths)) => {
            Ok(paths.iter().map(ToString::to_string).collect())
        }
        Err(other) => Err(other.into()),
        Ok(_) => Err("uncommitted work was not protected".into()),
    }
}

fn forked(ws: &mut Workspace) -> TestResult {
    write(ws, "shared", "one\ntwo\nthree\n")?;
    write(ws, "only-main", "m\n")?;
    commit(ws, "base")?;
    ws.switch("feature", true, 1, false)?;
    write(ws, "shared", "one\nFEATURE\nthree\n")?;
    write(ws, "feature-file", "f\n")?;
    commit(ws, "feature work")?;
    ws.switch("main", false, 1, false)?;
    Ok(())
}

#[test]
fn no_command_overwrites_uncommitted_or_untracked_files() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    forked(&mut ws)?;
    write(&ws, "shared", "unsaved work\n")?;
    write(&ws, "feature-file", "untracked work\n")?;
    let expected = ["feature-file", "shared"];
    assert_eq!(blocked(ws.switch("feature", false, 1, false))?, expected);
    assert_eq!(blocked(ws.switch("feature", false, 1, true))?, expected);
    assert_eq!(blocked(ws.merge("feature", None, NOW))?, expected);
    assert_eq!(blocked(ws.rebase("feature", NOW))?, expected);
    assert_eq!(
        blocked(ws.set_sparse_cones(vec![path("elsewhere")?], 1, false))?,
        ["shared"]
    );
    assert_eq!(read(&ws, "shared")?, "unsaved work\n");
    assert_eq!(read(&ws, "feature-file")?, "untracked work\n");
    assert_eq!(ws.state().active_branch, "heads/main");
    assert_eq!(read(&ws, "only-main")?, "m\n");
    Ok(())
}

#[test]
fn unrelated_edits_travel_across_a_switch() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    forked(&mut ws)?;
    write(&ws, "only-main", "edited\n")?;
    write(&ws, "notes", "untracked\n")?;
    ws.switch("feature", false, 1, false)?;
    assert_eq!(read(&ws, "only-main")?, "edited\n");
    assert_eq!(read(&ws, "notes")?, "untracked\n");
    assert_eq!(read(&ws, "feature-file")?, "f\n");
    let status = ws.status()?;
    assert_eq!(status.modified, vec![path("only-main")?]);
    assert_eq!(status.added, vec![path("notes")?]);
    Ok(())
}

#[test]
fn ignored_files_and_links_are_never_written_through() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    let outside = tempfile::tempdir()?;
    write(&ws, "readme", "r\n")?;
    commit(&mut ws, "base")?;
    ws.switch("feature", true, 1, false)?;
    write(&ws, "cache/data", "tracked\n")?;
    write(&ws, "linked/data", "tracked\n")?;
    commit(&mut ws, "adds")?;
    ws.switch("main", false, 1, false)?;
    assert!(!ws.root().join("cache").exists());
    write(&ws, ".oakignore", "cache\nlinked\n")?;
    write(&ws, "cache/data", "precious ignored\n")?;
    std::os::unix::fs::symlink(outside.path(), ws.root().join("linked"))?;
    assert_eq!(
        blocked(ws.switch("feature", false, 1, false))?,
        ["cache/data", "linked"]
    );
    assert_eq!(read(&ws, "cache/data")?, "precious ignored\n");
    assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    Ok(())
}

#[test]
fn branches_are_never_silently_created_moved_or_lost() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    forked(&mut ws)?;
    let feature = ws.resolve_revision("feature")?;
    assert!(matches!(
        ws.create_branch("feature", None, 1, false),
        Err(WorkspaceError::AlreadyExists(_))
    ));
    assert!(matches!(
        ws.switch("mian", false, 1, false),
        Err(WorkspaceError::RevisionNotFound(_))
    ));
    assert!(matches!(
        ws.delete_branch("feature", false, 1, false),
        Err(WorkspaceError::UnmergedBranch(_))
    ));
    assert!(matches!(
        ws.delete_branch("main", true, 1, false),
        Err(WorkspaceError::BranchInUse(_))
    ));
    ws.delete_branch("feature", true, 1, false)?;
    ws.undo(2)?;
    assert_eq!(ws.resolve_revision("feature")?, feature);
    ws.rename_branch("main", "trunk", 1, false)?;
    assert_eq!(ws.state().active_branch, "heads/trunk");
    Ok(())
}

#[test]
fn commits_made_away_from_a_branch_are_kept() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "a", "1\n")?;
    let first = commit(&mut ws, "one")?;
    write(&ws, "a", "2\n")?;
    let second = commit(&mut ws, "two")?;
    ws.switch(&first[..12], false, 1, false)?;
    assert_eq!(read(&ws, "a")?, "1\n");
    write(&ws, "a", "3\n")?;
    let third = commit(&mut ws, "three")?;
    assert_eq!(ws.require_head()?.to_hex(), third);
    assert_eq!(ws.resolve_revision("main")?.to_hex(), second);
    assert_eq!(ws.resolve_revision("HEAD~1")?.to_hex(), first);
    assert!(matches!(
        ws.commit(CommitOptions::new("again", 1)),
        Err(WorkspaceError::NothingToCommit)
    ));
    Ok(())
}

#[test]
fn a_conflicted_merge_can_be_resolved_or_aborted() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    forked(&mut ws)?;
    write(&ws, "shared", "one\nMAIN\nthree\n")?;
    let tip = commit(&mut ws, "main work")?;
    let before = on_disk(ws.root())?;

    let report = ws.merge("feature", None, NOW)?;
    assert_eq!(report.result, IntegrationResult::Conflicted);
    assert_eq!(
        read(&ws, "shared")?,
        "one\n<<<<<<< mine\nMAIN\n=======\nFEATURE\n>>>>>>> theirs\nthree\n"
    );
    assert_eq!(read(&ws, "feature-file")?, "f\n");
    assert_eq!(ws.status()?.unresolved, vec![path("shared")?]);
    assert!(matches!(
        ws.commit(CommitOptions::new("x", 1)),
        Err(WorkspaceError::OperationInProgress(_))
    ));
    assert!(matches!(
        ws.resolve(&path("shared")?, Resolution::Working, 1, false),
        Err(WorkspaceError::StillConflicted(_))
    ));
    write(&ws, "scratch", "unrelated\n")?;
    ws.abort_operation(1, false)?;
    fs::remove_file(ws.root().join("scratch"))?;
    assert_eq!(on_disk(ws.root())?, before);
    assert_eq!(ws.require_head()?.to_hex(), tip);

    ws.merge("feature", None, NOW)?;
    assert!(matches!(
        ws.continue_operation(None, NOW),
        Err(WorkspaceError::Unresolved(_))
    ));
    write(&ws, "shared", "one\nBOTH\nthree\n")?;
    ws.resolve(&path("shared")?, Resolution::Working, 1, false)?;
    ws.continue_operation(None, NOW)?;
    let head = ws.cas().get_changeset(&ws.require_head()?)?;
    assert_eq!(head.parents.len(), 2);
    assert!(ws.status()?.is_clean());
    assert_eq!(read(&ws, "shared")?, "one\nBOTH\nthree\n");

    ws.undo(9)?;
    ws.undo(9)?;
    assert_eq!(read(&ws, "shared")?, "one\nBOTH\nthree\n");
    assert_eq!(ws.status()?.unresolved, vec![path("shared")?]);
    blocked(ws.undo(9))?;
    Ok(())
}

type Shape = &'static [(&'static str, &'static str)];

fn settle_a_name([base, mine, theirs]: [Shape; 3], resolution: Resolution) -> TestResult<bool> {
    let shape = |ws: &Workspace, files: &[(&str, &str)]| -> TestResult {
        let old = ws.root().join("f");
        if old.is_dir() {
            fs::remove_dir_all(&old)?;
        } else if old.exists() {
            fs::remove_file(&old)?;
        }
        files.iter().try_for_each(|(name, text)| write(ws, name, text))
    };
    let told = format!("{base:?}, mine {mine:?}, theirs {theirs:?}, chose {resolution:?}");
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "other", "o\n")?;
    shape(&ws, base)?;
    commit(&mut ws, "base")?;
    ws.switch("feature", true, 1, false)?;
    shape(&ws, theirs)?;
    write(&ws, "of-theirs", "t\n")?;
    commit(&mut ws, "theirs")?;
    ws.switch("main", false, 1, false)?;
    shape(&ws, mine)?;
    write(&ws, "of-mine", "m\n")?;
    commit(&mut ws, "mine")?;
    let before = on_disk(ws.root())?;
    let report = ws.merge("feature", None, NOW).map_err(|e| format!("{told}: {e}"))?;
    if report.result != IntegrationResult::Conflicted {
        return Ok(false);
    }
    ws.abort_operation(1, false).map_err(|e| format!("{told}: {e}"))?;
    assert_eq!(on_disk(ws.root())?, before, "{told}");
    ws.merge("feature", None, NOW)?;
    let asked = ws.status()?.unresolved;
    for path in &asked {
        ws.resolve(path, resolution, 1, false).map_err(|e| format!("{told}: {e}"))?;
    }
    ws.continue_operation(None, NOW).map_err(|e| format!("{told}: {e}"))?;
    let chosen = if resolution == Resolution::Mine { mine } else { theirs };
    let now = on_disk(ws.root())?;
    for name in ["f", "f/x", "f/y", "f/x/deep"] {
        let covered = asked.iter().any(|a| path(name).is_ok_and(|p| p.matches_prefix(a)));
        let wanted = chosen.iter().find(|(n, _)| *n == name).map(|(_, t)| t.as_bytes().to_vec());
        assert!(!covered || now.get(name) == wanted.as_ref(), "{told}: {name} is {:?}", now.get(name));
    }
    assert_eq!(now["other"], b"o\n");
    assert_eq!(now["of-theirs"], b"t\n");
    assert!(ws.status()?.is_clean());
    Ok(true)
}

#[test]
fn a_file_and_a_folder_of_the_same_name_can_be_settled_either_way() -> TestResult {
    const PARTS: usize = 8;
    let shapes: [Shape; 6] = [
        &[],
        &[("f", "1\n")],
        &[("f", "2\n")],
        &[("f/x", "1\n")],
        &[("f/x", "2\n"), ("f/y", "y\n")],
        &[("f/x/deep", "d\n")],
    ];
    let work = |part: usize| -> TestResult<usize> {
        let mut settled = 0;
        for mix in (part..shapes.len().pow(3)).step_by(PARTS) {
            let mix = [0, 1, 2].map(|n| shapes[mix / shapes.len().pow(n) % shapes.len()]);
            for resolution in [Resolution::Mine, Resolution::Theirs] {
                settled += usize::from(settle_a_name(mix, resolution)?);
            }
        }
        Ok(settled)
    };
    let work = &work;
    let settled = std::thread::scope(|scope| {
        let parts: Vec<_> = (0..PARTS)
            .map(|part| scope.spawn(move || work(part).map_err(|e| e.to_string())))
            .collect();
        parts.into_iter().map(|part| part.join().map_err(|_| "a part failed")?).sum::<Result<usize, String>>()
    })?;
    assert!(settled > 100, "{settled}");
    Ok(())
}

#[test]
fn a_rebase_stops_and_resumes_at_every_conflict() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "a", "a\n")?;
    write(&ws, "b", "b\n")?;
    commit(&mut ws, "base")?;
    ws.switch("feature", true, 1, false)?;
    for (file, text) in [("a", "a-feature\n"), ("c", "c\n"), ("b", "b-feature\n")] {
        write(&ws, file, text)?;
        commit(&mut ws, &format!("feature {file}"))?;
    }
    let original = ws.require_head()?;
    ws.switch("main", false, 1, false)?;
    write(&ws, "a", "a-main\n")?;
    write(&ws, "b", "b-main\n")?;
    commit(&mut ws, "main edits")?;
    ws.switch("feature", false, 1, false)?;

    assert_eq!(ws.rebase("main", NOW)?.result, IntegrationResult::Conflicted);
    assert_eq!(ws.resolve_revision("feature")?, original);
    ws.resolve(&path("a")?, Resolution::Mine, 1, false)?;
    assert_eq!(read(&ws, "a")?, "a-feature\n");
    let second = ws.continue_operation(None, NOW)?;
    assert_eq!(second.result, IntegrationResult::Conflicted);
    assert_eq!(read(&ws, "c")?, "c\n");
    ws.resolve(&path("b")?, Resolution::Theirs, 1, false)?;
    assert_eq!(
        ws.continue_operation(None, NOW)?.result,
        IntegrationResult::Completed
    );
    assert!(ws.status()?.is_clean());
    assert_eq!(ws.require_head()?, ws.resolve_revision("feature")?);
    assert_eq!(read(&ws, "a")?, "a-feature\n");
    assert_eq!(read(&ws, "b")?, "b-main\n");
    let messages: Vec<String> = ws.log(None, None, 10)?.into_iter().map(|c| c.message).collect();
    assert_eq!(messages, ["feature c", "feature a", "main edits", "base"]);

    ws.switch("main", false, 1, false)?;
    let picked = ws.cherry_pick(&[&original.to_hex()], NOW)?;
    assert_eq!(picked.result, IntegrationResult::Conflicted);
    ws.abort_operation(1, false)?;
    assert!(ws.status()?.is_clean());
    Ok(())
}

#[test]
fn stash_restore_revert_and_undo_give_everything_back() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "a", "1\n")?;
    commit(&mut ws, "one")?;
    write(&ws, "a", "2\n")?;
    write(&ws, "dir/new", "n\n")?;
    let dirty = on_disk(ws.root())?;
    ws.stash("later", 1, false)?;
    assert!(ws.status()?.is_clean());
    assert!(!ws.root().join("dir").exists());
    ws.unstash(None, NOW)?;
    assert_eq!(on_disk(ws.root())?, dirty);
    assert!(ws.list_stashes()?.is_empty());

    ws.restore(&[path("a")?], None, 1, false)?;
    assert_eq!(read(&ws, "a")?, "1\n");
    ws.undo(1)?;
    assert_eq!(read(&ws, "a")?, "2\n");
    ws.redo(1)?;
    assert_eq!(read(&ws, "a")?, "1\n");
    ws.undo(1)?;

    let two = commit(&mut ws, "two")?;
    ws.revert(&two, NOW)?;
    assert_eq!(on_disk(ws.root())?, Files::from([("a".to_string(), b"1\n".to_vec())]));
    ws.undo(1)?;
    ws.undo(1)?;
    assert_eq!(on_disk(ws.root())?, dirty);
    assert_eq!(ws.status()?.changed_paths().len(), 2);
    Ok(())
}

#[test]
fn a_stash_that_clashes_is_kept_until_it_is_settled() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "a", "1\n")?;
    commit(&mut ws, "one")?;
    write(&ws, "a", "stashed\n")?;
    write(&ws, "new", "n\n")?;
    ws.stash("later", 1, false)?;
    write(&ws, "a", "3\n")?;
    let tip = commit(&mut ws, "three")?;
    let before = on_disk(ws.root())?;

    let report = ws.unstash(None, NOW)?;
    assert_eq!(report.result, IntegrationResult::Conflicted);
    assert_eq!(read(&ws, "new")?, "n\n");
    assert_eq!(ws.list_stashes()?.len(), 1, "a clash must not use the stash up");
    ws.abort_operation(1, false)?;
    assert_eq!(on_disk(ws.root())?, before);
    assert_eq!(ws.list_stashes()?.len(), 1);

    ws.unstash(None, NOW)?;
    assert!(matches!(
        ws.continue_operation(None, NOW),
        Err(WorkspaceError::Unresolved(_))
    ));
    ws.resolve(&path("a")?, Resolution::Theirs, 1, false)?;
    let rehearsal = Act { dry_run: true, ..NOW };
    ws.continue_operation(None, rehearsal)?;
    assert_eq!(ws.list_stashes()?.len(), 1);
    ws.continue_operation(None, NOW)?;
    assert_eq!(ws.require_head()?.to_hex(), tip, "stashed work comes back uncommitted");
    assert_eq!(read(&ws, "a")?, "stashed\n");
    assert_eq!(read(&ws, "new")?, "n\n");
    assert_eq!(ws.status()?.changed_paths().len(), 2);
    assert!(ws.list_stashes()?.is_empty());
    assert!(matches!(
        ws.unstash(None, NOW),
        Err(WorkspaceError::RevisionNotFound(_))
    ));
    ws.undo(1)?;
    assert_eq!(ws.list_stashes()?.len(), 1);
    assert_eq!(read(&ws, "a")?, "stashed\n");
    Ok(())
}

#[test]
fn a_dropped_stash_can_be_brought_back() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "a", "1\n")?;
    commit(&mut ws, "one")?;
    for text in ["first\n", "second\n"] {
        write(&ws, "a", text)?;
        ws.stash(text.trim(), 1, false)?;
    }
    let messages = |ws: &Workspace| -> TestResult<Vec<String>> {
        Ok(ws.list_stashes()?.into_iter().map(|s| s.message).collect())
    };
    assert_eq!(messages(&ws)?, ["first", "second"]);
    ws.drop_stash("1", 1, true)?;
    assert_eq!(messages(&ws)?, ["first", "second"]);
    ws.drop_stash("1", 1, false)?;
    assert_eq!(messages(&ws)?, ["second"]);
    assert!(matches!(
        ws.drop_stash("1", 1, false),
        Err(WorkspaceError::RevisionNotFound(_))
    ));
    ws.undo(1)?;
    assert_eq!(messages(&ws)?, ["first", "second"]);
    ws.unstash(Some("1"), NOW)?;
    assert_eq!(read(&ws, "a")?, "first\n");
    assert_eq!(messages(&ws)?, ["second"]);
    write(&ws, "a", "third\n")?;
    assert_eq!(ws.stash("third", 1, false)?.name, "000003");
    Ok(())
}

#[test]
fn a_revert_that_clashes_can_be_settled_or_given_up() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "a", "1\n")?;
    commit(&mut ws, "one")?;
    write(&ws, "a", "2\n")?;
    write(&ws, "b", "b\n")?;
    let two = commit(&mut ws, "two")?;
    write(&ws, "a", "3\n")?;
    let three = commit(&mut ws, "three")?;
    let before = on_disk(ws.root())?;

    assert_eq!(ws.revert(&two, NOW)?.result, IntegrationResult::Conflicted);
    ws.abort_operation(1, false)?;
    assert_eq!(on_disk(ws.root())?, before);
    assert_eq!(ws.require_head()?.to_hex(), three);

    ws.revert(&two, NOW)?;
    assert_eq!(ws.status()?.unresolved, vec![path("a")?]);
    ws.resolve(&path("a")?, Resolution::Mine, 1, false)?;
    ws.continue_operation(None, NOW)?;
    assert_eq!(on_disk(ws.root())?, Files::from([("a".to_string(), b"3\n".to_vec())]));
    let head = ws.cas().get_changeset(&ws.require_head()?)?;
    assert_eq!(head.parents.iter().map(|p| p.to_hex()).collect::<Vec<_>>(), [three]);
    assert_eq!(head.message, format!("revert \"two\"\n\nThis undoes changeset {two}."));
    assert!(ws.status()?.is_clean());
    Ok(())
}

fn long_file(at: &Path, size: u64) -> TestResult {
    use std::os::unix::fs::FileExt;
    let file = fs::File::create(at)?;
    file.set_len(size)?;
    for place in [0, size / 2, size - 8] {
        file.write_all_at(&place.to_le_bytes(), place)?;
    }
    Ok(())
}

fn is_long_file(at: &Path, size: u64) -> TestResult<bool> {
    use std::os::unix::fs::FileExt;
    let file = fs::File::open(at)?;
    let mut found = file.metadata()?.len() == size;
    for place in [0, size / 2, size - 8] {
        let mut bytes = [0; 8];
        file.read_exact_at(&mut bytes, place)?;
        found &= u64::from_le_bytes(bytes) == place;
    }
    Ok(found)
}

#[test]
fn a_very_large_file_comes_back_whole_and_one_too_large_is_refused_at_once() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "a", "a\n")?;
    commit(&mut ws, "one")?;
    ws.switch("side", true, 1, false)?;
    let size = (1 << 30) + (100 << 20) + 9;
    let (large, too_large) = (ws.root().join("large"), ws.root().join("too-large"));
    long_file(&large, size)?;
    commit(&mut ws, "large")?;
    ws.switch("main", false, 1, false)?;
    assert!(!large.exists());
    ws.switch("side", false, 1, false)?;
    assert!(is_long_file(&large, size)?);
    assert!(ws.status()?.is_clean());

    fs::File::create(&too_large)?.set_len(oaktree_core::LARGEST_FILE_BYTES + 1)?;
    let Err(WorkspaceError::Untrackable(paths)) = ws.commit(CommitOptions::new("x", 1)) else {
        return Err("a file that could never be read again was accepted".into());
    };
    assert_eq!(paths, ["too-large"]);
    Ok(())
}

#[test]
fn a_short_name_that_fits_two_changes_is_never_guessed() -> TestResult {

    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "a", "1\n")?;
    let id = commit(&mut ws, "one")?;
    let mut change = ws.cas().get_changeset(&id.parse()?)?;
    change.signature = None;
    let mut seen = BTreeMap::new();
    let short = loop {
        change.timestamp_ns += 1;
        let short = change.changeset_id().to_hex()[..6].to_string();
        if let Some(earlier) = seen.insert(short.clone(), change.timestamp_ns) {
            ws.cas().put_changeset(&change)?;
            change.timestamp_ns = earlier;
            ws.cas().put_changeset(&change)?;
            break short;
        }
    };
    let Err(WorkspaceError::AmbiguousRevision(name, fits)) = ws.resolve_revision(&short) else {
        return Err("a short name that fits two changes was accepted".into());
    };
    assert_eq!((name, fits.len()), (short, 2));
    assert_eq!(ws.resolve_revision(&fits[0].to_hex())?, fits[0]);
    assert!(ws.resolve_revision(&id[..5]).is_err());
    Ok(())
}

#[test]
fn old_objects_nobody_can_reach_are_cleaned_up() -> TestResult {

    let noise = |seed: u64| -> String {
        let mut state = seed;
        let mut next = || {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            char::from(b'!' + ((state >> 40) % 90) as u8)
        };
        (0..400_000).map(|_| next()).collect()
    };
    let (dir, mut ws) = new_workspace()?;
    write(&ws, "kept", &noise(1))?;
    commit(&mut ws, "one")?;
    write(&ws, "kept", &noise(2))?;
    let two = commit(&mut ws, "two")?;
    ws.blame(None, &path("kept")?)?;
    ws.switch("side", true, 1, false)?;
    write(&ws, "gone", &noise(3))?;
    let gone = commit(&mut ws, "gone")?;
    ws.switch("main", false, 1, false)?;
    ws.delete_branch("side", true, 1, false)?;

    let full = ws.cas().total_stored_bytes();
    ws.tidy(LATER)?;
    assert!(ws.resolve_revision(&gone).is_ok(), "what undo can bring back stays");
    ws.undo(1)?;
    ws.redo(1)?;
    for number in 0..300 {
        ws.create_tag("again", None, number, false)?;
        ws.delete_tag("again", number, false)?;
    }
    ws.tidy(2)?;
    assert!(ws.resolve_revision(&gone).is_ok(), "new work stays for a month");
    let collected = ws.tidy(LATER)?;
    assert!(collected.removed > 0 && collected.freed_bytes > 200_000, "{collected:?}");
    assert!(ws.cas().total_stored_bytes() + 200_000 < full);
    drop(ws);

    let mut ws = Workspace::open(dir.path())?;
    assert!(ws.resolve_revision(&gone).is_err());
    assert!(ws.fsck().is_intact());
    assert_eq!(read(&ws, "kept")?, noise(2));
    ws.switch(&format!("{two}~1"), false, 1, false)?;
    assert_eq!(read(&ws, "kept")?, noise(1));
    ws.blame(Some("main"), &path("kept")?)?;
    ws.switch("main", false, 1, false)?;
    write(&ws, "gone", &noise(3))?;
    commit(&mut ws, "back")?;
    ws.switch("main~1", false, 1, false)?;
    ws.switch("main", false, 1, false)?;
    assert_eq!(read(&ws, "gone")?, noise(3));
    Ok(())
}

#[test]
fn bisect_finds_the_change_that_broke_things() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    let mut ids = Vec::new();
    for n in 0..24 {
        write(&ws, "n", &format!("{n}\n"))?;
        ids.push(commit(&mut ws, &format!("change {n}"))?);
    }
    ws.bisect_mark(BisectMark::Good, Some(&ids[0]), 1, false)?;
    let mut step = ws.bisect_mark(BisectMark::Bad, Some("main"), 1, false)?;
    let mut tested = 0;
    while let Some(oaktree_merge::BisectStep::Test { .. }) = step {
        tested += 1;
        let value: u32 = read(&ws, "n")?.trim().parse()?;
        let mark = if value >= 17 { BisectMark::Bad } else { BisectMark::Good };
        step = ws.bisect_mark(mark, None, 1, false)?;
    }
    assert_eq!(step, Some(oaktree_merge::BisectStep::Found(ids[17].parse()?)));
    assert!(tested <= 6, "{tested}");
    ws.bisect_reset(1, false)?;
    assert_eq!(read(&ws, "n")?, "23\n");
    assert_eq!(ws.state().detached_at, None);
    Ok(())
}

#[test]
fn sparse_views_keep_the_rest_of_the_project_intact() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "api/a", "a\n")?;
    write(&ws, "web/w", "w\n")?;
    commit(&mut ws, "base")?;
    assert_eq!(ws.set_sparse_cones(vec![path("api")?], 1, false)?, 1);
    assert!(!ws.root().join("web").exists());
    assert!(ws.status()?.is_clean());
    write(&ws, "api/a", "a2\n")?;
    commit(&mut ws, "edit api")?;
    write(&ws, "web/w", "w\n")?;
    assert!(ws.status()?.is_clean());
    ws.set_sparse_cones(Vec::new(), 1, false)?;
    assert_eq!(read(&ws, "web/w")?, "w\n");
    assert_eq!(read(&ws, "api/a")?, "a2\n");
    Ok(())
}

#[test]
fn edits_that_keep_size_and_time_are_still_seen() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "a", "aaaa")?;
    commit(&mut ws, "base")?;
    let full = ws.root().join("a");
    let original = fs::metadata(&full)?.modified()?;
    for text in ["bbbb", "cccc", "dddd"] {
        fs::write(&full, text)?;
        fs::File::options().write(true).open(&full)?.set_modified(original)?;
        assert_eq!(ws.status()?.modified, vec![path("a")?], "{text}");
    }
    Ok(())
}

#[test]
fn files_that_cannot_be_tracked_stop_the_commit() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "ok", "ok\n")?;
    std::os::unix::fs::symlink("/etc/passwd", ws.root().join("escape"))?;
    assert_eq!(ws.status()?.untrackable, ["escape"]);
    assert!(matches!(
        ws.commit(CommitOptions::new("x", 1)),
        Err(WorkspaceError::Untrackable(_))
    ));
    write(&ws, ".oakignore", "escape\n")?;
    commit(&mut ws, "x")?;
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> TestResult {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

#[test]
fn an_interrupted_command_finishes_from_any_point() -> TestResult {
    let (dir, mut ws) = new_workspace()?;
    for n in 0..6 {
        write(&ws, &format!("f{n}"), "old\n")?;
    }
    write(&ws, "node", "file\n")?;
    commit(&mut ws, "old")?;
    ws.switch("next", true, 1, false)?;
    fs::remove_file(ws.root().join("node"))?;
    write(&ws, "node/child", "child\n")?;
    for n in 0..4 {
        write(&ws, &format!("f{n}"), "new\n")?;
    }
    fs::remove_file(ws.root().join("f5"))?;
    commit(&mut ws, "new")?;
    let next = on_disk(ws.root())?;
    ws.switch("main", false, 1, false)?;
    let main = on_disk(ws.root())?;
    drop(ws);

    let donor = tempfile::tempdir()?;
    copy_tree(dir.path(), donor.path())?;
    let mut other = Workspace::open(donor.path())?;
    other.switch("next", false, 1, false)?;
    let log = other.operations()?;
    let operation = log.operations.last().ok_or("no operation was logged")?;
    let journal = serde_json::json!({ "operation": operation, "effect": "Append" });

    let steps: Vec<(&str, Option<&str>)> = vec![
        ("f5", None),
        ("node", None),
        ("f0", Some("new\n")),
        ("f1", Some("new\n")),
        ("f2", Some("new\n")),
        ("f3", Some("new\n")),
        ("node/child", Some("child\n")),
    ];
    for done in 0..=steps.len() {
        let trial = tempfile::tempdir()?;
        copy_tree(dir.path(), trial.path())?;
        fs::write(trial.path().join(".oak/journal.json"), journal.to_string())?;
        fs::create_dir_all(trial.path().join(".oak/tmp"))?;
        fs::write(trial.path().join(".oak/tmp/0"), "half")?;
        for (file, text) in &steps[..done] {
            let full: PathBuf = trial.path().join(file);
            match text {
                Some(text) => {
                    fs::create_dir_all(full.parent().ok_or("no parent")?)?;
                    fs::write(full, text)?;
                }
                None => fs::remove_file(full)?,
            }
        }
        let resumed = Workspace::open(trial.path())?;
        assert_eq!(on_disk(trial.path())?, next, "after {done} steps");
        assert_eq!(resumed.state().active_branch, "heads/next");
        assert!(resumed.status()?.is_clean());
        drop(resumed);
        let mut resumed = Workspace::open(trial.path())?;
        resumed.undo(3)?;
        assert_eq!(on_disk(trial.path())?, main);
    }

    let trial = tempfile::tempdir()?;
    copy_tree(dir.path(), trial.path())?;
    fs::write(trial.path().join(".oak/journal.json"), journal.to_string())?;
    fs::write(trial.path().join("f0"), "typed after the crash\n")?;
    let resumed = Workspace::open(trial.path())?;
    assert_eq!(resumed.preserved_edits(), [path("f0")?]);
    assert_eq!(read(&resumed, "f0")?, "typed after the crash\n");
    assert_eq!(resumed.status()?.modified, vec![path("f0")?]);
    Ok(())
}

#[test]
fn work_that_is_already_there_is_not_joined_twice() -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    forked(&mut ws)?;
    let base = ws.require_head()?;
    let same = |ws: &mut Workspace| -> TestResult {
        let (before, log) = (on_disk(ws.root())?, ws.operations()?.operations.len());
        for report in [ws.merge("main", None, NOW)?, ws.rebase("main", NOW)?] {
            assert_eq!(report.result, IntegrationResult::AlreadyUpToDate);
        }
        assert_eq!((on_disk(ws.root())?, ws.operations()?.operations.len()), (before, log));
        Ok(())
    };
    same(&mut ws)?;
    let report = ws.rebase("feature", NOW)?;
    assert_eq!(report.result, IntegrationResult::FastForwarded);
    let ahead = on_disk(ws.root())?;
    assert_eq!(read(&ws, "feature-file")?, "f\n");
    same(&mut ws)?;
    ws.undo(2)?;
    assert_eq!(ws.require_head()?, base);
    let report = ws.merge("feature", None, NOW)?;
    assert_eq!(report.result, IntegrationResult::FastForwarded);
    assert_eq!(on_disk(ws.root())?, ahead);
    ws.switch("feature", false, 3, false)?;
    same(&mut ws)
}

#[test]
fn thousands_of_files_change_together() -> TestResult {
    const FILES: usize = 2_500;
    let (_dir, mut ws) = new_workspace()?;
    write(&ws, "kept", "kept\n")?;
    commit(&mut ws, "base")?;
    let small = on_disk(ws.root())?;
    ws.switch("wide", true, 1, false)?;
    for n in 0..FILES {
        write(&ws, &format!("d{}/f{n}", n % 7), &format!("{n}\n"))?;
    }
    commit(&mut ws, "wide")?;
    let wide = on_disk(ws.root())?;
    assert!(wide.len() > FILES);
    for _ in 0..2 {
        ws.switch("main", false, 1, false)?;
        assert_eq!(on_disk(ws.root())?, small);
        assert!(ws.status()?.is_clean());
        ws.switch("wide", false, 1, false)?;
        assert_eq!(on_disk(ws.root())?, wide);
        assert!(ws.status()?.is_clean());
    }
    Ok(())
}

#[derive(Debug, Clone)]
enum Step {
    Write(String, u8),
    Delete(String),
    Commit,
    Switch(u8),
    Branch(u8),
    Merge(u8),
    Rebase(u8),
    CherryPick(u8),
    Revert,
    Restore(String, Option<u8>),
    Tidy,
    Stash,
    Unstash,
    Abort,
    Undo,
    Redo,
}

fn step() -> impl Strategy<Value = Step> {
    let file = || prop::sample::select(vec!["a", "b", "d/x", "d/y", "d"]).prop_map(str::to_owned);
    prop_oneof![
        6 => (file(), 0u8..4).prop_map(|(f, v)| Step::Write(f, v)),
        2 => file().prop_map(Step::Delete),
        4 => Just(Step::Commit),
        3 => (0u8..3).prop_map(Step::Switch),
        2 => (0u8..3).prop_map(Step::Branch),
        2 => (0u8..3).prop_map(Step::Merge),
        2 => (0u8..3).prop_map(Step::Rebase),
        1 => (0u8..3).prop_map(Step::CherryPick),
        1 => Just(Step::Revert),
        2 => (file(), prop::option::of(0u8..3)).prop_map(|(f, from)| Step::Restore(f, from)),
        1 => Just(Step::Tidy),
        1 => Just(Step::Stash),
        1 => Just(Step::Unstash),
        1 => Just(Step::Abort),
        2 => Just(Step::Undo),
        1 => Just(Step::Redo),
    ]
}

fn saved_somewhere(ws: &Workspace, content: &[u8]) -> bool {
    let (id, _) = ws.cas().encode_blob(content);
    ws.cas().contains(&id)
}

fn run_steps(steps: &[Step]) -> TestResult {
    let (_dir, mut ws) = new_workspace()?;
    for step in steps {
        let before = on_disk(ws.root())?;
        let head_before = ws.current_head()?;
        let outcome: Result<(), WorkspaceError> = match step {
            Step::Write(file, value) => {
                let full = ws.root().join(file);
                if !full.is_dir() && full.parent().is_none_or(|p| !p.is_file()) {
                    write(&ws, file, &format!("{value}\n"))?;
                }
                continue;
            }
            Step::Delete(file) => {
                let full = ws.root().join(file);
                if full.is_file() {
                    fs::remove_file(full)?;
                }
                continue;
            }
            Step::Commit => ws.commit(CommitOptions::new("c", 1)).map(drop),
            Step::Switch(n) => ws.switch(&format!("b{n}"), false, 1, false).map(drop),
            Step::Branch(n) => ws.create_branch(&format!("b{n}"), None, 1, false).map(drop),
            Step::Merge(n) => ws.merge(&format!("b{n}"), None, NOW).map(drop),
            Step::Rebase(n) => ws.rebase(&format!("b{n}"), NOW).map(drop),
            Step::CherryPick(n) => ws.cherry_pick(&[&format!("b{n}")], NOW).map(drop),
            Step::Revert => ws.revert("HEAD", NOW).map(drop),
            Step::Restore(file, from) => {
                let from = from.map(|n| format!("b{n}"));
                ws.restore(&[path(file)?], from.as_deref(), 1, false).map(drop)
            }
            Step::Tidy => ws.tidy(LATER).map(drop),
            Step::Stash => ws.stash("s", 1, false).map(drop),
            Step::Unstash => ws.unstash(None, NOW).map(drop),
            Step::Abort => ws.abort_operation(1, false).map(drop),
            Step::Undo => ws.undo(1).map(drop),
            Step::Redo => ws.redo(1).map(drop),
        };
        let after = on_disk(ws.root())?;
        assert!(ws.preserved_edits().is_empty(), "{step:?}");
        match outcome {
            Ok(()) => {
                for (file, content) in &before {
                    if after.get(file) != Some(content) {
                        assert!(saved_somewhere(&ws, content), "{step:?} lost {file}");
                    }
                }
            }
            Err(error) => {
                assert_eq!(before, after, "{step:?} failed with {error} but changed files");
                assert_eq!(head_before, ws.current_head()?);
                assert!(
                    !matches!(
                        error,
                        WorkspaceError::Io { .. }
                            | WorkspaceError::Corrupt(_)
                            | WorkspaceError::Storage(_)
                            | WorkspaceError::Derive(_)
                    ),
                    "{step:?}: {error}"
                );
            }
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, max_shrink_iters: 200, ..ProptestConfig::default() })]

    #[test]
    fn no_sequence_of_commands_loses_content(steps in prop::collection::vec(step(), 1..30)) {
        if let Err(error) = run_steps(&steps) {
            return Err(TestCaseError::fail(error.to_string()));
        }
    }
}
