use crate::args::Cli;
use crate::error::{CliError, Done, usage};
use crate::guide::stem;
use crate::output::{Exit, Report};
use crate::session::Session;
use crate::text;
use clap::CommandFactory;
use oaktree_api::landing::LandReport;
use oaktree_api::operation::add_text_argument;
use oaktree_api::registry;
use oaktree_api::registry::Described;
use oaktree_api::repos::Repo;
use oaktree_api::reviews::{ReviewDetail, VERDICT_DOMAIN, VerdictKind, verdict_signing_bytes};
use oaktree_client::{Client, Options};
use oaktree_crypto::ObjectId;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fmt::Write;
use std::io::Read;
use std::path::PathBuf;

const RESERVED: &[&str] = &["json", "dry-run", "server", "dir", "help"];
const TAKEN_ELSEWHERE: &[&str] = &["org", "repo", "trust", "input"];
const ID_PATTERN: &str = "^[0-9a-f]{64}$";

const OTHER_WORDS: &[(&str, &str)] = &[
    ("push", "oak land"),
    ("share", "oak propose --draft, so that others can look, or oak land --onto <branch>"),
    ("publish", "oak land"),
    ("submit", "oak propose"),
    ("pull", "oak sync"),
    ("fetch", "oak sync"),
    ("update", "oak sync"),
    ("checkout", "oak switch, or oak restore for files"),
    ("add", "oak commit <path>; there is no staging step"),
    ("stage", "oak commit <path>; there is no staging step"),
    ("reset", "oak undo or oak restore"),
    ("pr", "oak propose and oak review"),
    ("remote", "oak connect"),
    ("signup", "oak register"),
    ("signin", "oak login"),
];

pub fn dashed(name: &str) -> String {
    name.replace('_', "-")
}

pub fn command_of(entry: &Described) -> String {
    dashed(entry.spec.name).replacen('.', " ", 1)
}

pub fn nouns() -> BTreeSet<&'static str> {
    registry::entries().iter().filter_map(|entry| Some(entry.spec.name.split_once('.')?.0)).collect()
}

pub fn find(noun: &str, verb: &str) -> Option<&'static Described> {
    registry::find(&format!("{noun}.{verb}").replace('-', "_"))
}

fn distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut row: Vec<usize> = (0..=right.len()).collect();
    for (i, a) in left.chars().enumerate() {
        let mut corner = row[0];
        row[0] = i + 1;
        for (j, b) in right.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if a == *b { corner } else { 1 + corner.min(above).min(row[j]) };
            corner = above;
        }
    }
    row[right.len()]
}

fn closest<'a>(word: &str, choices: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    choices
        .map(|choice| (distance(word, choice), choice))
        .min()
        .filter(|(far, choice)| *far <= 2 && *far < choice.len())
        .map(|(_, choice)| choice)
}

fn unknown<T>(word: &str) -> Done<T> {
    let mut hint = String::new();
    if let Some((_, instead)) = OTHER_WORDS.iter().find(|(other, _)| *other == word) {
        let _ = write!(hint, "; use {instead}");
    } else {
        let local = Cli::command();
        let nouns: Vec<String> = nouns().into_iter().map(dashed).collect();
        let names = local.get_subcommands().map(clap::Command::get_name);
        if let Some(near) = closest(word, names.chain(nouns.iter().map(String::as_str))) {
            let _ = write!(hint, "; did you mean 'oak {near}'?");
        }
    }
    usage(format!("there is no command '{word}'{hint} (see 'oak commands {word}')"))
}

pub fn required(schema: &Value) -> Vec<&str> {
    let names = schema.get("required").and_then(Value::as_array);
    names.into_iter().flatten().filter_map(Value::as_str).collect()
}

fn fields(schema: &Value) -> impl Iterator<Item = (&String, &Value)> {
    schema.get("properties").and_then(Value::as_object).into_iter().flatten()
}

struct Slot<'a> {
    parent: Option<&'a str>,
    name: &'a str,
    field: &'a Value,
    flag: String,
}

fn target<'a>(schema: &'a Value, field: &'a Value) -> &'a Value {
    if let Some(name) = field.get("$ref").and_then(Value::as_str) {
        let held = schema.pointer("/$defs").and_then(|defs| defs.get(name.trim_start_matches("#/$defs/")));
        return held.map_or(field, |held| target(schema, held));
    }
    let options = ["anyOf", "oneOf"].into_iter().find_map(|name| field.get(name)?.as_array());
    let real: Vec<&Value> = options
        .into_iter()
        .flatten()
        .filter(|option| option.get("type").and_then(Value::as_str) != Some("null"))
        .collect();
    match real.as_slice() {
        [one] => target(schema, one),
        _ => field,
    }
}

fn parts<'a>(schema: &'a Value, field: &'a Value) -> impl Iterator<Item = (&'a String, &'a Value)> {
    fields(target(schema, field))
}

fn slots(schema: &Value) -> Vec<Slot<'_>> {
    let outer = || fields(schema);
    let is_shared = |name: &str| {
        let holders = outer().filter(|(_, field)| parts(schema, field).any(|(part, _)| part == name));
        holders.count() > 1
            || outer().any(|(own, _)| own == name)
            || RESERVED.contains(&dashed(name).as_str())
            || TAKEN_ELSEWHERE.contains(&name)
    };
    let mut slots = Vec::new();
    for (name, field) in outer() {
        slots.push(Slot {
            parent: None,
            name,
            field,
            flag: dashed(name),
        });
        slots.extend(parts(schema, field).map(|(part, inner)| Slot {
            parent: Some(name),
            name: part,
            field: inner,
            flag: if is_shared(part) { dashed(&format!("{name}_{part}")) } else { dashed(part) },
        }));
    }
    slots
}

fn positionals<'a>(entry: &Described, schema: &'a Value) -> Vec<&'a str> {
    let in_path: Vec<&str> = entry.spec.path_parameters().collect();
    let is_place = |name: &&str| matches!(*name, "org" | "repo");
    let needed = required(schema);
    let mut order: Vec<&str> = in_path
        .iter()
        .filter_map(|name| needed.iter().find(|one| *one == name).copied())
        .filter(|name| !is_place(name))
        .collect();
    let has_parts = |name: &str| {
        fields(schema).any(|(own, field)| own == name && parts(schema, field).next().is_some())
    };
    let rest = needed.iter().filter(|name| !in_path.contains(name) && !is_place(name));
    order.extend(rest.filter(|name| !has_parts(name)));
    order
}

fn type_name(schema: &Value, field: &Value) -> String {
    if let Some(name) = field.get("$ref").and_then(Value::as_str) {
        let name = name.trim_start_matches("#/$defs/");
        return match schema.pointer("/$defs").and_then(|defs| defs.get(name)) {
            Some(target) => type_name(schema, target),
            None => name.to_string(),
        };
    }
    let options = |list: &Vec<Value>| {
        let names: BTreeSet<String> = list
            .iter()
            .map(|one| type_name(schema, one))
            .filter(|name| name != "null")
            .collect();
        names.into_iter().collect::<Vec<_>>().join("|")
    };
    if let Some(values) = field.get("enum").and_then(Value::as_array) {
        return values.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("|");
    }
    if let Some(value) = field.get("const").and_then(Value::as_str) {
        return value.to_string();
    }
    for combined in ["anyOf", "oneOf"] {
        if let Some(list) = field.get(combined).and_then(Value::as_array) {
            return options(list);
        }
    }
    let kinds: Vec<&str> = match field.get("type") {
        Some(Value::String(one)) => vec![one],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => return "value".to_string(),
    };
    let kind = kinds.into_iter().find(|kind| *kind != "null").unwrap_or("value");
    match (kind, field.get("items")) {
        ("array", Some(items)) => format!("{},...", type_name(schema, items)),
        ("object", _) => "JSON".to_string(),
        ("string", _) => "text".to_string(),
        (other, _) => other.to_string(),
    }
}

pub fn help(entry: &Described) -> String {
    let schema = entry.input_schema();
    let order = positionals(entry, &schema);
    let mut out = format!("{}\n\nUsage: oak {}", entry.spec.summary, command_of(entry));
    for name in &order {
        let _ = write!(out, " <{}>", dashed(name));
    }
    out.push_str(" [options]\n\nInput:\n");
    let needed = required(&schema);
    for slot in slots(&schema) {
        let (name, field) = (slot.name, slot.field);
        let is_place = slot.parent.is_none() && matches!(name, "org" | "repo");
        let kind = type_name(&schema, field);
        let mut note = field.get("description").and_then(Value::as_str).unwrap_or_default().to_string();
        if is_place {
            note = "taken from this workspace or --repo <org>/<repo>".to_string();
        } else if slot.parent.is_none() && needed.contains(&name) {
            note = if note.is_empty() { "needed".to_string() } else { format!("needed; {note}") };
        }
        if slot.parent.is_none() && parts(&schema, field).next().is_some() {
            let more = "all of it as JSON, or its parts with the options below";
            note = if note.is_empty() { more.to_string() } else { format!("{note}; {more}") };
        }
        let margin = if slot.parent.is_some() { "    " } else { "  " };
        let _ = writeln!(out, "{margin}--{} <{kind}>", slot.flag);
        if !note.is_empty() {
            let _ = writeln!(out, "{margin}      {note}");
        }
    }
    if fields(&schema).any(|(_, field)| target(&schema, field).get("items").is_some()) {
        out.push_str("\n'none' stands for an empty list.\n");
    }
    out.push_str("\nAlso: --<name>-file <path> reads that value from a file ('-' is standard input),\n");
    if !fields(&schema).any(|(name, _)| name == "input") {
        out.push_str("--input <json> gives everything at once, ");
    }
    out.push_str("--dry-run, --json, --server <url>\n");
    if let Some(permission) = entry.permission.as_deref().filter(|text| !text.is_empty()) {
        let _ = writeln!(out, "Needs: {permission}");
    }
    out
}

pub fn list_noun(noun: &str) -> Option<String> {
    let mut out = String::new();
    let prefix = format!("{}.", noun.replace('-', "_"));
    for entry in registry::entries().iter().filter(|entry| entry.spec.name.starts_with(&prefix)) {
        let _ = writeln!(out, "  oak {:<32} {}", command_of(entry), entry.spec.summary);
    }
    (!out.is_empty()).then_some(out)
}

fn read_text(from: &str) -> Done<String> {
    let read = if from == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map(|_| text)
    } else {
        std::fs::read_to_string(from)
    };
    read.map_err(|error| CliError::File(from.to_string(), error))
}

#[derive(Debug, Default)]
pub struct Parsed {
    pub input: Map<String, Value>,
    pub help: bool,
    pub json: bool,
    pub dry_run: bool,
    pub server: Option<String>,
    pub repo: Option<String>,
    pub trust: Option<PathBuf>,
}

fn put(schema: &Value, input: &mut Map<String, Value>, slot: &Slot<'_>, text: &str) -> Done<()> {
    let Some(parent) = slot.parent else {
        return Ok(add_text_argument(schema, input, slot.name, text)?);
    };
    let mut own = Map::new();
    own.insert("$defs".to_string(), schema.get("$defs").cloned().unwrap_or_default());
    own.insert("properties".to_string(), json!({ slot.name: slot.field }));
    match input.entry(parent).or_insert_with(|| json!({})) {
        Value::Object(into) => Ok(add_text_argument(&Value::Object(own), into, slot.name, text)?),
        _ => usage(format!("give --{} or its parts, not both", dashed(parent))),
    }
}

pub fn parse(entry: &Described, words: &[String]) -> Done<Parsed> {
    let schema = entry.input_schema();
    let has = |name: &str| fields(&schema).any(|(field, _)| field == name);
    let in_repo = has("repo") && entry.spec.path_parameters().any(|name| name == "repo");
    let order = positionals(entry, &schema);
    let slots = slots(&schema);
    let slot_of = |flag: &str| slots.iter().find(|slot| slot.flag == flag);
    let mut open = order.iter();
    let mut parsed = Parsed::default();
    let mut words = words.iter().peekable();
    let mut only_positionals = false;
    while let Some(word) = words.next() {
        let Some(option) = word.strip_prefix("--").filter(|_| !only_positionals) else {
            if word == "-h" && !only_positionals {
                parsed.help = true;
                continue;
            }
            let name = open
                .find(|name| !parsed.input.contains_key(**name))
                .ok_or_else(|| CliError::Usage(format!("'{word}' is one argument too many")))?;
            add_text_argument(&schema, &mut parsed.input, name, word)?;
            continue;
        };
        if option.is_empty() {
            only_positionals = true;
            continue;
        }
        let (name, given) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (option, None),
        };
        let mut value = |given: Option<String>| {
            given
                .or_else(|| words.next().cloned())
                .ok_or_else(|| CliError::Usage(format!("--{name} needs a value")))
        };
        match name {
            "help" => parsed.help = true,
            "json" => parsed.json = true,
            "dry-run" => parsed.dry_run = true,
            "server" if !has("server") => parsed.server = Some(value(given)?),
            "trust" if !has("trust") => parsed.trust = Some(PathBuf::from(value(given)?)),
            "repo" if in_repo || !has("repo") => parsed.repo = Some(value(given)?),
            "input" if !has("input") => {
                let text = value(given)?;
                let text = if text == "-" { read_text("-")? } else { text };
                match serde_json::from_str(&text)? {
                    Value::Object(more) => parsed.input.extend(more),
                    _ => return usage("--input takes a JSON object"),
                }
            }
            _ if slot_of(&dashed(name)).is_some() => {
                let Some(slot) = slot_of(&dashed(name)) else { continue };
                let is_switch = type_name(&schema, slot.field) == "boolean";
                let text = if is_switch && given.is_none() {
                    match words.next_if(|next| matches!(next.as_str(), "true" | "false")) {
                        Some(said) => said.clone(),
                        None => "true".to_string(),
                    }
                } else {
                    value(given)?
                };
                put(&schema, &mut parsed.input, slot, &text)?;
            }
            _ => match dashed(name).strip_suffix("-file").and_then(slot_of) {
                Some(slot) => {
                    let text = read_text(&value(given)?)?;
                    put(&schema, &mut parsed.input, slot, &text)?;
                }
                None => {
                    let near = closest(name, slots.iter().map(|slot| slot.flag.as_str()))
                        .map(|near| format!("; did you mean --{near}?"))
                        .unwrap_or_default();
                    return usage(format!("there is no --{name}{near}"));
                }
            },
        }
    }
    Ok(parsed)
}

fn add_place(session: &Session, entry: &Described, input: &mut Map<String, Value>) -> Done<()> {
    let wanted: Vec<&str> = entry
        .spec
        .path_parameters()
        .filter(|name| matches!(*name, "org" | "repo") && !input.contains_key(*name))
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let place = session.place()?;
    let wants_repo = entry.spec.path_parameters().any(|name| name == "repo");
    for name in wanted {
        let held = if name == "org" { &place.org } else { &place.repo };
        match held {
            Some(value) => input.insert(name.to_string(), Value::String(value.clone())),
            None if wants_repo => {
                return Err(CliError::Usage("say which repository with --repo <org>/<repo>".to_string())
                    .advise("oak connect <org>/<repo>, to use this workspace's"));
            }
            None => return usage("say which organization with --org"),
        };
    }
    Ok(())
}

fn is_id(schema: &Value, field: &Value) -> bool {
    target(schema, field).get("pattern").and_then(Value::as_str) == Some(ID_PATTERN)
}

fn complete_ids(client: &Client, session: &Session, schema: &Value, input: &mut Map<String, Value>) -> Done<()> {
    let (Some(org), Some(repo)) = (input.get("org").cloned(), input.get("repo").cloned()) else {
        return Ok(());
    };
    let complete = |held: &mut Value| -> Done<()> {
        let Some(short) = held.as_str().filter(|text| text.parse::<ObjectId>().is_err()) else {
            return Ok(());
        };
        let ask = json!({ "org": org, "repo": repo, "revision": short });
        match session.wait(client.call("ref.get", ask, &Options::default())) {
            Ok(id) => *held = id,
            Err(error) if matches!(error.status(), Some(400 | 404)) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    };
    for (name, field) in fields(schema) {
        let field = target(schema, field);
        match (input.get_mut(name), field.get("items")) {
            (Some(Value::Array(held)), Some(one)) if is_id(schema, one) => {
                held.iter_mut().try_for_each(&complete)?;
            }
            (Some(held), _) if is_id(schema, field) => complete(held)?,
            _ => {}
        }
    }
    Ok(())
}

fn sign_verdict(
    client: &Client,
    session: &Session,
    server: &str,
    input: &mut Map<String, Value>,
) -> Done<()> {
    let part = |name: &str| input.get(name).cloned().unwrap_or_default();
    let Some(key) = session.who(server)?.and_then(|who| who.key) else {
        return Ok(());
    };
    let (Some(number), Ok(head), Ok(kind)) = (
        part("number").as_u64(),
        serde_json::from_value::<ObjectId>(part("head")),
        serde_json::from_value::<VerdictKind>(part("verdict")),
    ) else {
        return Ok(());
    };
    let place = json!({ "org": part("org"), "repo": part("repo") });
    let repo: Repo = session.wait(client.ask("repo.get", place.clone()))?;
    let mut which = place;
    which["number"] = json!(number);
    let detail: ReviewDetail = session.wait(client.ask("review.get", which))?;
    let bytes = verdict_signing_bytes(&repo.id, number, &detail.review.branch, &head, kind);
    input.insert("signature".to_string(), json!(key.sign(VERDICT_DOMAIN, &bytes)));
    Ok(())
}

fn shown(name: &str, answer: &Value) -> Done<String> {
    if matches!(name, "review.diff" | "change.diff") {
        return Ok(text::file_diffs(serde_json::from_value(answer.clone())?));
    }
    Ok(text::value(answer))
}

pub fn call(session: &Session, entry: &Described, mut input: Map<String, Value>) -> Done<Report> {
    add_place(session, entry, &mut input)?;
    let schema = entry.input_schema();
    let missing: Vec<String> = required(&schema)
        .into_iter()
        .filter(|name| !input.contains_key(*name))
        .map(|name| format!("--{}", dashed(name)))
        .collect();
    if !missing.is_empty() {
        return usage(format!(
            "'oak {}' also needs {} (see 'oak {0} --help')",
            command_of(entry),
            missing.join(", ")
        ));
    }
    let server = session.default_server()?;
    let client = session.client(&server)?;
    complete_ids(&client, session, &schema, &mut input)?;
    if entry.spec.name == "review.verdict" && !input.contains_key("signature") {
        sign_verdict(&client, session, &server, &mut input)?;
    }
    let options = Options {
        dry_run: session.global.dry_run,
    };
    let answer = session.wait(client.call(entry.spec.name, Value::Object(input.clone()), &options))?;
    let mut shown = shown(entry.spec.name, &answer)?;
    if options.dry_run && !entry.spec.reads() {
        shown.insert_str(0, "dry run, nothing changed:\n");
    }
    let next = answer.get("next").and_then(Value::as_str).map(str::to_string);
    let report = Report {
        result: answer,
        text: shown,
        ..Report::default()
    };
    Ok(match next {
        Some(next) => report.then(format!("add --after {next} for more")),
        None => next_steps(session, entry.spec.name, &input, report),
    })
}

fn unknown_checks(session: &Session, input: &Map<String, Value>, report: Report) -> Report {
    let wanted = report.result.pointer("/policy/required_checks").and_then(Value::as_array);
    let Some(wanted) = wanted.filter(|wanted| !wanted.is_empty()) else {
        return report;
    };
    let ask = json!({ "org": input.get("org"), "repo": input.get("repo") });
    let shown = session.default_server().and_then(|server| {
        let client = session.client(&server)?;
        session.wait(client.call("pipeline.show", ask, &Options::default()))
    });
    let known = shown.unwrap_or_default();
    let missing: Vec<&str> = wanted
        .iter()
        .filter_map(Value::as_str)
        .filter(|name| known.pointer("/pipelines").and_then(|all| all.get(name)).is_none())
        .collect();
    if missing.is_empty() {
        return report;
    }
    let text = format!(
        "{}\nthe default branch has no pipeline called {}; without one, this check can never pass",
        report.text.trim_end(),
        missing.join(", ")
    );
    Report { text, ..report }.then("oak guide pipelines")
}

fn next_steps(session: &Session, name: &str, input: &Map<String, Value>, report: Report) -> Report {
    let of = |field: &str| report.result.pointer(field).cloned().unwrap_or_default();
    if let Ok(landing) = serde_json::from_value::<LandReport>(report.result.clone()) {
        let onto = match &landing {
            LandReport::Landed { receipt } => text::branch(&receipt.target_ref),
            _ => "its branch",
        };
        let is_stuck = matches!(landing, LandReport::Conflicted { .. });
        let report = Report {
            text: text::landing(&landing, onto),
            exit: if is_stuck { Exit::NeedsAction } else { Exit::Fine },
            ..report
        };
        return report.then("oak sync");
    }
    match name {
        "repo.set_policy" => unknown_checks(session, input, report),
        "review.get" if of("/review/state") == "open" => {
            let number = of("/review/number");
            let newest = of("/review/iterations")
                .as_array()
                .and_then(|all| all.last()?.pointer("/changes")?.as_array()?.last()?.as_str())
                .map(str::to_string)
                .unwrap_or_default();
            let waiting = of("/open_comments").as_u64().unwrap_or(0);
            let report = if waiting > 0 {
                report
                    .then(format!("oak review list-comments {number}"))
                    .then(format!("oak review resolve-comment {number} <id>"))
            } else {
                report
            };
            report
                .then(format!("oak review diff {number}"))
                .then(format!("oak review verdict {number} approve {newest}"))
                .then(format!("oak review land {number}"))
        }
        "release.create" => {
            let tag = of("/tag").as_str().unwrap_or_default().to_string();
            report.then(format!("oak upload {tag} <file>")).then(format!("oak release publish {tag}"))
        }
        _ => report,
    }
}

fn meant(noun: &str, verb: &str) -> Option<String> {
    let known: Vec<String> = registry::entries()
        .iter()
        .filter(|entry| entry.spec.name.split_once('.').is_some_and(|(own, _)| dashed(own) == noun))
        .map(command_of)
        .collect();
    let verbs = known.iter().filter_map(|command| command.split_once(' ')).map(|(_, verb)| verb);
    let near = closest(verb, verbs).map(|near| format!("{noun} {near}")).or_else(|| {
        let says = |command: &&String| {
            let entry = command.split_once(' ').and_then(|(noun, verb)| find(noun, verb));
            entry.is_some_and(|entry| {
                let about = entry.spec.summary.to_lowercase();
                about.split(|c: char| !c.is_alphanumeric()).any(|word| stem(word) == stem(verb))
            })
        };
        known.iter().find(says).cloned()
    });
    near.map(|near| format!("oak {near}"))
}

pub fn run(session: &Session, words: &[String], input: Option<Map<String, Value>>) -> Done<Report> {
    let Some((noun, rest)) = words.split_first() else {
        return usage("say what to do");
    };
    let Some(verbs) = list_noun(noun) else {
        return unknown(noun);
    };
    let asks_for_help = |word: &str| matches!(word, "--help" | "-h");
    let Some((verb, rest)) = rest.split_first().filter(|(verb, _)| !asks_for_help(verb)) else {
        let commands: Vec<&str> = verbs.lines().map(str::trim).collect();
        return Ok(Report::new(&commands, verbs.clone())?.then(format!("oak {noun} <command> --help")));
    };
    let Some(entry) = find(noun, verb) else {
        let near = meant(noun, verb)
            .map(|near| format!("; did you mean '{near}'?"))
            .unwrap_or_default();
        return usage(format!("there is no 'oak {noun} {verb}'{near}\nThere is:\n{verbs}"));
    };
    let mut parsed = parse(entry, rest)?;
    if parsed.help {
        return Ok(Report::new(&entry.input_schema(), help(entry))?);
    }
    parsed.input.extend(input.unwrap_or_default());
    call(session, entry, parsed.input)
}

pub fn early_options(words: &[String]) -> Option<Parsed> {
    let (noun, rest) = words.split_first()?;
    let (verb, rest) = rest.split_first()?;
    parse(find(noun, verb)?, rest).ok().map(|parsed| Parsed {
        input: Map::new(),
        ..parsed
    })
}

#[cfg(test)]
mod tests {
    use super::{RESERVED, closest, dashed, fields, find, help, meant, nouns, parse, required};
    use crate::args::Cli;
    use clap::CommandFactory;
    use oaktree_api::registry;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_string).collect()
    }

    #[test]
    fn server_commands_never_hide_behind_local_ones() {
        let cli = Cli::command();
        let local: Vec<&str> = cli.get_subcommands().map(clap::Command::get_name).collect();
        for noun in nouns() {
            assert!(!local.contains(&dashed(noun).as_str()), "{noun} is taken");
        }
        for entry in registry::entries() {
            let schema = entry.input_schema();
            for (name, _) in fields(&schema) {
                assert!(!RESERVED.contains(&dashed(name).as_str()), "{}: {name}", entry.spec.name);
            }
        }
    }

    #[test]
    fn arguments_become_typed_input() -> TestResult {
        let create = find("issue", "create").ok_or("missing")?;
        let parsed = parse(create, &words("Broken --labels a,b --body=x --repo ana/app --json"))?;
        assert_eq!(parsed.repo.as_deref(), Some("ana/app"));
        assert!(parsed.json);
        assert_eq!(parsed.input["title"], "Broken");
        assert_eq!(parsed.input["labels"], json!(["a", "b"]));
        let review = find("review", "create").ok_or("missing")?;
        let parsed = parse(review, &words("--draft --title one --changes []"))?;
        assert_eq!(parsed.input["draft"], json!(true));
        assert!(parse(review, &words("--drfat")).is_err_and(|e| e.to_string().contains("--draft")));
        assert!(parse(create, &words("one two three four five six seven eight nine")).is_err());
        let get = find("issue", "get").ok_or("missing")?;
        assert_eq!(parse(get, &words("7"))?.input["number"], json!(7));
        assert!(parse(get, &words("seven")).is_err());
        assert!(required(&get.input_schema()).contains(&"number"));
        Ok(())
    }

    #[test]
    fn settings_inside_an_object_have_their_own_options() -> TestResult {
        let rules = find("repo", "set-policy").ok_or("missing")?;
        let parsed = parse(rules, &words("--approvals-needed 2 --merge-queue --required-checks a,b"))?;
        let wanted = json!({ "approvals_needed": 2, "merge_queue": true, "required_checks": ["a", "b"] });
        assert_eq!(parsed.input["policy"], wanted);
        assert!(help(rules).contains("--approvals-needed <integer>"));
        assert!(!help(rules).contains("<policy>"));
        assert!(parse(rules, &words("--approvals 2")).is_err());
        let account = find("service-account", "create").ok_or("missing")?;
        let parsed = parse(account, &words("deploy --limits-repo app --repo acme/app"))?;
        assert_eq!((&parsed.input["limits"]["repo"], parsed.repo.as_deref()), (&json!("app"), Some("acme/app")));
        Ok(())
    }

    #[test]
    fn an_unknown_action_names_the_one_that_does_it() {
        assert_eq!(meant("issue", "close").as_deref(), Some("oak issue update"));
        assert_eq!(meant("issue", "creat").as_deref(), Some("oak issue create"));
        assert_eq!(meant("issue", "xyzzy"), None);
    }

    #[test]
    fn typos_get_a_suggestion() {
        assert_eq!(closest("comit", ["commit", "clone"].into_iter()), Some("commit"));
        assert_eq!(closest("xyz", ["commit", "clone"].into_iter()), None);
    }
}
