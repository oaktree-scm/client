use crate::args::{Cli, Command, Global};
use crate::error::{CliError, Done, usage};
use crate::guide;
use crate::output::{Report, print_line};
use crate::server_ops;
use crate::session::Session;
use clap::Parser;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::io::BufRead;
use std::path::PathBuf;

const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const BAD_JSON: i32 = -32700;
const BAD_METHOD: i32 = -32601;
const BAD_INPUT: i32 = -32602;

const HOW: &str = "Oak keeps source code, reviews, issues, pipelines and releases. \
Find a command with oak_search, read its input with oak_schema, then run it with oak_run. \
Start with oak_run {\"args\": [\"status\"]}. Set dry_run to check a change before making it.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Schema {
    command: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    args: Vec<String>,
    #[serde(default)]
    input: Option<Map<String, Value>>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    dir: Option<PathBuf>,
}

fn tools() -> Value {
    let text = |about: &str| json!({ "type": "string", "description": about });
    json!([
        {
            "name": "oak_search",
            "description": "Find Oak commands by what they do.",
            "inputSchema": {
                "type": "object",
                "properties": { "query": text("A few words, such as 'request review'") },
                "required": ["query"],
            },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "oak_schema",
            "description": "Show the exact input of one Oak command.",
            "inputSchema": {
                "type": "object",
                "properties": { "command": text("Such as 'commit' or 'issue create'") },
                "required": ["command"],
            },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "oak_run",
            "description": "Run an Oak command and get its result as JSON.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Words after 'oak', such as [\"commit\", \"-m\", \"fix\"]",
                    },
                    "input": {
                        "type": "object",
                        "description": "Input for server commands such as 'issue create'",
                    },
                    "dry_run": {
                        "type": "boolean",
                        "description": "Check what would happen without doing it",
                    },
                    "dir": text("Folder to run in"),
                },
                "required": ["args"],
            },
        },
    ])
}

fn run(global: &Global, wanted: Run) -> Done<Report> {
    let words = std::iter::once("oak".to_string()).chain(wanted.args);
    let cli = Cli::try_parse_from(words).map_err(|error| CliError::Usage(error.to_string()))?;
    let global = Global {
        json: true,
        dry_run: cli.global.dry_run || wanted.dry_run,
        server: cli.global.server.or_else(|| global.server.clone()),
        repo: cli.global.repo.or_else(|| global.repo.clone()),
        dir: wanted.dir.or(cli.global.dir).or_else(|| global.dir.clone()),
        trust: cli.global.trust.or_else(|| global.trust.clone()),
    };
    match cli.command {
        Command::Mcp => usage("this is already an MCP server"),
        Command::OnServer(words) => {
            let global = crate::with_options(global, &words);
            let session = Session::new(global, false)?;
            let done = server_ops::run(&session, &words, wanted.input);
            session.save_sessions()?;
            done
        }
        _ if wanted.input.is_some() => usage("only server commands take 'input'; use 'args'"),
        command => {
            let session = Session::new(global, false)?;
            let done = crate::commands::run(&session, command);
            session.save_sessions()?;
            done
        }
    }
}

fn use_tool(global: &Global, params: &Value) -> Result<Value, (i32, String)> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
    let given = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let bad = |error: serde_json::Error| (BAD_INPUT, error.to_string());
    let done = match name {
        "oak_search" => guide::find(&[serde_json::from_value::<Search>(given).map_err(bad)?.query]),
        "oak_schema" => guide::schema(&[serde_json::from_value::<Schema>(given).map_err(bad)?.command]),
        "oak_run" => run(global, serde_json::from_value(given).map_err(bad)?),
        _ => return Err((BAD_INPUT, format!("there is no tool '{name}'"))),
    };
    let (envelope, failed) = match done {
        Ok(report) => (report.envelope(), false),
        Err(error) => (error.envelope(), true),
    };
    Ok(json!({
        "content": [{ "type": "text", "text": envelope.to_string() }],
        "structuredContent": envelope,
        "isError": failed,
    }))
}

fn answer(global: &Global, method: &str, params: &Value) -> Result<Value, (i32, String)> {
    match method {
        "initialize" => {
            let wanted = params.get("protocolVersion").and_then(Value::as_str);
            let protocol = PROTOCOLS
                .iter()
                .find(|known| Some(**known) == wanted)
                .unwrap_or(&PROTOCOLS[0]);
            Ok(json!({
                "protocolVersion": protocol,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "oak", "version": env!("CARGO_PKG_VERSION") },
                "instructions": HOW,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => use_tool(global, params),
        _ => Err((BAD_METHOD, format!("there is no method '{method}'"))),
    }
}

fn reply(global: &Global, line: &str) -> Option<Value> {
    let failure = |id: Value, (code, message): (i32, String)| {
        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
    };
    let request: Value = match serde_json::from_str(line) {
        Ok(request) => request,
        Err(error) => return Some(failure(Value::Null, (BAD_JSON, error.to_string()))),
    };
    let id = request.get("id")?.clone();
    let method = request.get("method").and_then(Value::as_str).unwrap_or_default();
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    Some(match answer(global, method, &params) {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => failure(id, error),
    })
}

pub fn serve(session: &Session) -> Done<Report> {
    let failed = |error: std::io::Error| CliError::File("standard input".to_string(), error);
    for line in std::io::stdin().lock().lines() {
        let line = line.map_err(failed)?;
        if !line.trim().is_empty()
            && let Some(reply) = reply(&session.global, &line)
        {
            print_line(&reply.to_string()).map_err(failed)?;
        }
    }
    Ok(Report::default())
}
