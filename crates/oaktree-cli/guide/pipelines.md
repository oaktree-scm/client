# Pipelines

Pipelines are described in `oak.toml` at the top of the repository. They start by themselves when a
review is opened or updated, when something lands, and in the merge queue.

```toml
[pipelines.check]
on = ["review", "land", "queue"]

[pipelines.check.jobs.test]
run = ["cargo build", "cargo test --workspace"]
image = "rust"
outputs = ["target/report.xml"]

[pipelines.check.jobs.lint]
needs = ["test"]
run = ["cargo clippy"]
```

- Each entry of `run` is one whole shell command, not one word of a command. They run in order until
  one fails.
- `needs` names jobs of the same pipeline that have to pass first.
- A job has no network unless `hosts` names where it may connect to, and gets only the secrets named
  in `secrets`.
- `cpus`, `memory_mb` and `timeout_seconds` limit a job; `labels` choose the runners.
- `outputs` are kept after the job.
- A job is not run again for files that already passed, unless `always_run = true`.
- `on = ["manual"]` starts only when someone asks for it.

```sh
oak pipeline show
oak run start --revision main --pipelines check
oak run get 1
oak job log 1 test
oak run explain 1
```

A job that stays `waiting` says why in `oak run get`. Usually no runner is connected that has its
image and labels. To make a pipeline a condition for landing, see `oak guide rules`.
