<img src="https://raw.githubusercontent.com/oaktree-scm/.github/main/headers/client.svg">

# client

What people and agents run on their own machine. [Oak](https://github.com/oaktree-scm) is a source control server: source code, reviews, issues, pipelines and releases in one program.

| Crate | What is in it |
|---|---|
| `oaktree-cli` | The `oak` command, also as tools for agents with `oak mcp` |
| `oaktree-workspace` | The checkout on disk: commits, switches, merges, stashes, undo |
| `oaktree-client` | Talks to a server over HTTP/2 and HTTP/3 and signs each request |

```sh
cargo build --release
target/release/oak guide
```

`oak guide` explains the daily work, and `oak commands <words>` finds a command by what it does. There are no hooks on your own machine: checks run in pipelines, before or right after landing. To get all programs at once, see [proof](https://github.com/oaktree-scm/proof).

Tests that need only the disk are here. Those of the whole command against a real server are in [proof](https://github.com/oaktree-scm/proof), and those of a workspace against one are in [server](https://github.com/oaktree-scm/server).

## Work on it

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace
```

The tests use [cargo-nextest](https://nexte.st). The source has no `unsafe` code and no comments; [guard](https://github.com/oaktree-scm/guard) makes the build refuse both.

Oak is version 0.1 and has not been used in production. No license has been chosen yet, so the usual copyright rules apply. Found a security problem? [Report it privately](https://github.com/oaktree-scm/.github/blob/main/SECURITY.md).
