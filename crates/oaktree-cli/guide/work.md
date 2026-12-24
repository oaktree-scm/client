# Working with Oak

This project is kept in Oak. The command is `oak`.

- `oak status` says where you are and what to do next.
- Edit files, then `oak commit -m "what and why"`. There is no staging step; every changed file is
  recorded unless you name paths.
- `oak sync` brings in other people's changes and replays yours on top.
- `oak land` puts your changes on the server. If the branch needs a review, use `oak propose`.
- `oak undo` takes back the last command that changed this workspace. Nothing you committed is lost.
- When something conflicts, `oak resolve` lists the files. Edit them, then `oak resolve <path>` and
  `oak continue`; `oak abort` goes back.
- Add `--json` for machine-readable output and `--dry-run` to only check.
- `oak commands <words>` finds a command; `oak <command> --help` explains it.
- `oak guide pipelines`, `oak guide agents` and `oak guide rules` explain those topics.
