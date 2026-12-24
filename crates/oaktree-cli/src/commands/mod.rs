mod account;
mod history;
mod local;
mod mounting;
mod online;
mod transfer;

use crate::args::Command;
use crate::error::Done;
use crate::output::{Exit, Report};
use crate::session::{Desk, Session};
use crate::{guide, server_ops, text};
use oaktree_workspace::IntegrationReport;
use serde_json::json;

fn integrated(verb: &str, report: &IntegrationReport) -> Done<Report> {
    let done = Report::new(report, text::outcome(verb, report))?;
    Ok(if report.is_clean() {
        done
    } else {
        done.exiting(Exit::NeedsAction)
            .then("edit the files, then: oak resolve <path>")
            .then("oak continue")
            .then("oak abort")
    })
}

impl Desk {
    fn finish(&self, session: &Session, report: Report) -> Report {
        if session.global.dry_run {
            Report {
                text: format!("dry run, nothing changed: {}", report.text),
                next: Vec::new(),
                ..report
            }
        } else {
            report
        }
    }
}

pub fn run(session: &Session, command: Command) -> Done<Report> {
    match command {
        Command::Init { dir, branch, author } => local::init(session, &dir, &branch, author),
        Command::Status => local::status(session),
        Command::Commit {
            message,
            paths,
            allow_empty,
            helpers,
        } => local::commit(session, &message, &paths, allow_empty, &helpers),
        Command::Branch {
            name,
            at,
            rename_to,
            delete,
            force,
        } => local::branch(session, name, at, rename_to, delete.then_some(force)),
        Command::Tag { name, at, delete } => local::tag(session, name, at, delete),
        Command::Switch { target, create } => local::switch(session, &target, create),
        Command::Restore { paths, from } => local::restore(session, &paths, from),
        Command::Stash { action } => local::stash(session, action),
        Command::Undo { list } => local::undo(session, list),
        Command::Redo => local::redo(session),
        Command::Sparse { paths, full } => local::sparse(session, &paths, full),
        Command::Fsck => local::fsck(session),
        Command::Merge { source, message } => history::merge(session, &source, message.as_deref()),
        Command::Rebase { onto } => history::rebase(session, &onto),
        Command::CherryPick { revisions } => history::cherry_pick(session, &revisions),
        Command::Revert { revision } => history::revert(session, &revision),
        Command::Resolve { paths, side } => history::resolve(session, &paths, &side),
        Command::Continue { message } => history::go_on(session, message.as_deref()),
        Command::Abort => history::abort(session),
        Command::Bisect { action } => history::bisect(session, action),
        Command::Diff {
            from,
            to,
            paths,
            context,
            names,
        } => history::diff(session, from, to, &paths, context, names),
        Command::Log {
            revision,
            path,
            follow,
            limit,
        } => history::log(session, revision, path, follow, limit),
        Command::Show {
            revision,
            file,
            context,
        } => history::show(session, &revision, file, context),
        Command::Blame { path, revision } => history::blame(session, &path, revision),
        Command::Search {
            query,
            revision,
            paths,
            limit,
        } => history::search(session, &query, revision, &paths, limit),
        Command::Clone {
            address,
            into,
            branch,
            only,
            virtual_files,
            trust,
        } => {
            let files = if virtual_files { online::Files::OnDemand } else { online::Files::Of(&only) };
            online::clone(session, &address, into, branch, files, &trust)
        }
        Command::Mount { dir, foreground } => mounting::mount(session, dir, foreground),
        Command::Unmount { dir } => mounting::unmount(session, dir),
        Command::Connect {
            address,
            create,
            visibility,
        } => online::connect(session, &address, create, visibility),
        Command::Sync => online::sync(session),
        Command::Land { onto } => online::land(session, onto),
        Command::Share => online::share(session),
        Command::Propose {
            title,
            description,
            onto,
            reviewers,
            draft,
            review,
        } => {
            let wanted = online::Proposal {
                title,
                description,
                onto,
                reviewers,
                draft,
                review,
            };
            online::propose(session, wanted)
        }
        Command::Watch {
            after,
            org,
            count,
            seconds,
        } => online::watch(session, after, org, count, seconds),
        Command::Login {
            address,
            label,
            sso,
            trust,
        } => account::login(session, address, label, sso, &trust),
        Command::Logout { force } => account::logout(session, force),
        Command::Register {
            name,
            address,
            code,
            display_name,
            trust,
        } => account::register(session, &name, address, code, display_name, &trust),
        Command::Recover {
            code,
            address,
            trust,
        } => account::recover(session, &code, address, &trust),
        Command::Whoami => account::whoami(session),
        Command::Agent {
            name,
            into,
            model,
            harness,
            ttl_seconds,
            everywhere,
        } => {
            let spec = json!({ "name": name, "model_id": model, "harness_id": harness });
            account::agent(session, spec, &into, ttl_seconds, everywhere)
        }
        Command::Cache {
            address,
            off,
            trust,
        } => account::cache(session, address, off, &trust),
        Command::Upload {
            tag,
            file,
            name,
            content_type,
        } => transfer::upload(session, &tag, &file, name, &content_type),
        Command::Download { tag, name, output } => transfer::download(session, &tag, &name, output),
        Command::Export { output } => transfer::export(session, &output),
        Command::Import { archive, org, name } => transfer::import(session, &archive, org, name),
        Command::Commands { words } => guide::find(&words),
        Command::Schema { command } => guide::schema(&command),
        Command::Guide { install } => guide::show(session, install),
        Command::Mcp => crate::mcp::serve(session),
        Command::OnServer(words) => server_ops::run(session, &words, None),
    }
}
