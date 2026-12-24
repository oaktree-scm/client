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
        long,
        global = true,
        value_name = "FILE",
        help = "Trust the certificates in this PEM file for this server, from now on"
    )]
    pub trust: Option<PathBuf>,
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
        #[arg(short, long, default_value = "work in progress", help = "What to call it")]
        message: String,
    },
    #[command(about = "List what was put aside")]
    List,
    #[command(about = "Bring stashed work back and take it off the list")]
    Apply {
        #[arg(help = "Its name in 'oak stash list'; the newest unless given")]
        name: Option<String>,
    },
    #[command(about = "Delete a stash")]
    Drop {
        #[arg(help = "Its name in 'oak stash list'")]
        name: String,
    },
}

#[derive(Subcommand)]
pub enum BisectDo {
    #[command(about = "This change works")]
    Good {
        #[arg(help = "The one checked out unless given")]
        revision: Option<String>,
    },
    #[command(about = "This change is broken")]
    Bad {
        #[arg(help = "The one checked out unless given")]
        revision: Option<String>,
    },
    #[command(about = "This change can't be tested")]
    Skip {
        #[arg(help = "The one checked out unless given")]
        revision: Option<String>,
    },
    #[command(about = "Test with a command: 0 is good, 125 skips, anything else is bad")]
    Run {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, help = "The command and its arguments")]
        command: Vec<String>,
    },
    #[command(about = "Go back to where you started")]
    Reset,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(about = "Start a workspace here; existing files are kept and can be committed")]
    Init {
        #[arg(default_value = ".", help = "Folder to start in; made if it is missing")]
        dir: PathBuf,
        #[arg(long, default_value = "main", help = "Name of the first branch")]
        branch: String,
        #[arg(long, help = "Name for your changes until you sign in")]
        author: Option<String>,
    },
    #[command(about = "Get a repository from a server")]
    Clone {
        #[arg(help = "<org>/<repo>, or https://<host>/<org>/<repo>")]
        address: String,
        #[arg(help = "Folder to put it in; named after the repository unless given")]
        into: Option<PathBuf>,
        #[arg(long, help = "Branch to check out; the repository's default unless given")]
        branch: Option<String>,
        #[arg(long = "only", value_name = "PATH", help = "Check out only this path; may be repeated")]
        only: Vec<String>,
        #[arg(long = "virtual", conflicts_with = "only", help = "Load each file when it is first read")]
        virtual_files: bool,
    },
    #[command(about = "Bring back a virtual checkout, such as after a restart of this machine")]
    Mount {
        #[arg(help = "Folder of the checkout; this one unless given")]
        dir: Option<PathBuf>,
        #[arg(long, help = "Stay in this command until it is unmounted")]
        foreground: bool,
    },
    #[command(about = "Take a virtual checkout away; your edits are kept for 'oak mount'")]
    Unmount {
        #[arg(help = "Folder of the checkout; this one unless given")]
        dir: Option<PathBuf>,
    },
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
        #[arg(short, long, help = "What you changed and why; the first line is the title")]
        message: String,
        #[arg(help = "Record only these files or folders")]
        paths: Vec<String>,
        #[arg(long, help = "Record a change even if no file changed")]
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
        #[arg(help = "Compare from this revision; your last commit unless given")]
        from: Option<String>,
        #[arg(help = "Compare to this revision; your files unless given")]
        to: Option<String>,
        #[arg(long = "path", value_name = "PATH", help = "Only this file or folder; may be repeated")]
        paths: Vec<String>,
        #[arg(long, default_value_t = 3, help = "Unchanged lines to show around each difference")]
        context: usize,
        #[arg(long, help = "Only list the files")]
        names: bool,
    },
    #[command(about = "List changes, newest first")]
    Log {
        #[arg(help = "Start here; what is checked out unless given")]
        revision: Option<String>,
        #[arg(long, value_name = "PATH", help = "Only changes to this file")]
        path: Option<String>,
        #[arg(long, requires = "path", help = "Go on with the file it was copied or moved from")]
        follow: bool,
        #[arg(short = 'n', long, default_value_t = 20, help = "Most changes to list")]
        limit: usize,
    },
    #[command(about = "Show one change, or a file as it was in that change")]
    Show {
        #[arg(default_value = "HEAD", help = "A branch, tag or change")]
        revision: String,
        #[arg(long, value_name = "PATH", help = "Print this file instead of the change")]
        file: Option<String>,
        #[arg(long, default_value_t = 3, help = "Unchanged lines to show around each difference")]
        context: usize,
    },
    #[command(about = "Show who last changed each line")]
    Blame {
        #[arg(help = "The file")]
        path: String,
        #[arg(long, help = "As it was in this revision")]
        revision: Option<String>,
    },
    #[command(about = "Search the contents of files")]
    Search {
        #[arg(help = "Text to look for")]
        query: String,
        #[arg(long, help = "Search this revision; what is checked out unless given")]
        revision: Option<String>,
        #[arg(long = "path", value_name = "PATH", help = "Only this file or folder; may be repeated")]
        paths: Vec<String>,
        #[arg(short = 'n', long, default_value_t = 100, help = "Most lines to list")]
        limit: usize,
    },
    #[command(about = "List branches, or create, rename or delete one")]
    Branch {
        #[arg(help = "The branch; leave out to list them")]
        name: Option<String>,
        #[arg(long, value_name = "REVISION", requires = "name", help = "Start it here instead of at the current change")]
        at: Option<String>,
        #[arg(long, value_name = "NAME", requires = "name", conflicts_with_all = ["at", "delete"], help = "Give the branch this name")]
        rename_to: Option<String>,
        #[arg(long, requires = "name", conflicts_with = "at", help = "Delete the branch")]
        delete: bool,
        #[arg(long, requires = "delete", help = "Delete even if its changes are nowhere else")]
        force: bool,
    },
    #[command(about = "Go to a branch, tag or change")]
    Switch {
        #[arg(help = "A branch, tag or change")]
        target: String,
        #[arg(short, long, help = "Create the branch here first")]
        create: bool,
    },
    #[command(about = "List tags, or create or delete one")]
    Tag {
        #[arg(help = "The tag; leave out to list them")]
        name: Option<String>,
        #[arg(long, value_name = "REVISION", requires = "name", help = "Tag this instead of the current change")]
        at: Option<String>,
        #[arg(long, requires = "name", conflicts_with = "at", help = "Delete the tag")]
        delete: bool,
        #[arg(long, requires = "name", conflicts_with = "delete", help = "Put it on the server too, where it can't be moved")]
        share: bool,
    },
    #[command(about = "Merge another branch or change into this one")]
    Merge {
        #[arg(help = "The branch or change to merge")]
        source: String,
        #[arg(short, long, help = "What the merge is for")]
        message: Option<String>,
    },
    #[command(about = "Replay your changes on top of another revision")]
    Rebase {
        #[arg(help = "The branch or change to start from")]
        onto: String,
    },
    #[command(about = "Copy changes onto this branch")]
    CherryPick {
        #[arg(required = true, help = "The changes to copy, oldest first")]
        revisions: Vec<String>,
    },
    #[command(about = "Make a change that undoes an earlier one")]
    Revert {
        #[arg(help = "The change to undo")]
        revision: String,
    },
    #[command(about = "Put files back as they were")]
    Restore {
        #[arg(required = true, help = "Files or folders to put back")]
        paths: Vec<String>,
        #[arg(long, value_name = "REVISION", help = "Take them from this revision; your last commit unless given")]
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
        #[arg(help = "Files you have fixed; leave out to list the conflicts")]
        paths: Vec<String>,
        #[command(flatten)]
        side: Side,
    },
    #[command(about = "Go on after resolving conflicts")]
    Continue {
        #[arg(short, long, help = "Message for the finished change")]
        message: Option<String>,
    },
    #[command(about = "Give up the operation in progress and go back")]
    Abort,
    #[command(about = "Show or choose which paths are checked out")]
    Sparse {
        #[arg(help = "Check out only these; leave out to show the choice")]
        paths: Vec<String>,
        #[arg(long, conflicts_with = "paths", help = "Check out everything")]
        full: bool,
    },
    #[command(about = "Get new changes from the server and replay yours on top")]
    Sync,
    #[command(about = "Put your changes on the server's branch")]
    Land {
        #[arg(long, value_name = "BRANCH", help = "Branch to land on, made if it is new; unless given, the server's branch of the same name or else its default")]
        onto: Option<String>,
    },
    #[command(about = "Ask for a review of your changes, or upload a new version of one")]
    Propose {
        #[arg(long, help = "Defaults to the first line of your last change")]
        title: Option<String>,
        #[arg(long, help = "Defaults to the rest of the message of your last change")]
        description: Option<String>,
        #[arg(long, value_name = "BRANCH", help = "Branch to land on")]
        onto: Option<String>,
        #[arg(long = "reviewer", value_name = "ACCOUNT", help = "Ask this person; may be repeated")]
        reviewers: Vec<String>,
        #[arg(long, help = "Nobody can land it until it is marked as ready")]
        draft: bool,
        #[arg(long, conflicts_with = "review", help = "Open it even if one of your reviews has some of these changes")]
        separate: bool,
        #[arg(long, value_name = "NUMBER", conflicts_with = "draft", help = "Upload a new version of this review")]
        review: Option<u64>,
    },
    #[command(about = "Check every stored object of this workspace")]
    Fsck,
    #[command(about = "Sign in on this machine; someone signed in approves the code it shows")]
    Login {
        #[arg(value_name = "URL", help = "https://<host>; the server of this workspace unless given")]
        address: Option<String>,
        #[arg(long, help = "Name for this machine")]
        label: Option<String>,
        #[arg(long, value_name = "ORG", help = "Approve through this organization's identity provider")]
        sso: Option<String>,
    },
    #[command(about = "Forget this machine's key and remove it from your account")]
    Logout {
        #[arg(long, help = "Forget it here even if the server can't be told")]
        force: bool,
    },
    #[command(about = "Open an account")]
    Register {
        #[arg(help = "The account name you want")]
        name: String,
        #[arg(value_name = "URL", help = "https://<host>; the server of this workspace unless given")]
        address: Option<String>,
        #[arg(long, help = "Invitation code")]
        code: Option<String>,
        #[arg(long, help = "Your name as others see it")]
        display_name: Option<String>,
    },
    #[command(about = "Get back into an account with a recovery code")]
    Recover {
        #[arg(help = "The code from 'oak account invite'")]
        code: String,
        #[arg(value_name = "URL", help = "https://<host>; the server of this workspace unless given")]
        address: Option<String>,
    },
    #[command(about = "Show who you are signed in as")]
    Whoami,
    #[command(about = "Give an agent its own key and only the access it needs")]
    Agent {
        #[arg(help = "What to call it")]
        name: String,
        #[arg(long, value_name = "DIR", help = "A new folder for its key; the agent runs with OAK_HOME set to it")]
        into: PathBuf,
        #[arg(long = "path", value_name = "PATH", help = "It may change files only under this path; may be repeated")]
        paths: Vec<String>,
        #[arg(long = "allow", value_name = "PERMISSION", value_delimiter = ',', help = "Exactly these permissions; usually what the 'write' role has")]
        allow: Vec<String>,
        #[arg(long, help = "The model it runs on")]
        model: Option<String>,
        #[arg(long, help = "The program that runs it")]
        harness: Option<String>,
        #[arg(long, value_name = "SECONDS", help = "How long it may work; at most as long as your own session")]
        ttl_seconds: Option<u64>,
        #[arg(long, help = "Not only in this repository")]
        everywhere: bool,
        #[arg(long, conflicts_with_all = ["ttl_seconds", "everywhere", "allow", "model", "harness"], help = "Make an account of the organization, which works until someone removes it")]
        lasting: bool,
    },
    #[command(about = "Make or show the key of an app, or sign in with it")]
    AppKey {
        #[arg(value_name = "FILE", help = "Where the app keeps its private key; made if it isn't there")]
        file: PathBuf,
        #[arg(long, value_name = "INSTALLATION", help = "Make a proof for one request, good for a few minutes")]
        prove: Option<String>,
        #[arg(long, value_name = "INSTALLATION", conflicts_with = "prove", requires = "into", help = "Get a token to work where the app is installed")]
        sign_in: Option<String>,
        #[arg(long, value_name = "DIR", requires = "sign_in", help = "Folder for the token; the app runs with OAK_HOME set to it")]
        into: Option<PathBuf>,
    },
    #[command(about = "Show or choose a nearby cache for downloads")]
    Cache {
        #[arg(value_name = "URL", help = "https://<host>, or unix:<path> for a cache on this machine")]
        address: Option<String>,
        #[arg(long, conflicts_with = "address", help = "Stop using a cache")]
        off: bool,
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
        #[arg(help = "The tag of the release")]
        tag: String,
        #[arg(help = "The file on this machine")]
        file: PathBuf,
        #[arg(long, help = "Name in the release; the same unless given")]
        name: Option<String>,
        #[arg(long, default_value = "application/octet-stream", help = "Its media type")]
        content_type: String,
    },
    #[command(about = "Download a file of a release")]
    Download {
        #[arg(help = "The tag of the release")]
        tag: String,
        #[arg(help = "The file in the release")]
        name: String,
        #[arg(short, long, value_name = "FILE", help = "Where to put it; the same name here unless given")]
        output: Option<PathBuf>,
    },
    #[command(about = "Save a whole repository as a signed archive")]
    Export {
        #[arg(help = "File to write")]
        output: PathBuf,
    },
    #[command(about = "Create a repository from a signed archive")]
    Import {
        #[arg(help = "A file that 'oak export' wrote")]
        archive: PathBuf,
        #[arg(long, help = "Put it in this organization")]
        org: Option<String>,
        #[arg(long, help = "Name for the repository; the same unless given")]
        name: Option<String>,
    },
    #[command(about = "Find commands by what they do")]
    Commands {
        #[arg(help = "What it should do")]
        words: Vec<String>,
    },
    #[command(about = "Show the exact input of a command as JSON Schema")]
    Schema {
        #[arg(required = true, help = "The command, such as 'issue create'")]
        command: Vec<String>,
    },
    #[command(about = "Explain how to work with Oak, or one topic: pipelines, agents, rules")]
    Guide {
        #[arg(conflicts_with = "install", help = "What to explain; the daily work unless given")]
        topic: Option<String>,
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
        assert_eq!(global.len(), 6);
        let mut found = Vec::new();
        clashes(&command, &global, "oak", &mut found);
        assert!(found.is_empty(), "{found:?}");
    }

    fn unexplained(command: &clap::Command, path: &str, found: &mut Vec<String>) {
        for inner in command.get_subcommands() {
            let path = format!("{path} {}", inner.get_name());
            if inner.get_about().is_none() {
                found.push(path.clone());
            }
            let bare = inner.get_arguments().filter(|arg| arg.get_help().is_none());
            found.extend(bare.map(|arg| format!("{path}: {}", arg.get_id())));
            unexplained(inner, &path, found);
        }
    }

    #[test]
    fn every_command_and_argument_is_explained() {
        let mut found = Vec::new();
        unexplained(&Cli::command(), "oak", &mut found);
        assert!(found.is_empty(), "{found:#?}");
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
