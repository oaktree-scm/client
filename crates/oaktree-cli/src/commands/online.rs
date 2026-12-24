use super::integrated;
use super::mounting::prepare;
use crate::args::Trust;
use crate::error::{CliError, Done, usage};
use crate::home::ServerHome;
use crate::output::{Exit, Report, print_line, printable};
use crate::session::{Session, Who};
use crate::text;
use oaktree_client::{Call, Client, Options, now_ns};
use oaktree_core::RepoPath;
use oaktree_platform::landing::LandReport;
use oaktree_platform::repos::Repo;
use oaktree_platform::reviews::Review;
use oaktree_workspace::{RemoteAddress, Workspace, WorkspaceConfig};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};
use url::Url;
use url::form_urlencoded::Serializer;

struct Address {
    server: String,
    org: String,
    repo: String,
}

fn parse_address(session: &Session, address: &str) -> Done<Address> {
    let bad = || CliError::Usage(format!("'{address}' is not <org>/<repo> or https://<host>/<org>/<repo>"));
    let (server, path) = if address.contains("://") {
        let url = Url::parse(address).map_err(|_| bad())?;
        (url.origin().ascii_serialization(), url.path().trim_matches('/').to_string())
    } else {
        (session.default_server()?, address.to_string())
    };
    match path.split('/').collect::<Vec<_>>().as_slice() {
        [org, repo] if !org.is_empty() && !repo.is_empty() => Ok(Address {
            server,
            org: (*org).to_string(),
            repo: (*repo).to_string(),
        }),
        _ => Err(bad()),
    }
}

pub fn trust(home: &ServerHome, trust: &Trust) -> Done<()> {
    match &trust.trust {
        Some(certificate) => home.trust(certificate),
        None => Ok(()),
    }
}

fn describe(session: &Session, address: &Address) -> Done<Repo> {
    let client = session.client(&address.server)?;
    let input = json!({ "org": address.org, "repo": address.repo });
    session.wait(client.ask("repo.get", input))
}

fn remote_address(address: Address, repo: Repo) -> RemoteAddress {
    RemoteAddress {
        server: address.server,
        org: address.org,
        repo: address.repo,
        default_branch: repo.default_branch,
    }
}

pub enum Files<'a> {
    OnDemand,
    Of(&'a [String]),
}

pub fn clone(
    session: &Session,
    address: &str,
    into: Option<PathBuf>,
    branch: Option<String>,
    files: Files<'_>,
    certificates: &Trust,
) -> Done<Report> {
    session.for_real("clone")?;
    let address = parse_address(session, address)?;
    trust(&session.home.server(&address.server)?, certificates)?;
    let repo = describe(session, &address)?;
    let remote = session.remote(&address.server, &address.org, &address.repo)?;
    let root = session.dir()?.join(into.unwrap_or_else(|| PathBuf::from(&address.repo)));
    if !root.join(".oak").exists()
        && std::fs::read_dir(&root).is_ok_and(|mut entries| entries.next().is_some())
    {
        return Err(CliError::Failed(format!("{} is not empty", root.display())));
    }
    let author = match session.who(&address.server)? {
        Some(who) => who.name,
        None => session.own_name()?,
    };
    let whole = remote_address(address, repo);
    let cones: Vec<RepoPath> = match files {
        Files::Of(only) => only.iter().map(RepoPath::new).collect::<Result<_, _>>()?,
        Files::OnDemand => {
            prepare(session, &root, &whole, &author, branch.as_deref())?;
            Vec::new()
        }
    };
    let (ws, report) =
        Workspace::clone_into(&root, &remote, &whole, &author, branch.as_deref(), cones, now_ns())?;
    let name = format!("{}/{}", whole.org, whole.repo);
    let text = match report.remote_head {
        Some(head) => format!(
            "cloned {name} into {}, on {} at {}",
            root.display(),
            text::branch(&ws.state().active_branch),
            text::short(&head)
        ),
        None => format!("cloned {name} into {}; it has no changes yet", root.display()),
    };
    let result = json!({
        "root": root,
        "repo": name,
        "branch": text::branch(&ws.state().active_branch),
        "change": report.remote_head,
    });
    Ok(Report::new(&result, text)?.then(format!("cd {}", root.display())))
}

pub fn connect(
    session: &Session,
    address: &str,
    create: bool,
    visibility: Option<String>,
) -> Done<Report> {
    let mut desk = session.desk()?;
    let address = parse_address(session, address)?;
    let repo = if create {
        let client = session.signed_in(&address.server)?;
        let mut input = Map::new();
        input.insert("org".to_string(), json!(address.org));
        input.insert("name".to_string(), json!(address.repo));
        input.insert(
            "default_branch".to_string(),
            json!(text::branch(&desk.ws.state().active_branch)),
        );
        if let Some(visibility) = visibility {
            input.insert("visibility".to_string(), json!(visibility));
        }
        let options = Options {
            dry_run: session.global.dry_run,
        };
        let made = session.wait(client.call("repo.create", Value::Object(input), &options))?;
        serde_json::from_value(made)?
    } else {
        describe(session, &address)?
    };
    let name = format!("{}/{}", address.org, address.repo);
    let remote = remote_address(address, repo);
    let text = format!("connected to {name} on {}", remote.server);
    let result = json!({ "remote": remote, "created": create });
    if !session.global.dry_run {
        let author = match session.who(&remote.server)? {
            Some(who) => who.name,
            None => desk.ws.config().author.clone(),
        };
        desk.ws.update_config(WorkspaceConfig {
            author,
            remote: Some(remote),
        })?;
    }
    let step = if create { "oak land" } else { "oak sync" };
    Ok(desk.finish(session, Report::new(&result, text)?.then(step)))
}

pub fn sync(session: &Session) -> Done<Report> {
    let mut desk = session.desk()?;
    let remote = desk.connected()?;
    let (ws, act) = desk.split();
    let report = ws.sync(&remote, act)?;
    let mut done = integrated("sync", &report.outcome)?;
    if report.follows.is_none() {
        done.text = "the server has no such branch yet; 'oak land' creates it".to_string();
    }
    if report.waiting_to_land > 0 {
        done.text = format!(
            "{}\n{} waiting to land",
            done.text.trim_end(),
            text::plural(report.waiting_to_land, "change")
        );
        if done.exit == Exit::Fine {
            done = done.then("oak land");
        }
    }
    done.result = serde_json::to_value(&report)?;
    Ok(desk.finish(session, done))
}

fn must_sign(session: &Session, server: &str, who: Option<&Who>) -> Done<()> {
    match who {
        Some(Who { key: Some(_), .. }) => Ok(()),
        Some(_) => usage("changes have to be signed; set OAK_KEY_FILE next to OAK_TOKEN"),
        None => session.signed_in(server).map(drop),
    }
}

pub fn land(session: &Session, onto: Option<String>) -> Done<Report> {
    let mut desk = session.desk()?;
    let remote = desk.connected()?;
    must_sign(session, remote.client().address(), desk.who.as_ref())?;
    let (ws, act) = desk.split();
    let landed = ws.land(&remote, onto.as_deref(), act)?;
    let count = text::plural(landed.changes.len(), "change");
    let branch = text::branch(&landed.branch).to_string();
    let report = match &landed.report {
        LandReport::Landed { receipt } => {
            let text = format!(
                "landed {count} on {branch}; now at {}",
                text::short(&receipt.landed_changeset_id)
            );
            let report = Report::new(&landed, text)?;
            if landed.updated_files { report } else { report.then("oak sync") }
        }
        LandReport::AlreadyLanded { .. } => {
            Report::new(&landed, format!("{count} had already landed on {branch}"))?
        }
        LandReport::Ready { .. } => Report::new(&landed, format!("land {count} on {branch}"))?,
        LandReport::Conflicted { conflicts, reason, .. } => {
            let mut text = format!("{count} can't land on {branch} yet\n{}", text::conflicts(conflicts));
            if let Some(reason) = reason {
                text.push_str(reason);
            }
            Report::new(&landed, text)?.exiting(Exit::NeedsAction).then("oak sync")
        }
    };
    Ok(desk.finish(session, report))
}

pub fn share(session: &Session) -> Done<Report> {
    let mut desk = session.desk()?;
    let remote = desk.connected()?;
    must_sign(session, remote.client().address(), desk.who.as_ref())?;
    let (ws, act) = desk.split();
    let (branch, changes, uploaded) = ws.share(&remote, act)?;
    let text = format!(
        "uploaded {} ({})",
        text::plural(changes.len(), "change"),
        text::plural(usize::try_from(uploaded).unwrap_or(usize::MAX), "object")
    );
    let result = json!({ "branch": branch, "changes": changes, "uploaded_objects": uploaded });
    Ok(desk.finish(session, Report::new(&result, text)?.then("oak propose")))
}

pub struct Proposal {
    pub title: Option<String>,
    pub description: Option<String>,
    pub onto: Option<String>,
    pub reviewers: Vec<String>,
    pub draft: bool,
    pub review: Option<u64>,
}

pub fn propose(session: &Session, wanted: Proposal) -> Done<Report> {
    let mut desk = session.desk()?;
    let remote = desk.connected()?;
    must_sign(session, remote.client().address(), desk.who.as_ref())?;
    let (ws, act) = desk.split();
    let (follows, changes, _) = ws.share(&remote, act)?;
    let message = match changes.last() {
        Some(last) => ws.cas().get_changeset(last)?.message,
        None => String::new(),
    };
    let mut input = Map::new();
    let mut put = |name: &str, value: Option<Value>| {
        if let Some(value) = value {
            input.insert(name.to_string(), value);
        }
    };
    put("changes", Some(json!(changes)));
    let reviewers = (!wanted.reviewers.is_empty()).then(|| json!(wanted.reviewers));
    put("reviewers", reviewers);
    let operation = match wanted.review {
        Some(number) => {
            put("number", Some(json!(number)));
            put("title", wanted.title.map(Value::String));
            put("description", wanted.description.map(Value::String));
            put("branch", wanted.onto.map(Value::String));
            "review.update"
        }
        None => {
            let (subject, rest) = message.split_once('\n').unwrap_or((&message, ""));
            put("title", Some(json!(wanted.title.as_deref().unwrap_or(subject))));
            put("description", Some(json!(wanted.description.as_deref().unwrap_or(rest.trim()))));
            put("branch", Some(json!(wanted.onto.as_deref().unwrap_or(&follows))));
            put("draft", Some(json!(wanted.draft)));
            "review.create"
        }
    };
    if act_is_dry(session) {
        let text = format!("{operation} with {}", text::plural(changes.len(), "change"));
        return Ok(desk.finish(session, Report::new(&input, text)?));
    }
    let review: Review = remote.ask(operation, Value::Object(input))?;
    let version = review.iterations.len();
    let text = format!("review {} '{}', version {version}", review.number, review.title);
    let number = review.number;
    Ok(Report::new(&review, text)?
        .then(format!("oak review get {number}"))
        .then(format!("oak propose --review {number}")))
}

fn act_is_dry(session: &Session) -> bool {
    session.global.dry_run
}

fn event_line(event: &Value) -> String {
    let detail = match event.get("detail") {
        Some(Value::Object(fields)) => fields
            .iter()
            .filter(|(_, value)| !value.is_object() && !value.is_array() && !value.is_null())
            .map(|(name, value)| match value {
                Value::String(text) => format!("{name}={text}"),
                other => format!("{name}={other}"),
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    };
    let field = |name: &str| event.get(name).and_then(Value::as_str).unwrap_or("-").to_string();
    let seq = event.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let when = event.get("timestamp_ns").and_then(Value::as_i64).map_or_else(String::new, text::time);
    printable(&format!("{seq}  {when}  {}  {}  {detail}", field("actor"), field("kind")))
}

struct Watching {
    path: String,
    count: usize,
    stop: Option<Instant>,
    live: bool,
    json: bool,
}

async fn follow(client: &Client, how: &Watching) -> Result<(Vec<Value>, u64), oaktree_client::ClientError> {
    let mut answer = client.send(Call::get(&how.path)).await?;
    let (mut held, mut events, mut seen) = (Vec::new(), Vec::new(), 0);
    loop {
        let next = match how.stop {
            Some(stop) => match timeout_at(stop, answer.next()).await {
                Ok(next) => next?,
                Err(_) => break,
            },
            None => answer.next().await?,
        };
        let Some(part) = next else { break };
        held.extend_from_slice(&part);
        while let Some(end) = held.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = held.drain(..=end).collect();
            let value: Value = serde_json::from_slice(&line)?;
            if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                return Err(oaktree_client::ClientError::Unexpected(error.to_string()));
            }
            if let Some(newest) = value.get("seen").and_then(Value::as_u64) {
                seen = newest;
                continue;
            }
            seen = value.get("seq").and_then(Value::as_u64).unwrap_or(seen);
            if how.live {
                let text = if how.json { value.to_string() } else { event_line(&value) };
                print_line(&text).map_err(|e| oaktree_client::ClientError::Unexpected(e.to_string()))?;
            }
            events.push(if how.live { Value::Null } else { value });
            if events.len() >= how.count {
                return Ok((events, seen));
            }
        }
    }
    Ok((events, seen))
}

pub fn watch(
    session: &Session,
    after: Option<u64>,
    org: Option<String>,
    count: Option<usize>,
    seconds: Option<u64>,
) -> Done<Report> {
    if !session.may_stream && count.is_none() && seconds.is_none() {
        return usage("say when to stop, with --count or --seconds");
    }
    let mut query = Serializer::new(String::new());
    match org {
        Some(org) => drop(query.append_pair("org", &org)),
        None => {
            let (org, repo) = session.repo_place()?;
            query.append_pair("org", &org).append_pair("repo", &repo);
        }
    }
    if let Some(after) = after {
        query.append_pair("after", &after.to_string());
    }
    let client = session.signed_in(&session.default_server()?)?;
    let how = Watching {
        path: format!("/v1/watch?{}", query.finish()),
        count: count.unwrap_or(usize::MAX),
        stop: seconds.map(|seconds| Instant::now() + Duration::from_secs(seconds)),
        live: session.may_stream,
        json: session.global.json,
    };
    let (events, seen) = session.wait(follow(&client, &how))?;
    if how.live && !how.json {
        return Ok(Report::new(&json!({ "seen": seen }), "")?.then(format!("oak watch --after {seen}")));
    }
    let events: Vec<Value> = events.into_iter().filter(|event| !event.is_null()).collect();
    let text: Vec<String> = events.iter().map(event_line).collect();
    let result = if how.live { json!({ "seen": seen }) } else { json!({ "seen": seen, "events": events }) };
    Ok(Report::new(&result, text.join("\n"))?)
}
