use crate::args::Cli;
use crate::error::{At, Done, usage};
use crate::output::{EXIT_CODES, Report};
use crate::server_ops::{command_of, dashed, find as find_on_server, nouns};
use crate::session::Session;
use clap::{Arg, ArgAction, CommandFactory};
use oaktree_platform::registry;
use oaktree_storage::write_file_atomic;
use oaktree_workspace::Workspace;
use serde_json::{Map, Value, json};
use std::fmt::Write;

const BEGIN: &str = "<!-- oak guide: begin -->";
const END: &str = "<!-- oak guide: end -->";
const MOST_FOUND: usize = 25;

const HOW: &str = include_str!("../guide/work.md");
const TOPICS: &[(&str, &str)] = &[
    ("pipelines", include_str!("../guide/pipelines.md")),
    ("agents", include_str!("../guide/agents.md")),
    ("rules", include_str!("../guide/rules.md")),
];

const ALSO_CALLED: &[(&str, &str)] = &[
    ("oak register", "sign up signup join new account"),
    ("oak login", "sign in signin authenticate"),
    ("oak land", "push publish upload submit"),
    ("oak propose", "pull request pr share"),
    ("oak sync", "pull fetch update"),
    ("oak switch", "checkout"),
    ("oak repo set-policy", "require approval protect branch rule checks before landing"),
    ("oak collaborator set", "give access share repository permission"),
    ("oak member set", "invite add person organization"),
    ("oak agent", "bot robot automation token limited key"),
    ("oak service-account create", "bot robot automation"),
    ("oak review resolve-comment", "answer thread"),
    ("oak issue update", "close reopen"),
];

pub fn servers_part() -> String {
    let names: Vec<String> = nouns().into_iter().map(dashed).collect();
    let mut lines = vec![String::new()];
    for name in names {
        let last = lines.len() - 1;
        if lines[last].len() + name.len() > 76 {
            lines.push(String::new());
        }
        let last = lines.len() - 1;
        let _ = write!(lines[last], "{name} ");
    }
    let lines: Vec<String> = lines.iter().map(|line| format!("  {}", line.trim_end())).collect();
    format!(
        "On the server, use oak <thing> <action>, for example oak issue list. Things:\n{}\n\n\
         Find a command: oak commands <words>. New here: oak guide.\n{EXIT_CODES}",
        lines.join("\n")
    )
}

pub fn show(session: &Session, topic: Option<&str>, install: bool) -> Done<Report> {
    if let Some(topic) = topic {
        let Some((_, text)) = TOPICS.iter().find(|(name, _)| *name == topic) else {
            let names: Vec<&str> = TOPICS.iter().map(|(name, _)| *name).collect();
            return usage(format!("there is no topic '{topic}'; there is {}", names.join(", ")));
        };
        return Ok(Report::new(text, *text)?);
    }
    if !install {
        return Ok(Report::new(&HOW, HOW)?);
    }
    let path = Workspace::find_root(&session.dir()?)?.join("AGENTS.md");
    let held = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).at(&path),
    };
    let section = format!("{BEGIN}\n{}\n{END}\n", HOW.trim_end());
    let text = match (held.find(BEGIN), held.find(END)) {
        (Some(start), Some(end)) if start < end => {
            let after = held[end + END.len()..].trim_start_matches('\n');
            format!("{}{section}{after}", &held[..start])
        }
        _ if held.trim().is_empty() => section,
        _ => format!("{}\n\n{section}", held.trim_end()),
    };
    if !session.global.dry_run {
        write_file_atomic(&path, text.as_bytes())?;
    }
    let verb = if session.global.dry_run { "would write" } else { "wrote" };
    Ok(Report::new(&json!({ "file": path }), format!("{verb} {}", path.display()))?)
}

struct Known {
    command: String,
    about: String,
}

fn local_commands(command: &clap::Command, above: &str, out: &mut Vec<Known>) {
    for one in command.get_subcommands() {
        let name = format!("{above}{}", one.get_name());
        out.push(Known {
            about: one.get_about().map(ToString::to_string).unwrap_or_default(),
            command: format!("oak {name}"),
        });
        local_commands(one, &format!("{name} "), out);
    }
}

fn all_commands() -> Vec<Known> {
    let mut all = Vec::new();
    local_commands(&Cli::command(), "", &mut all);
    all.extend(registry::entries().iter().map(|entry| Known {
        command: format!("oak {}", command_of(entry)),
        about: entry.spec.summary.to_string(),
    }));
    all
}

pub fn stem(word: &str) -> &str {
    ["ing", "es", "ed", "s"]
        .into_iter()
        .find_map(|end| word.strip_suffix(end).filter(|rest| rest.len() > 2))
        .unwrap_or(word)
}

fn score(known: &Known, words: &[String]) -> usize {
    let name = known.command.to_lowercase();
    let about = known.about.to_lowercase();
    let also = ALSO_CALLED.iter().find(|(command, _)| *command == known.command);
    let also: Vec<&str> = also.into_iter().flat_map(|(_, words)| words.split(' ')).map(stem).collect();
    words
        .iter()
        .map(|word| {
            let word = stem(word);
            if name.split([' ', '-']).any(|part| stem(part) == word) {
                4
            } else if also.contains(&word) {
                3
            } else if name.contains(word) {
                2
            } else {
                usize::from(about.contains(word))
            }
        })
        .sum()
}

pub fn find(words: &[String]) -> Done<Report> {
    let words: Vec<String> = words
        .iter()
        .flat_map(|word| word.split_whitespace())
        .map(str::to_lowercase)
        .collect();
    let mut all = all_commands();
    all.extend(Cli::command().get_arguments().filter_map(|option| {
        Some(Known {
            command: format!("oak ... --{}", option.get_long()?),
            about: option.get_help()?.to_string(),
        })
    }));
    if !words.is_empty() {
        let mut scored: Vec<(usize, Known)> =
            all.into_iter().map(|known| (score(&known, &words), known)).collect();
        scored.retain(|(score, _)| *score > 0);
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        all = scored.into_iter().take(MOST_FOUND).map(|(_, known)| known).collect();
    }
    let mut text = String::new();
    for known in &all {
        let _ = writeln!(text, "{:<34} {}", known.command, known.about);
    }
    if all.is_empty() {
        text.push_str("nothing found; 'oak commands' lists everything");
    }
    let result: Vec<Value> = all
        .iter()
        .map(|known| json!({ "command": known.command, "about": known.about }))
        .collect();
    Ok(Report::new(&result, text)?)
}

fn field_of(argument: &Arg) -> Value {
    let mut field = Map::new();
    let kind = match argument.get_action() {
        ArgAction::SetTrue => "boolean",
        ArgAction::Append => "array",
        _ => "string",
    };
    field.insert("type".to_string(), json!(kind));
    let how = match argument.get_long() {
        Some(long) => format!("--{long}"),
        None => "positional".to_string(),
    };
    field.insert("given_as".to_string(), json!(how));
    if let Some(help) = argument.get_help() {
        field.insert("description".to_string(), json!(help.to_string()));
    }
    Value::Object(field)
}

pub fn schema(words: &[String]) -> Done<Report> {
    let words: Vec<&str> =
        words.iter().flat_map(|word| word.split([' ', '.'])).filter(|word| *word != "oak").collect();
    if let [noun, verb] = words.as_slice()
        && let Some(entry) = find_on_server(noun, verb)
    {
        let result = json!({
            "command": format!("oak {}", command_of(entry)),
            "about": entry.spec.summary,
            "permission": entry.permission,
            "changes_something": !entry.spec.reads(),
            "input": entry.input_schema(),
        });
        let text = serde_json::to_string_pretty(&result)?;
        return Ok(Report::new(&result, text)?);
    }
    let root = Cli::command();
    let mut command = &root;
    for word in &words {
        command = match command.find_subcommand(word) {
            Some(found) => found,
            None => return usage(format!("there is no command 'oak {}'", words.join(" "))),
        };
    }
    let arguments: Vec<&Arg> =
        command.get_arguments().filter(|one| !one.is_global_set()).collect();
    let properties: Map<String, Value> =
        arguments.iter().map(|one| (one.get_id().to_string(), field_of(one))).collect();
    let needed: Vec<String> = arguments
        .iter()
        .filter(|one| one.is_required_set())
        .map(|one| one.get_id().to_string())
        .collect();
    let result = json!({
        "command": format!("oak {}", words.join(" ")),
        "about": command.get_about().map(ToString::to_string),
        "input": { "type": "object", "properties": properties, "required": needed },
    });
    let text = serde_json::to_string_pretty(&result)?;
    Ok(Report::new(&result, text)?)
}

#[cfg(test)]
mod tests {
    use super::{ALSO_CALLED, all_commands, find, schema};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn first(line: &str) -> Result<String, Box<dyn std::error::Error>> {
        let words: Vec<String> = line.split(' ').map(str::to_string).collect();
        Ok(find(&words)?.result[0]["command"].as_str().unwrap_or_default().to_string())
    }

    #[test]
    fn commands_are_found_by_what_they_do() -> TestResult {
        assert_eq!(first("create issue")?, "oak issue create");
        assert_eq!(first("list releases")?, "oak release list");
        assert_eq!(first("undo")?, "oak undo");
        assert_eq!(first("sign up")?, "oak register");
        assert_eq!(first("require approval")?, "oak repo set-policy");
        assert_eq!(first("protect branch")?, "oak repo set-policy");
        assert_eq!(first("trust certificate")?, "oak ... --trust");
        let known: Vec<String> = all_commands().into_iter().map(|known| known.command).collect();
        assert!(ALSO_CALLED.iter().all(|(command, _)| known.iter().any(|one| one == command)));
        assert!(all_commands().iter().all(|known| !known.about.is_empty()));
        Ok(())
    }

    #[test]
    fn every_command_has_a_schema() -> TestResult {
        for known in all_commands() {
            let report = schema(std::slice::from_ref(&known.command))?;
            assert!(report.result["input"].is_object(), "{}", known.command);
        }
        Ok(())
    }
}
