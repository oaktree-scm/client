use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "oak",
    version,
    about = "Source control, reviews, issues, pipelines and releases",
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Clone, Debug, Default)]
pub struct Global {
    #[arg(long, global = true, help = "Print one JSON object instead of text")]
    pub json: bool,
    #[arg(long, global = true, help = "Check what would happen without doing it")]
    pub dry_run: bool,
    #[arg(long, global = true, env = "OAK_SERVER", value_name = "URL", help = "Server to use")]
    pub server: Option<String>,
    #[arg(long, global = true, value_name = "ORG/REPO", help = "Repository to use on the server")]
    pub repo: Option<String>,
    #[arg(
        id = "start-in",
        short = 'C',
        long = "dir",
        global = true,
        value_name = "DIR",
        help = "Run as if started in DIR"
    )]
    pub dir: Option<PathBuf>,
}

#[derive(Args)]
pub struct Trust {
    #[arg(long, value_name = "FILE", help = "Trust the certificates in this PEM file for this server")]
    pub trust: Option<PathBuf>,
}

#[derive(Args)]
pub struct Side {
    #[arg(long, conflicts_with = "theirs", help = "Keep your version")]
    pub mine: bool,
    #[arg(long, help = "Keep the other version")]
    pub theirs: bool,
}

#[derive(Subcommand)]
pub enum StashDo {
    #[command(about = "Put uncommitted work aside")]
    Save {
        #[arg(short, long, default_value = "work in progress")]
        message: String,
    },
    #[command(about = "List what was put aside")]
    List,
    #[command(about = "Bring stashed work back; the newest unless named")]
    Apply { name: Option<String> },
    #[command(about = "Delete a stash")]
    Drop { name: String },
}

#[derive(Subcommand)]
pub enum BisectDo {
    #[command(about = "This change works")]
    Good { revision: Option<String> },
    #[command(about = "This change is broken")]
    Bad { revision: Option<String> },
    #[command(about = "This change can't be tested")]
    Skip { revision: Option<String> },
    #[command(about = "Test with a command: 0 is good, 125 skips, anything else is bad")]
    Run {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    #[command(about = "Go back to where you started")]
    Reset,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(about = "Start a workspace here; existing files are kept and can be committed")]
    Init {
        #[arg(default_value = ".")]
        dir: PathBuf,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long, help = "Name for your changes until you sign in")]
        author: Option<String>,
    },
    #[command(about = "Get a repository from a server")]
    Clone {
        #[arg(help = "<org>/<repo>, or https://<host>/<org>/<repo>")]
        address: String,
        into: Option<PathBuf>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long = "only", value_name = "PATH", help = "Check out only this path; may be repeated")]
        only: Vec<String>,
        #[arg(long = "virtual", conflicts_with = "only", help = "Load each file when it is first read")]
        virtual_files: bool,
        #[command(flatten)]
        trust: Trust,
    },
    #[command(about = "Bring back a virtual checkout, such as after a restart of this machine")]
    Mount {
        dir: Option<PathBuf>,
        #[arg(long, help = "Stay in this command until it is unmounted")]
        foreground: bool,
    },
    #[command(about = "Take a virtual checkout away; your edits are kept for 'oak mount'")]
    Unmount { dir: Option<PathBuf> },
    #[command(about = "Connect this workspace to a repository on a server")]
    Connect {
        #[arg(help = "<org>/<repo>, or https://<host>/<org>/<repo>")]
        address: String,
        #[arg(long, help = "Create the repository first")]
        create: bool,
        #[arg(long, requires = "create", help = "private, internal or public")]
        visibility: Option<String>,
    },
    #[command(about = "Show what changed and what is waiting to land")]
    Status,
    #[command(about = "Record changes; everything changed unless paths are given")]
    Commit {
        #[arg(short, long)]
        message: String,
        paths: Vec<String>,
        #[arg(long)]
        allow_empty: bool,
        #[arg(
            long = "helper",
            value_name = "DIR",
            help = "Credit an agent that helped, by the folder 'oak agent' made for it"
        )]
        helpers: Vec<PathBuf>,
    },
    #[command(about = "Show differences: uncommitted work, since a revision, or between two")]
    Diff {
        from: Option<String>,
        to: Option<String>,
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,
        #[arg(long, default_value_t = 3)]
        context: usize,
        #[arg(long, help = "Only list the files")]
        names: bool,
    },
    #[command(about = "List changes, newest first")]
    Log {
        revision: Option<String>,
        #[arg(long, value_name = "PATH", help = "Only changes to this file")]
        path: Option<String>,
        #[arg(long, requires = "path", help = "Go on with the file it was copied or moved from")]
        follow: bool,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    #[command(about = "Show one change, or a file as it was in that change")]
    Show {
        #[arg(default_value = "HEAD")]
        revision: String,
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        #[arg(long, default_value_t = 3)]
        context: usize,
    },
    #[command(about = "Show who last changed each line")]
    Blame {
        path: String,
        #[arg(long)]
        revision: Option<String>,
    },
    #[command(about = "Search the contents of files")]
    Search {
        query: String,
        #[arg(long)]
        revision: Option<String>,
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,
        #[arg(short = 'n', long, default_value_t = 100)]
        limit: usize,
    },
    #[command(about = "List branches, or create, rename or delete one")]
    Branch {
        name: Option<String>,
        #[arg(long, value_name = "REVISION", requires = "name")]
        at: Option<String>,
        #[arg(long, value_name = "NAME", requires = "name", conflicts_with_all = ["at", "delete"])]
        rename_to: Option<String>,
        #[arg(long, requires = "name", conflicts_with = "at")]
        delete: bool,
        #[arg(long, requires = "delete", help = "Delete even if its changes are nowhere else")]
        force: bool,
    },
    #[command(about = "Go to a branch, tag or change")]
    Switch {
        target: String,
        #[arg(short, long, help = "Create the branch here first")]
        create: bool,
    },
    #[command(about = "List tags, or create or delete one")]
    Tag {
        name: Option<String>,
        #[arg(long, value_name = "REVISION", requires = "name")]
        at: Option<String>,
        #[arg(long, requires = "name", conflicts_with = "at")]
        delete: bool,
    },
    #[command(about = "Merge another branch or change into this one")]
    Merge {
        source: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    #[command(about = "Replay your changes on top of another revision")]
    Rebase { onto: String },
    #[command(about = "Copy changes onto this branch")]
    CherryPick {
        #[arg(required = true)]
        revisions: Vec<String>,
    },
    #[command(about = "Make a change that undoes an earlier one")]
    Revert { revision: String },
    #[command(about = "Put files back as they were")]
    Restore {
        #[arg(required = true)]
        paths: Vec<String>,
        #[arg(long, value_name = "REVISION")]
        from: Option<String>,
    },
    #[command(about = "Put uncommitted work aside and bring it back")]
    Stash {
        #[command(subcommand)]
        action: Option<StashDo>,
    },
    #[command(about = "Undo the last command that changed this workspace")]
    Undo {
        #[arg(long, help = "List what can be undone")]
        list: bool,
    },
    #[command(about = "Do again what was undone")]
    Redo,
    #[command(about = "Find the change that broke something")]
    Bisect {
        #[command(subcommand)]
        action: BisectDo,
    },
    #[command(about = "List conflicts, or mark files as resolved")]
    Resolve {
        paths: Vec<String>,
        #[command(flatten)]
        side: Side,
    },
    #[command(about = "Go on after resolving conflicts")]
    Continue {
        #[arg(short, long)]
        message: Option<String>,
    },
    #[command(about = "Give up the operation in progress and go back")]
    Abort,
    #[command(about = "Show or choose which paths are checked out")]
    Sparse {
        paths: Vec<String>,
        #[arg(long, conflicts_with = "paths", help = "Check out everything")]
        full: bool,
    },
    #[command(about = "Get new changes from the server and replay yours on top")]
    Sync,
    #[command(about = "Put your changes on the server's branch")]
    Land {
        #[arg(long, value_name = "BRANCH")]
        onto: Option<String>,
    },
    #[command(about = "Upload your changes without landing them")]
    Share,
    #[command(about = "Ask for a review of your changes, or upload a new version of one")]
    Propose {
        #[arg(long, help = "Defaults to the first line of your last change")]
        title: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long, value_name = "BRANCH", help = "Branch to land on")]
        onto: Option<String>,
        #[arg(long = "reviewer", value_name = "ACCOUNT")]
        reviewers: Vec<String>,
        #[arg(long)]
        draft: bool,
        #[arg(long, value_name = "NUMBER", conflicts_with = "draft", help = "Upload a new version of this review")]
        review: Option<u64>,
    },
    #[command(about = "Check every stored object of this workspace")]
    Fsck,
    #[command(about = "Sign in on this machine; someone signed in approves the code it shows")]
    Login {
        #[arg(value_name = "URL")]
        address: Option<String>,
        #[arg(long, help = "Name for this machine")]
        label: Option<String>,
        #[arg(long, value_name = "ORG", help = "Approve through this organization's identity provider")]
        sso: Option<String>,
        #[command(flatten)]
        trust: Trust,
    },
    #[command(about = "Forget this machine's key and remove it from your account")]
    Logout {
        #[arg(long, help = "Forget it here even if the server can't be told")]
        force: bool,
    },
    #[command(about = "Open an account")]
    Register {
        name: String,
        #[arg(value_name = "URL")]
        address: Option<String>,
        #[arg(long, help = "Invitation code")]
        code: Option<String>,
        #[arg(long)]
        display_name: Option<String>,
        #[command(flatten)]
        trust: Trust,
    },
    #[command(about = "Get back into an account with a recovery code")]
    Recover {
        code: String,
        #[arg(value_name = "URL")]
        address: Option<String>,
        #[command(flatten)]
        trust: Trust,
    },
    #[command(about = "Show who you are signed in as")]
    Whoami,
    #[command(about = "Make an agent that works under your name, with its own key and token")]
    Agent {
        name: String,
        #[arg(long, value_name = "DIR", help = "A new folder for its key and token")]
        into: PathBuf,
        #[arg(long, help = "The model it runs on")]
        model: Option<String>,
        #[arg(long, help = "The program that runs it")]
        harness: Option<String>,
        #[arg(long, value_name = "SECONDS", help = "How long it may work")]
        ttl_seconds: Option<u64>,
        #[arg(long, help = "Not only in this repository")]
        everywhere: bool,
    },
    #[command(about = "Show or choose a nearby cache for downloads")]
    Cache {
        #[arg(value_name = "URL", help = "https://<host>, or unix:<path> for a cache on this machine")]
        address: Option<String>,
        #[arg(long, conflicts_with = "address", help = "Stop using a cache")]
        off: bool,
        #[command(flatten)]
        trust: Trust,
    },
    #[command(about = "Follow events as they happen")]
    Watch {
        #[arg(long, value_name = "SEQUENCE", help = "Start after this event")]
        after: Option<u64>,
        #[arg(long, conflicts_with = "repo", help = "Follow a whole organization")]
        org: Option<String>,
        #[arg(long, value_name = "N", help = "Stop after this many events")]
        count: Option<usize>,
        #[arg(long, value_name = "SECONDS", help = "Stop after this long")]
        seconds: Option<u64>,
    },
    #[command(about = "Add a file to a draft release")]
    Upload {
        tag: String,
        file: PathBuf,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "application/octet-stream")]
        content_type: String,
    },
    #[command(about = "Download a file of a release")]
    Download {
        tag: String,
        name: String,
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    #[command(about = "Save a whole repository as a signed archive")]
    Export { output: PathBuf },
    #[command(about = "Create a repository from a signed archive")]
    Import {
        archive: PathBuf,
        #[arg(long)]
        org: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
    #[command(about = "Find commands by what they do")]
    Commands { words: Vec<String> },
    #[command(about = "Show the exact input of a command as JSON Schema")]
    Schema {
        #[arg(required = true)]
        command: Vec<String>,
    },
    #[command(about = "Explain how to work with Oak")]
    Guide {
        #[arg(long, help = "Write it into AGENTS.md at the top of this workspace")]
        install: bool,
    },
    #[command(about = "Serve these commands to an agent over standard input and output (MCP)")]
    Mcp,
    #[command(external_subcommand)]
    OnServer(Vec<String>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn clashes(command: &clap::Command, global: &[String], path: &str, found: &mut Vec<String>) {
        for inner in command.get_subcommands() {
            let path = format!("{path} {}", inner.get_name());
            let own = inner.get_arguments().map(|arg| arg.get_id().to_string());
            found.extend(own.filter(|id| global.contains(id)).map(|id| format!("{path}: {id}")));
            clashes(inner, global, &path, found);
        }
    }

    #[test]
    fn no_command_reuses_the_name_of_a_global_option() {
        let command = Cli::command();
        let global: Vec<String> = command
            .get_arguments()
            .filter(|arg| arg.is_global_set())
            .map(|arg| arg.get_id().to_string())
            .collect();
        assert_eq!(global.len(), 5);
        let mut found = Vec::new();
        clashes(&command, &global, "oak", &mut found);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_folder_is_not_also_the_place_to_start_in() -> Result<(), clap::Error> {
        let given = Cli::try_parse_from(["oak", "-C", "there", "unmount", "large"])?;
        assert_eq!(given.global.dir, Some(PathBuf::from("there")));
        assert!(matches!(given.command, Command::Unmount { dir: Some(dir) } if dir.ends_with("large")));
        assert!(Cli::try_parse_from(["oak", "init", "new"])?.global.dir.is_none());
        Ok(())
    }
}
