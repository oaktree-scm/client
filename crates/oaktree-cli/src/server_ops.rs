use crate::args::Cli;
use crate::error::{CliError, Done, usage};
use crate::output::Report;
use crate::session::Session;
use crate::text;
use clap::CommandFactory;
use oaktree_client::Options;
use oaktree_platform::operation::{Entry, add_text_argument};
use oaktree_platform::registry;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fmt::Write;
use std::io::Read;

#[cfg(test)]
const RESERVED: &[&str] = &["json", "dry-run", "server", "dir", "help"];

const OTHER_WORDS: &[(&str, &str)] = &[
    ("push", "oak land, or oak share to only upload"),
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

pub fn command_of(entry: &Entry) -> String {
    dashed(entry.spec.name).replacen('.', " ", 1)
}

pub fn nouns() -> BTreeSet<&'static str> {
    registry::entries().iter().filter_map(|entry| Some(entry.spec.name.split_once('.')?.0)).collect()
}

pub fn find(noun: &str, verb: &str) -> Option<&'static Entry> {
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

fn positionals<'a>(entry: &Entry, schema: &'a Value) -> Vec<&'a str> {
    let in_path: Vec<&str> = entry.spec.path_parameters().collect();
    let is_place = |name: &&str| matches!(*name, "org" | "repo");
    let needed = required(schema);
    let mut order: Vec<&str> = in_path
        .iter()
        .filter_map(|name| needed.iter().find(|one| *one == name).copied())
        .filter(|name| !is_place(name))
        .collect();
    order.extend(needed.iter().filter(|name| !in_path.contains(name) && !is_place(name)));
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

pub fn help(entry: &Entry) -> String {
    let schema = entry.input_schema();
    let order = positionals(entry, &schema);
    let mut out = format!("{}\n\nUsage: oak {}", entry.spec.summary, command_of(entry));
    for name in &order {
        let _ = write!(out, " <{}>", dashed(name));
    }
    out.push_str(" [options]\n\nInput:\n");
    let needed = required(&schema);
    for (name, field) in fields(&schema) {
        let is_place = matches!(name.as_str(), "org" | "repo");
        let kind = type_name(&schema, field);
        let mut note = field.get("description").and_then(Value::as_str).unwrap_or_default().to_string();
        if is_place {
            note = "taken from this workspace or --repo <org>/<repo>".to_string();
        } else if needed.contains(&name.as_str()) {
            note = if note.is_empty() { "needed".to_string() } else { format!("needed; {note}") };
        }
        let _ = writeln!(out, "  --{} <{kind}>", dashed(name));
        if !note.is_empty() {
            let _ = writeln!(out, "        {note}");
        }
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
}

fn is_switch(schema: &Value, name: &str) -> bool {
    fields(schema).any(|(field, about)| field == name && type_name(schema, about) == "boolean")
}

pub fn parse(entry: &Entry, words: &[String]) -> Done<Parsed> {
    let schema = entry.input_schema();
    let has = |name: &str| fields(&schema).any(|(field, _)| field == name);
    let in_repo = has("repo") && entry.spec.path_parameters().any(|name| name == "repo");
    let order = positionals(entry, &schema);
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
        let field = name.replace('-', "_");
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
            "repo" if in_repo || !has("repo") => parsed.repo = Some(value(given)?),
            "input" if !has("input") => {
                let text = value(given)?;
                let text = if text == "-" { read_text("-")? } else { text };
                match serde_json::from_str(&text)? {
                    Value::Object(more) => parsed.input.extend(more),
                    _ => return usage("--input takes a JSON object"),
                }
            }
            _ if has(&field) => {
                let text = if is_switch(&schema, &field) && given.is_none() {
                    match words.next_if(|next| matches!(next.as_str(), "true" | "false")) {
                        Some(said) => said.clone(),
                        None => "true".to_string(),
                    }
                } else {
                    value(given)?
                };
                add_text_argument(&schema, &mut parsed.input, &field, &text)?;
            }
            _ => match field.strip_suffix("_file").filter(|field| has(field)) {
                Some(field) => {
                    let text = read_text(&value(given)?)?;
                    add_text_argument(&schema, &mut parsed.input, field, &text)?;
                }
                None => {
                    let names: Vec<String> = fields(&schema).map(|(name, _)| dashed(name)).collect();
                    let near = closest(name, names.iter().map(String::as_str))
                        .map(|near| format!("; did you mean --{near}?"))
                        .unwrap_or_default();
                    return usage(format!("there is no --{name}{near}"));
                }
            },
        }
    }
    Ok(parsed)
}

fn add_place(session: &Session, entry: &Entry, input: &mut Map<String, Value>) -> Done<()> {
    let wanted: Vec<&str> = entry
        .spec
        .path_parameters()
        .filter(|name| matches!(*name, "org" | "repo") && !input.contains_key(*name))
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let place = session.place()?;
    for name in wanted {
        let held = if name == "org" { &place.org } else { &place.repo };
        match held {
            Some(value) => input.insert(name.to_string(), Value::String(value.clone())),
            None if name == "org" => return usage("say which organization with --org"),
            None => return usage("say which repository with --repo <org>/<repo>"),
        };
    }
    Ok(())
}

pub fn call(session: &Session, entry: &Entry, mut input: Map<String, Value>) -> Done<Report> {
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
    let options = Options {
        dry_run: session.global.dry_run,
    };
    let answer = session.wait(client.call(entry.spec.name, Value::Object(input), &options))?;
    let mut shown = text::value(&answer);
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
        None => next_steps(entry.spec.name, report),
    })
}

fn next_steps(name: &str, report: Report) -> Report {
    let of = |field: &str| report.result.pointer(field).cloned().unwrap_or_default();
    match name {
        "review.get" if of("/review/state") == "open" => {
            let number = of("/review/number");
            let newest = of("/review/iterations")
                .as_array()
                .and_then(|all| all.last()?.pointer("/changes")?.as_array()?.last()?.as_str())
                .map(str::to_string)
                .unwrap_or_default();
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
        return usage(format!("there is no 'oak {noun} {verb}'; there is:\n{verbs}"));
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
    use super::{RESERVED, closest, dashed, fields, find, nouns, parse, required};
    use crate::args::Cli;
    use clap::CommandFactory;
    use oaktree_platform::registry;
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
    fn typos_get_a_suggestion() {
        assert_eq!(closest("comit", ["commit", "clone"].into_iter()), Some("commit"));
        assert_eq!(closest("xyz", ["commit", "clone"].into_iter()), None);
    }
}
