use super::integrated;
use crate::args::{BisectDo, Side};
use crate::error::{CliError, Done, usage};
use crate::output::{Exit, Report, tell};
use crate::session::{Desk, Session};
use crate::text;
use base64::Engine;
use oaktree_client::now_ns;
use oaktree_core::RepoPath;
use oaktree_crypto::ObjectId;
use oaktree_derive::BlameArtifact;
use oaktree_merge::BisectStep;
use oaktree_platform::browse::LogEntry;
use oaktree_platform::operation::Page;
use oaktree_workspace::{BisectMark, ChangesetSummary, Resolution, WorkspaceError};
use serde_json::json;
use std::fmt::Write;
use std::process::{Command, Stdio};

const LOG_PAGE: usize = 1000;
const CANT_TEST: i32 = 125;

fn one_path(session: &Session, desk: &Desk, given: &str) -> Done<RepoPath> {
    match session.repo_path(desk.ws.root(), given)? {
        Some(path) => Ok(path),
        None => usage(format!("{given} is a folder; name a file")),
    }
}

pub fn merge(session: &Session, source: &str, message: Option<&str>) -> Done<Report> {
    let mut desk = session.desk()?;
    let from = desk.find(source)?;
    let named = format!("Merge {source}");
    let message = message.or_else(|| (from != source).then_some(named.as_str()));
    let (ws, act) = desk.split();
    let report = integrated("merge", &ws.merge(&from, message, act)?)?;
    Ok(desk.finish(session, report))
}

pub fn rebase(session: &Session, onto: &str) -> Done<Report> {
    let mut desk = session.desk()?;
    let onto = desk.find(onto)?;
    let (ws, act) = desk.split();
    let report = integrated("rebase", &ws.rebase(&onto, act)?)?;
    Ok(desk.finish(session, report))
}

pub fn cherry_pick(session: &Session, revisions: &[String]) -> Done<Report> {
    let mut desk = session.desk()?;
    let found: Vec<String> = revisions.iter().map(|one| desk.find(one)).collect::<Done<_>>()?;
    let names: Vec<&str> = found.iter().map(String::as_str).collect();
    let (ws, act) = desk.split();
    let report = integrated("cherry-pick", &ws.cherry_pick(&names, act)?)?;
    Ok(desk.finish(session, report))
}

pub fn revert(session: &Session, revision: &str) -> Done<Report> {
    let mut desk = session.desk()?;
    let revision = desk.find(revision)?;
    let (ws, act) = desk.split();
    let report = integrated("revert", &ws.revert(&revision, act)?)?;
    Ok(desk.finish(session, report))
}

pub fn resolve(session: &Session, given: &[String], side: &Side) -> Done<Report> {
    let mut desk = session.desk()?;
    let pending = desk.ws.state().pending.clone().ok_or(WorkspaceError::NoOperationInProgress)?;
    if given.is_empty() {
        let left: Vec<_> = pending
            .conflicts
            .iter()
            .filter(|conflict| pending.unresolved.contains(conflict.path()))
            .cloned()
            .collect();
        let text = if left.is_empty() {
            format!("every conflict of the {} is resolved", pending.command)
        } else {
            text::conflicts(&left)
        };
        let result = json!({
            "operation": pending.command,
            "unresolved": pending.unresolved,
            "conflicts": left,
        });
        let report = Report::new(&result, text)?;
        return Ok(if left.is_empty() {
            report.then("oak continue")
        } else {
            report.then("edit the files, then: oak resolve <path>").then("oak resolve <path> --mine")
        });
    }
    let how = match (side.mine, side.theirs) {
        (true, _) => Resolution::Mine,
        (_, true) => Resolution::Theirs,
        _ => Resolution::Working,
    };
    let wanted = session.repo_paths(desk.ws.root(), given)?;
    let chosen: Vec<RepoPath> = pending
        .entries
        .iter()
        .map(|entry| entry.path.clone())
        .filter(|path| wanted.is_empty() || wanted.iter().any(|one| path.matches_prefix(one)))
        .collect();
    if chosen.is_empty() {
        return Err(CliError::Failed(format!("{} has no conflict", given.join(", "))));
    }
    let mut left = Vec::new();
    for path in &chosen {
        left = desk.ws.resolve(path, how, now_ns(), session.global.dry_run)?;
    }
    let text = format!(
        "resolved {}; {} left",
        text::plural(chosen.len(), "file"),
        text::plural(left.len(), "conflict")
    );
    let report = Report::new(&json!({ "resolved": chosen, "unresolved": left }), text)?
        .then(if left.is_empty() { "oak continue" } else { "oak resolve" });
    Ok(desk.finish(session, report))
}

pub fn go_on(session: &Session, message: Option<&str>) -> Done<Report> {
    let mut desk = session.desk()?;
    let command = desk.ws.state().pending.as_ref().map(|pending| pending.command.clone());
    let (ws, act) = desk.split();
    let outcome = ws.continue_operation(message, act)?;
    let report = integrated(&command.unwrap_or_default(), &outcome)?;
    Ok(desk.finish(session, report))
}

pub fn abort(session: &Session) -> Done<Report> {
    let mut desk = session.desk()?;
    let back_at = desk.ws.abort_operation(now_ns(), session.global.dry_run)?;
    let text = format!("gave up; back at {}", text::short(&back_at));
    let report = Report::new(&json!({ "change": back_at }), text)?;
    Ok(desk.finish(session, report))
}

fn next_test(step: Option<&BisectStep>) -> Done<Report> {
    let text = match step {
        None => "mark at least one good and one bad change".to_string(),
        Some(BisectStep::Test { changeset, suspects }) => {
            format!("test {}; {} left", text::short(changeset), text::plural(*suspects, "suspect"))
        }
        Some(BisectStep::Found(id)) => format!("{id} broke it"),
        Some(BisectStep::OnlySkippedLeft(ids)) => {
            let ids: Vec<String> = ids.iter().map(text::short).collect();
            format!("one of these broke it, but they were all skipped: {}", ids.join(", "))
        }
    };
    let result = match step {
        None => json!({ "status": "needs_marks" }),
        Some(BisectStep::Test { changeset, suspects }) => {
            json!({ "status": "test", "change": changeset, "suspects": suspects })
        }
        Some(BisectStep::Found(id)) => json!({ "status": "found", "change": id }),
        Some(BisectStep::OnlySkippedLeft(ids)) => json!({ "status": "only_skipped", "changes": ids }),
    };
    let report = Report::new(&result, text)?;
    Ok(match step {
        Some(BisectStep::Found(id)) => report.then(format!("oak show {id}")).then("oak bisect reset"),
        Some(BisectStep::OnlySkippedLeft(_)) => report.then("oak bisect reset"),
        _ => report.then("oak bisect good").then("oak bisect bad"),
    })
}

fn test_with(session: &Session, desk: &mut Desk, command: &[String]) -> Done<Report> {
    session.for_real("bisect run")?;
    let (program, arguments) = command
        .split_first()
        .ok_or_else(|| CliError::Usage("bisect run needs a command".to_string()))?;
    loop {
        let status = Command::new(program)
            .args(arguments)
            .current_dir(desk.ws.root())
            .stdin(Stdio::null())
            .stdout(std::io::stderr())
            .status()
            .map_err(|error| CliError::File(program.clone(), error))?;
        let mark = match status.code() {
            Some(0) => BisectMark::Good,
            Some(CANT_TEST) => BisectMark::Skip,
            Some(code) if code < 126 => BisectMark::Bad,
            _ => {
                return Err(CliError::Failed(format!("'{program}' could not run to its end: {status}")));
            }
        };
        let at = desk.ws.require_head()?;
        tell(&format!("{} is {}", text::short(&at), format!("{mark:?}").to_lowercase()));
        let step = desk.ws.bisect_mark(mark, None, now_ns(), false)?;
        if !matches!(step, Some(BisectStep::Test { .. })) {
            return next_test(step.as_ref());
        }
    }
}

pub fn bisect(session: &Session, action: BisectDo) -> Done<Report> {
    let mut desk = session.desk()?;
    let dry_run = session.global.dry_run;
    let (mark, revision) = match action {
        BisectDo::Good { revision } => (BisectMark::Good, revision),
        BisectDo::Bad { revision } => (BisectMark::Bad, revision),
        BisectDo::Skip { revision } => (BisectMark::Skip, revision),
        BisectDo::Run { command } => return test_with(session, &mut desk, &command),
        BisectDo::Reset => {
            let at = desk.ws.bisect_reset(now_ns(), dry_run)?;
            let report = Report::new(&json!({ "change": at }), "went back to where you started")?;
            return Ok(desk.finish(session, report));
        }
    };
    let revision = revision.map(|one| desk.find(&one)).transpose()?;
    let step = desk.ws.bisect_mark(mark, revision.as_deref(), now_ns(), dry_run)?;
    Ok(desk.finish(session, next_test(step.as_ref())?))
}

pub fn diff(
    session: &Session,
    from: Option<String>,
    to: Option<String>,
    paths: &[String],
    context: usize,
    names: bool,
) -> Done<Report> {
    let desk = session.desk()?;
    let from = from.map(|one| desk.find(&one)).transpose()?;
    let to = to.map(|one| desk.find(&one)).transpose()?;
    let wanted = session.repo_paths(desk.ws.root(), paths)?;
    let mut changes = desk.ws.diff(from.as_deref(), to.as_deref(), context)?;
    changes.retain(|file| wanted.is_empty() || wanted.iter().any(|one| file.path.matches_prefix(one)));
    if names {
        let listed: Vec<_> = changes
            .iter()
            .map(|file| json!({ "path": file.path, "status": file.status }))
            .collect();
        return Ok(Report::new(&listed, text::names(&changes))?);
    }
    Ok(Report::new(&changes, text::diff(&changes))?)
}

fn published(desk: &Desk, id: &ObjectId) -> Done<bool> {
    Ok(desk.remote.is_some() && desk.ws.is_published(id)?)
}

fn log_on_server(
    desk: &Desk,
    tip: &ObjectId,
    path: &RepoPath,
    follow: bool,
    limit: usize,
) -> Done<Vec<ChangesetSummary>> {
    if follow {
        let input = json!({
            "revision": tip, "path": path, "follow": true, "limit": limit.min(LOG_PAGE),
        });
        let page: Page<LogEntry> = desk.connected()?.ask("change.log", input)?;
        return Ok(page.items.into_iter().map(summary_of).collect());
    }
    let remote = desk.connected()?;
    let mut found = Vec::new();
    let mut after: Option<String> = None;
    while found.len() < limit {
        let input = json!({
            "revision": tip,
            "path": path,
            "after": after,
            "limit": (limit - found.len()).min(LOG_PAGE),
        });
        let page: Page<LogEntry> = remote.ask("change.log", input)?;
        found.extend(page.items.into_iter().map(summary_of));
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    Ok(found)
}

fn summary_of(entry: LogEntry) -> ChangesetSummary {
    ChangesetSummary {
        id: entry.id,
        parents: entry.parents,
        author: entry.author,
        timestamp_ns: entry.timestamp_ns,
        message: entry.message,
        touched_paths: entry.files,
        signed_post_quantum: true,
    }
}

pub fn log(
    session: &Session,
    revision: Option<String>,
    path: Option<String>,
    follow: bool,
    limit: usize,
) -> Done<Report> {
    let desk = session.desk()?;
    let revision = revision.map(|one| desk.find(&one)).transpose()?;
    let path = path.map(|path| one_path(session, &desk, &path)).transpose()?;
    let changes = match (&path, desk.ws.current_head()?) {
        (Some(path), Some(head)) => {
            let tip = match &revision {
                Some(revision) => desk.ws.resolve_revision(revision)?,
                None => head,
            };
            if published(&desk, &tip)? {
                log_on_server(&desk, &tip, path, follow, limit)?
            } else {
                desk.ws.log(revision.as_deref(), Some((path, follow)), limit)?
            }
        }
        _ => desk.ws.log(revision.as_deref(), path.as_ref().map(|path| (path, follow)), limit)?,
    };
    let text = if changes.is_empty() { "no changes".to_string() } else { text::log(&changes) };
    let report = Report::new(&changes, text)?;
    Ok(match changes.last().filter(|last| changes.len() == limit && !last.parents.is_empty()) {
        Some(last) if path.is_none() => report.then(format!("oak log {}~1", text::short(&last.id))),
        _ => report,
    })
}

pub fn show(session: &Session, revision: &str, file: Option<String>, context: usize) -> Done<Report> {
    let desk = session.desk()?;
    let id = desk.find_id(revision)?.to_hex();
    if let Some(file) = file {
        let path = one_path(session, &desk, &file)?;
        let bytes = desk.ws.read_file(&id, &path)?;
        let text = String::from_utf8(bytes.clone()).ok();
        let base64 = text
            .is_none()
            .then(|| base64::engine::general_purpose::STANDARD.encode(&bytes));
        let result = json!({ "path": path, "size": bytes.len(), "text": text, "base64": base64 });
        return Ok(Report {
            raw: Some(bytes),
            ..Report::new(&result, "")?
        });
    }
    let (summary, files) = desk.ws.show(&id, context)?;
    let text = format!("{}\n{}", text::change(&summary), text::diff(&files));
    Ok(Report::new(&json!({ "change": summary, "files": files }), text)?)
}

pub fn blame(session: &Session, path: &str, revision: Option<String>) -> Done<Report> {
    let desk = session.desk()?;
    let path = one_path(session, &desk, path)?;
    let id = desk.find_id(revision.as_deref().unwrap_or("HEAD"))?;
    let found: BlameArtifact = if published(&desk, &id)? {
        desk.connected()?.ask("file.blame", json!({ "revision": id, "path": path }))?
    } else {
        desk.ws.blame(Some(&id.to_hex()), &path)?
    };
    let contents = desk.ws.read_file(&id.to_hex(), &path)?;
    Ok(Report::new(&found, text::blame(&found, &contents))?)
}

pub fn search(
    session: &Session,
    query: &str,
    revision: Option<String>,
    paths: &[String],
    limit: usize,
) -> Done<Report> {
    let desk = session.desk()?;
    let revision = revision.map(|one| desk.find(&one)).transpose()?;
    let paths = session.repo_paths(desk.ws.root(), paths)?;
    let hits = desk.ws.search(revision.as_deref(), query, &paths, limit)?;
    let mut text = String::new();
    for hit in &hits {
        let _ = writeln!(text, "{}:{}:{}: {}", hit.path, hit.line_number, hit.column, hit.line_text);
    }
    if hits.is_empty() {
        text.push_str("nothing found");
        return Ok(Report::new(&hits, text)?.exiting(Exit::Fine));
    }
    Ok(Report::new(&hits, text)?)
}
