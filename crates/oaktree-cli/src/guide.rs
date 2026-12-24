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

const HOW: &str = "\
# Working with Oak

This project is kept in Oak. The command is `oak`.

- `oak status` says where you are and what to do next.
- Edit files, then `oak commit -m \"what and why\"`. There is no staging step; every changed file is
  recorded unless you name paths.
- `oak sync` brings in other people's changes and replays yours on top.
- `oak land` puts your changes on the server. If the branch needs a review, use `oak propose`.
- `oak undo` takes back the last command that changed this workspace. Nothing you committed is lost.
- When something conflicts, `oak resolve` lists the files. Edit them, then `oak resolve <path>` and
  `oak continue`; `oak abort` goes back.
- Add `--json` for machine-readable output and `--dry-run` to only check.
- `oak commands <words>` finds a command; `oak <command> --help` explains it.

";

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

pub fn show(session: &Session, install: bool) -> Done<Report> {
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

fn stem(word: &str) -> &str {
    ["ing", "es", "ed", "s"]
        .into_iter()
        .find_map(|end| word.strip_suffix(end).filter(|rest| rest.len() > 2))
        .unwrap_or(word)
}

fn score(known: &Known, words: &[String]) -> usize {
    let name = known.command.to_lowercase();
    let about = known.about.to_lowercase();
    words
        .iter()
        .map(|word| {
            let word = stem(word);
            if name.split([' ', '-']).any(|part| stem(part) == word) {
                4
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
    use super::{all_commands, find, schema};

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
