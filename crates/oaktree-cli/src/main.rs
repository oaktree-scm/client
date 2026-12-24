mod args;
mod commands;
mod error;
mod guide;
mod home;
mod mcp;
mod output;
mod server_ops;
mod session;
mod text;

use args::{Cli, Command, Global};
use clap::error::ErrorKind;
use clap::{CommandFactory, FromArgMatches};
use error::{CliError, Done};
use output::{Exit, Report};
use session::Session;
use std::process::ExitCode;

fn with_options(global: Global, words: &[String]) -> Global {
    let Some(also) = server_ops::early_options(words) else {
        let has = |name: &str| words.iter().any(|word| word == name);
        return Global {
            json: global.json || has("--json"),
            ..global
        };
    };
    Global {
        json: global.json || also.json,
        dry_run: global.dry_run || also.dry_run,
        server: also.server.or(global.server),
        repo: also.repo.or(global.repo),
        dir: global.dir,
        trust: also.trust.or(global.trust),
    }
}

fn execute(global: Global, command: Command) -> Done<Report> {
    let session = Session::new(global, true)?;
    let done = commands::run(&session, command);
    let saved = session.save_sessions();
    let report = done?;
    saved?;
    session.keep_trust()?;
    Ok(report)
}

fn print(report: &Report, json: bool) -> std::io::Result<()> {
    if json {
        return output::print_line(&report.envelope().to_string());
    }
    match &report.raw {
        Some(bytes) => output::print_bytes(bytes),
        None => output::print_line(&report.readable()),
    }
}

fn print_failure(error: &CliError, json: bool) -> std::io::Result<()> {
    if json {
        return output::print_line(&error.envelope().to_string());
    }
    output::tell(&format!("oak: {error}"));
    let next = error.next();
    if !next.is_empty() {
        output::tell(&output::next_lines(&next));
    }
    Ok(())
}

fn read_arguments() -> Result<Cli, clap::Error> {
    let matches = Cli::command().after_help(guide::servers_part()).try_get_matches()?;
    Cli::from_arg_matches(&matches)
}

fn main() -> ExitCode {
    let cli = match read_arguments() {
        Ok(cli) => cli,
        Err(error) => {
            let is_help = matches!(error.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion);
            let wants_json = std::env::args().any(|word| word == "--json");
            if wants_json && !is_help {
                let error = CliError::Usage(error.to_string());
                let _ = print_failure(&error, true);
            } else {
                let _ = error.print();
            }
            return if is_help { Exit::Fine.into() } else { Exit::Usage.into() };
        }
    };
    let global = match &cli.command {
        Command::OnServer(words) => with_options(cli.global, words),
        _ => cli.global,
    };
    let json = global.json;
    let is_mcp = matches!(cli.command, Command::Mcp);
    let (printed, exit) = match execute(global, cli.command) {
        Ok(_) if is_mcp => (Ok(()), Exit::Fine),
        Ok(report) => (print(&report, json), report.exit),
        Err(error) => (print_failure(&error, json), error.class().1),
    };
    match printed {
        Ok(()) => exit.into(),
        Err(_) => Exit::Failed.into(),
    }
}
