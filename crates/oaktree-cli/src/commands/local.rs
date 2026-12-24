use crate::args::StashDo;
use crate::error::{CliError, Done};
use crate::home::helper;
use crate::output::{Exit, Report};
use crate::session::{Desk, Session};
use crate::text;
use oaktree_client::{now_ns, time_text};
use oaktree_client::remote::Remote;
use oaktree_crypto::ObjectId;
use oaktree_platform::operation::Page;
use oaktree_platform::pipeline_spec::{PROJECT_FILE, ProjectFile};
use oaktree_platform::refs::RefInfo;
use oaktree_workspace::{CommitOptions, HydrationMode, Workspace, WorkspaceError, tag_ref};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};

pub fn init(session: &Session, dir: &Path, branch: &str, author: Option<String>) -> Done<Report> {
    let root = if dir == Path::new(".") { session.dir()? } else { session.dir()?.join(dir) };
    let author = match author {
        Some(author) => author,
        None => session.own_name()?,
    };
    let (made, created) = Workspace::init(&root, &author, branch, session.global.dry_run)?;
    let files = match &made {
        Some(workspace) => workspace.status()?.added.len(),
        None => 0,
    };
    let result = json!({
        "root": root,
        "branch": branch,
        "author": author,
        "created": created,
        "files_to_commit": files,
    });
    let text = match made {
        Some(_) => format!(
            "started a workspace in {} on {branch}; {} to commit",
            root.display(),
            text::plural(files, "file")
        ),
        None => format!("would start a workspace in {} on {branch}", root.display()),
    };
    Ok(Report::new(&result, text)?.then("oak commit -m <message>"))
}

pub fn status(session: &Session) -> Done<Report> {
    let desk = session.desk()?;
    let status = desk.ws.status()?;
    let waiting = desk.ws.waiting_to_land()?;
    let connected = desk.remote.is_some();
    let mut result = serde_json::to_value(&status)?;
    if let Value::Object(fields) = &mut result {
        fields.insert("waiting_to_land".to_string(), json!(waiting));
        fields.insert("remote".to_string(), json!(desk.ws.config().remote));
    }
    let report = Report {
        result,
        text: text::status(&status, waiting, connected),
        ..Report::default()
    };
    Ok(if status.in_progress.is_some() {
        if status.unresolved.is_empty() {
            report.then("oak continue")
        } else {
            report.then("edit the files, then: oak resolve <path>").then("oak abort")
        }
    } else if !status.is_clean() {
        report.then("oak commit -m <message>")
    } else if waiting > 0 && connected {
        report.then("oak land").then("oak propose")
    } else if waiting > 0 {
        report.then("oak connect <org>/<repo> --create")
    } else {
        report
    })
}

pub fn project_file_problem(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join(PROJECT_FILE)).ok()?;
    ProjectFile::parse(&text).err().map(|error| error.to_string())
}

pub fn commit(
    session: &Session,
    message: &str,
    paths: &[String],
    allow_empty: bool,
    helpers: &[PathBuf],
) -> Done<Report> {
    let helpers = helpers.iter().map(|dir| helper(dir)).collect::<Done<Vec<_>>>()?;
    let mut desk = session.desk()?;
    let paths = session.repo_paths(desk.ws.root(), paths)?;
    let (ws, act) = desk.split();
    let report = ws.commit(CommitOptions {
        helpers: &helpers,
        message,
        paths: &paths,
        allow_empty,
        signer: act.signer,
        timestamp_ns: act.timestamp_ns,
        dry_run: act.dry_run,
    })?;
    let place = match &report.branch {
        Some(name) => format!("on {}", text::branch(name)),
        None => "on no branch".to_string(),
    };
    let text = format!(
        "committed {} {place} as {}{}",
        text::plural(report.mutated_files, "file"),
        text::short(&report.changeset_id),
        if report.signed_post_quantum { "" } else { " (unsigned: not signed in)" },
    );
    let mut done = Report::new(&report, text)?;
    if desk.remote.is_none() {
        done = desk.tidied(session, done);
    }
    if let Some(problem) = project_file_problem(desk.ws.root()) {
        done.text = format!("{}\nno pipeline can run: {problem}", done.text);
        done.result["project_file_problem"] = json!(problem);
        done = done.then("oak guide pipelines");
    }
    if report.branch.is_none() {
        return Ok(desk.finish(session, done.then("oak switch -c <branch>, to keep this work on a branch")));
    }
    let step = if desk.remote.is_some() { "oak land" } else { "oak connect <org>/<repo> --create" };
    Ok(desk.finish(session, done.then(step)))
}

fn refs(desk: &Desk, prefix: &str) -> Done<Vec<(String, ObjectId)>> {
    let mut found = desk.ws.list_refs(prefix)?;
    found.retain(|(name, _)| name.starts_with(prefix));
    Ok(found)
}

fn list_branches(desk: &Desk, active: Option<&str>) -> Done<Report> {
    let found = refs(desk, "heads/")?;
    let mut text = String::new();
    let mut items = Vec::new();
    for (name, id) in &found {
        let is_active = active == Some(name.as_str());
        let mark = if is_active { '*' } else { ' ' };
        let shown = text::branch(name);
        let _ = writeln!(text, "{mark} {}  {shown}", text::short(id));
        items.push(json!({ "name": shown, "change": id, "current": is_active }));
    }
    if found.is_empty() {
        text.push_str("none");
    }
    Ok(Report::new(&items, text)?)
}

pub fn branch(
    session: &Session,
    name: Option<String>,
    at: Option<String>,
    rename_to: Option<String>,
    delete: Option<bool>,
) -> Done<Report> {
    let mut desk = session.desk()?;
    let dry_run = session.global.dry_run;
    let Some(name) = name else {
        let state = desk.ws.state();
        let active = state.detached_at.is_none().then(|| state.active_branch.clone());
        return list_branches(&desk, active.as_deref());
    };
    let report = if let Some(force) = delete {
        let was = desk.ws.delete_branch(&name, force, now_ns(), dry_run)?;
        let text = format!("deleted branch {name}, which was at {}", text::short(&was));
        Report::new(&json!({ "deleted": name, "change": was }), text)?
    } else if let Some(new) = rename_to {
        desk.ws.rename_branch(&name, &new, now_ns(), dry_run)?;
        Report::new(&json!({ "from": name, "to": new }), format!("renamed {name} to {new}"))?
    } else {
        let at = at.map(|at| desk.find(&at)).transpose()?;
        let (_, id) = desk.ws.create_branch(&name, at.as_deref(), now_ns(), dry_run)?;
        let text = format!("created branch {name} at {}", text::short(&id));
        Report::new(&json!({ "name": name, "change": id }), text)?.then(format!("oak switch {name}"))
    };
    Ok(desk.finish(session, report))
}

fn tags_on_server(remote: &Remote) -> Done<BTreeMap<String, ObjectId>> {
    let mut found = BTreeMap::new();
    let mut after = None;
    loop {
        let page: Page<RefInfo> =
            remote.ask("ref.list", json!({ "prefix": "tags/", "after": after }))?;
        found.extend(page.items.into_iter().map(|one| (text::branch(&one.name).to_string(), one.target)));
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(found),
        }
    }
}

fn list_tags(desk: &Desk) -> Done<Report> {
    let own: BTreeMap<String, ObjectId> = refs(desk, "tags/")?
        .into_iter()
        .map(|(name, id)| (text::branch(&name).to_string(), id))
        .collect();
    let there = desk.remote.as_deref().map(tags_on_server).transpose();
    let (there, unknown) = match there {
        Ok(there) => (there, None),
        Err(error) => (None, Some(error.to_string())),
    };
    let names: BTreeSet<&String> = own.keys().chain(there.iter().flat_map(BTreeMap::keys)).collect();
    let mut text = String::new();
    let mut items = Vec::new();
    for name in names {
        let on_server = there.as_ref().map(|there| there.get(name));
        let (id, note) = match (own.get(name), on_server) {
            (Some(id), Some(None)) => (id, "  (only here)"),
            (Some(id), Some(Some(other))) if id != other => (id, "  (another change on the server)"),
            (Some(id), _) => (id, ""),
            (None, Some(Some(id))) => (id, "  (only on the server)"),
            (None, _) => continue,
        };
        let _ = writeln!(text, "  {}  {name}{note}", text::short(id));
        items.push(json!({
            "name": name,
            "change": id,
            "here": own.contains_key(name),
            "on_server": on_server.map(|found| found.is_some()),
        }));
    }
    if items.is_empty() {
        text.push_str("none\n");
    }
    if let Some(why) = unknown {
        let _ = writeln!(text, "the server's tags are missing here: {why}");
    }
    Ok(Report::new(&items, text)?)
}

fn share_tag(session: &Session, desk: &Desk, name: &str, id: &ObjectId) -> Done<Report> {
    let input = json!({ "name": tag_ref(name), "target": id });
    let dry_run = session.global.dry_run;
    let _: Value = desk.connected()?.try_out("ref.set", input, dry_run).map_err(|error| {
        let error = CliError::from(error);
        if error.status() == Some(404) { error.advise("oak land, so that the server has the change") } else { error }
    })?;
    let text = format!("tagged {} as {name}, here and on the server", text::short(id));
    Ok(Report::new(&json!({ "name": name, "change": id, "shared": true }), text)?)
}

pub fn tag(
    session: &Session,
    name: Option<String>,
    at: Option<String>,
    delete: bool,
    share: bool,
) -> Done<Report> {
    let mut desk = session.desk()?;
    let dry_run = session.global.dry_run;
    let Some(name) = name else {
        return list_tags(&desk);
    };
    let name = text::branch(&tag_ref(&name)).to_string();
    if delete {
        let was = desk.ws.delete_tag(&name, now_ns(), dry_run)?;
        let text = format!("deleted tag {name}, which was at {}", text::short(&was));
        let report = Report::new(&json!({ "deleted": name, "change": was }), text)?;
        return Ok(desk.finish(session, report));
    }
    let held = desk.ws.get_ref(&tag_ref(&name))?;
    let id = match held.filter(|_| share && at.is_none()) {
        Some(id) => id,
        None => {
            let at = at.map(|at| desk.find(&at)).transpose()?;
            desk.ws.create_tag(&name, at.as_deref(), now_ns(), dry_run)?.1
        }
    };
    let report = if share {
        share_tag(session, &desk, &name, &id)?
    } else {
        let text = format!("tagged {} as {name}", text::short(&id));
        let report = Report::new(&json!({ "name": name, "change": id, "shared": false }), text)?;
        if desk.remote.is_some() { report.then(format!("oak tag {name} --share")) } else { report }
    };
    Ok(desk.finish(session, report))
}

pub fn switch(session: &Session, target: &str, create: bool) -> Done<Report> {
    let mut desk = session.desk()?;
    let dry_run = session.global.dry_run;
    let target = target.strip_prefix("heads/").unwrap_or(target);
    let left = desk.ws.state().detached_at.filter(|_| !create);
    let mut there = target.to_string();
    if !create && target != text::branch(&desk.ws.state().active_branch) {
        there = desk.find(target)?;
        let is_remote_branch = desk
            .ws
            .get_ref(&format!("remote/heads/{target}"))
            .is_ok_and(|found| found.is_some());
        if there != target && is_remote_branch {
            if dry_run {
                let result = json!({ "branch": target, "change": there });
                return Ok(Report::new(&result, format!("would switch to {target}"))?);
            }
            desk.ws.create_branch(target, Some(&there), now_ns(), false)?;
            there = target.to_string();
        }
    }
    let at = desk.ws.switch(&there, create, now_ns(), dry_run)?;
    let state = desk.ws.state();
    let detached = state.detached_at.is_some();
    let place = if detached {
        "a detached change; use 'oak switch -c <branch>' to keep work done here".to_string()
    } else {
        text::branch(&state.active_branch).to_string()
    };
    let id = at.as_ref().map(|id| format!(" at {}", text::short(id))).unwrap_or_default();
    let loose = match left.filter(|left| at.as_ref() != Some(left)) {
        Some(left) => desk.ws.on_no_branch(&left, None)?,
        None => Vec::new(),
    };
    let result = json!({
        "branch": (!detached).then(|| text::branch(&state.active_branch)),
        "change": at,
        "left_on_no_branch": loose,
    });
    let text = if dry_run {
        format!("switch to {target}{id}")
    } else {
        format!("now on {place}{id}")
    };
    let mut report = Report::new(&result, text)?;
    if let Some(last) = loose.last() {
        let count = text::plural(loose.len(), "change");
        report.text = format!("{}\n{count} left behind on no branch, up to {}", report.text, text::short(last));
        report = report.then(format!("oak branch <name> --at {}", text::short(last)));
    }
    Ok(desk.finish(session, report))
}

pub fn restore(session: &Session, paths: &[String], from: Option<String>) -> Done<Report> {
    let mut desk = session.desk()?;
    let paths = session.repo_paths(desk.ws.root(), paths)?;
    let from = from.map(|from| desk.find(&from)).transpose()?;
    let changed = desk.ws.restore(&paths, from.as_deref(), now_ns(), session.global.dry_run)?;
    let text = format!("restored {}", text::plural(changed.len(), "file"));
    let report = Report::new(&json!({ "restored": changed }), text)?;
    Ok(desk.finish(session, report.then("oak undo")))
}

pub fn stash(session: &Session, action: Option<StashDo>) -> Done<Report> {
    let mut desk = session.desk()?;
    let dry_run = session.global.dry_run;
    let action = action.unwrap_or_else(|| StashDo::Save {
        message: "work in progress".to_string(),
    });
    let report = match action {
        StashDo::Save { message } => {
            let entry = desk.ws.stash(&message, now_ns(), dry_run)?;
            let text = format!("put {} aside as {}", text::plural(entry.files, "file"), entry.name);
            Report::new(&entry, text)?.then("oak stash apply")
        }
        StashDo::List => {
            let entries = desk.ws.list_stashes()?;
            let mut text = String::new();
            for entry in &entries {
                let when = time_text(entry.timestamp_ns);
                let files = text::plural(entry.files, "file");
                let _ = writeln!(text, "{}  {when}  {files}  {}", entry.name, entry.message);
            }
            if entries.is_empty() {
                text.push_str("none");
            }
            return Ok(Report::new(&entries, text)?);
        }
        StashDo::Apply { name } => {
            let (ws, act) = desk.split();
            super::integrated("stash apply", &ws.unstash(name.as_deref(), act)?)?
        }
        StashDo::Drop { name } => {
            let was = desk.ws.drop_stash(&name, now_ns(), dry_run)?;
            let text = format!("deleted {name}, which was {}", text::short(&was));
            Report::new(&json!({ "deleted": name, "change": was }), text)?
        }
    };
    Ok(desk.finish(session, report))
}

pub fn undo(session: &Session, list: bool) -> Done<Report> {
    let mut desk = session.desk()?;
    let log = desk.ws.operations()?;
    if list {
        let mut text = String::new();
        for one in log.operations.iter().rev() {
            let mark = if one.undone { "  (undone)" } else { "" };
            let _ = writeln!(text, "{}  {}  {}{mark}", one.id, time_text(one.timestamp_ns), one.command);
        }
        return Ok(Report::new(&log.operations, text)?);
    }
    if session.global.dry_run {
        let last = log.operations.iter().rfind(|one| !one.undone).ok_or(WorkspaceError::NothingToUndo)?;
        return Ok(Report::new(last, format!("would undo: {}", last.command))?);
    }
    let head = desk.ws.current_head()?;
    let undone = desk.ws.undo(now_ns())?;
    let mut text = format!("undid: {}", undone.command);
    let mut steps = vec!["oak redo"];
    if let Some(head) = head.filter(|head| desk.ws.current_head().ok().flatten() != Some(*head))
        && desk.ws.is_published(&head)?
    {
        let _ = write!(text, "\nonly here: the server still has {}", text::short(&head));
        steps.push("to take a change back for everyone: oak revert <change>, then oak land");
    }
    Ok(steps.into_iter().fold(Report::new(&undone, text)?, Report::then))
}

pub fn redo(session: &Session) -> Done<Report> {
    session.for_real("redo")?;
    let done = session.desk()?.ws.redo(now_ns())?;
    Ok(Report::new(&done, format!("did again: {}", done.command))?)
}

pub fn sparse(session: &Session, paths: &[String], full: bool) -> Done<Report> {
    let mut desk = session.desk()?;
    if paths.is_empty() && !full {
        let cones = match &desk.ws.state().hydration {
            HydrationMode::Full => Vec::new(),
            HydrationMode::Sparse { cones } => cones.clone(),
        };
        let shown: Vec<String> = cones.iter().map(ToString::to_string).collect();
        let text = if shown.is_empty() { "everything is checked out".to_string() } else { shown.join("\n") };
        return Ok(Report::new(&json!({ "paths": cones }), text)?);
    }
    let cones = session.repo_paths(desk.ws.root(), paths)?;
    let count = desk.ws.set_sparse_cones(cones.clone(), now_ns(), session.global.dry_run)?;
    let text = format!("{} checked out", text::plural(count, "file"));
    let report = Report::new(&json!({ "paths": cones, "files": count }), text)?;
    Ok(desk.finish(session, report))
}

pub fn fsck(session: &Session) -> Done<Report> {
    let report = session.desk()?.ws.fsck();
    if report.is_intact() {
        return Ok(Report::new(&report, format!("{} are intact", text::plural(report.verified_objects, "object")))?);
    }
    let text = format!(
        "{} and {} are damaged",
        text::plural(report.damaged_objects.len(), "object"),
        text::plural(report.damaged_ranges.len(), "range")
    );
    Ok(Report::new(&report, text)?.exiting(Exit::Failed))
}
