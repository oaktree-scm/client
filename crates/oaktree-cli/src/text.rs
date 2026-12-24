use oaktree_client::now_ns;
use oaktree_core::{DiffLineKind, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_derive::BlameArtifact;
use oaktree_merge::PathConflict;
use oaktree_platform::browse::{FileDiff, FileStatus};
use oaktree_platform::landing::LandReport;
use oaktree_workspace::{
    ChangesetSummary, IntegrationReport, IntegrationResult, WorkspaceDiffFile, WorkspaceStatus,
};
use serde_json::Value;
use std::fmt::Write;

const SHORT: usize = 12;

pub fn short(id: &ObjectId) -> String {
    id.to_hex()[..SHORT].to_string()
}

pub fn plural(count: usize, one: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {one}s")
    }
}

pub fn branch(name: &str) -> &str {
    name.strip_prefix("heads/").or_else(|| name.strip_prefix("tags/")).unwrap_or(name)
}

pub fn time(ns: i64) -> String {
    let seconds = ns.div_euclid(1_000_000_000);
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let (hour, minute, second) = (rest / 3600, rest / 60 % 60, rest % 60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}Z")
}

pub fn how_long_until(ns: i64) -> String {
    let seconds = (ns - now_ns()).max(0) / 1_000_000_000;
    if seconds >= 120 {
        format!("{} minutes", seconds / 60)
    } else {
        format!("{seconds} seconds")
    }
}

fn files(out: &mut String, label: &str, paths: &[RepoPath]) {
    for path in paths {
        let _ = writeln!(out, "  {label:<10} {path}");
    }
}

pub fn status(status: &WorkspaceStatus, waiting: usize, connected: bool) -> String {
    let mut out = String::new();
    let _ = match (&status.head_changeset, status.detached) {
        (Some(id), true) => writeln!(out, "at {} (no branch)", short(id)),
        (Some(id), false) => writeln!(out, "on {} at {}", branch(&status.active_branch), short(id)),
        (None, _) => writeln!(out, "on {}, no commits yet", branch(&status.active_branch)),
    };
    if let Some(command) = &status.in_progress {
        let _ = writeln!(out, "{command} is in progress");
    }
    files(&mut out, "conflict", &status.unresolved);
    files(&mut out, "added", &status.added);
    let modified: Vec<RepoPath> = status
        .modified
        .iter()
        .filter(|path| !status.unresolved.contains(path))
        .cloned()
        .collect();
    files(&mut out, "modified", &modified);
    files(&mut out, "deleted", &status.deleted);
    for path in &status.untrackable {
        let _ = writeln!(out, "  {:<10} {path}", "unusable");
    }
    if status.is_clean() {
        out.push_str("nothing to commit\n");
    }
    if waiting > 0 && connected {
        let _ = writeln!(out, "{} waiting to land", plural(waiting, "change"));
    }
    out
}

pub fn diff(changes: &[WorkspaceDiffFile]) -> String {
    let mut out = String::new();
    for file in changes {
        let _ = writeln!(out, "{} {}", file.status, file.path);
        if file.binary {
            out.push_str("binary file\n");
        }
        for hunk in &file.hunks {
            let start = |line: usize, count: usize| if count == 0 { line.saturating_sub(1) } else { line };
            let _ = writeln!(
                out,
                "@@ -{},{} +{},{} @@",
                start(hunk.old_start, hunk.old_lines),
                hunk.old_lines,
                start(hunk.new_start, hunk.new_lines),
                hunk.new_lines
            );
            for line in &hunk.lines {
                let sign = match line.kind {
                    DiffLineKind::Context => ' ',
                    DiffLineKind::Delete => '-',
                    DiffLineKind::Insert => '+',
                };
                let _ = writeln!(out, "{sign}{}", line.content);
            }
        }
    }
    out
}

pub fn names(changes: &[WorkspaceDiffFile]) -> String {
    let mut out = String::new();
    for file in changes {
        let _ = writeln!(out, "{:<10} {}", file.status, file.path);
    }
    out
}

pub fn change(summary: &ChangesetSummary) -> String {
    let mut out = format!("change  {}\n", summary.id);
    if summary.parents.len() > 1 {
        let parents: Vec<String> = summary.parents.iter().map(short).collect();
        let _ = writeln!(out, "merges  {}", parents.join(" "));
    }
    let _ = writeln!(out, "author  {}", summary.author);
    let _ = writeln!(out, "date    {}", time(summary.timestamp_ns));
    out.push('\n');
    for line in summary.message.lines() {
        let _ = writeln!(out, "    {line}");
    }
    out
}

pub fn log(changes: &[ChangesetSummary]) -> String {
    let mut out = String::new();
    for one in changes {
        let subject = one.message.lines().next().unwrap_or_default();
        let _ = writeln!(
            out,
            "{}  {}  {:<16} {subject}",
            short(&one.id),
            time(one.timestamp_ns),
            one.author
        );
    }
    out
}

pub fn blame(blame: &BlameArtifact, contents: &[u8]) -> String {
    let text = String::from_utf8_lossy(contents);
    let mut lines = text.lines();
    let mut out = String::new();
    for span in &blame.spans {
        for offset in 0..span.line_count {
            let _ = writeln!(
                out,
                "{}  {}  {:<16} {:>5}  {}",
                short(&span.origin_changeset),
                &time(span.timestamp_ns)[..10],
                span.author,
                span.start_line + offset,
                lines.next().unwrap_or_default()
            );
        }
    }
    out
}

pub fn conflicts(conflicts: &[PathConflict]) -> String {
    let mut out = String::new();
    for conflict in conflicts {
        let why = match conflict {
            PathConflict::ModifyDelete { modified_in_ours, .. } => {
                if *modified_in_ours {
                    "changed by you, deleted by them"
                } else {
                    "deleted by you, changed by them"
                }
            }
            PathConflict::ModeConflict { .. } => "the kind of file changed on both sides",
            PathConflict::BinaryOrSymlinkConflict { .. } => "not text, and changed on both sides",
            PathConflict::ContentConflict { .. } => "the same lines changed on both sides",
            PathConflict::FileDirectoryCollision { .. } => "a file on one side, a folder on the other",
        };
        let _ = writeln!(out, "  conflict   {}: {why}", conflict.path());
    }
    out
}

pub fn outcome(verb: &str, report: &IntegrationReport) -> String {
    let at = report.head.as_ref().map(|id| format!("; now at {}", short(id))).unwrap_or_default();
    match report.result {
        IntegrationResult::AlreadyUpToDate => format!("{verb}: nothing to do"),
        IntegrationResult::FastForwarded => format!("{verb}: moved forward{at}"),
        IntegrationResult::Completed => format!("{verb}: done{at}"),
        IntegrationResult::Conflicted => {
            format!("{verb}: stopped by conflicts\n{}", conflicts(&report.conflicts))
        }
    }
}

pub fn landing(report: &LandReport, onto: &str) -> String {
    match report {
        LandReport::Landed { receipt } => format!(
            "landed {} on {onto}; now at {}",
            plural(receipt.landed_stack.len(), "change"),
            short(&receipt.landed_changeset_id)
        ),
        LandReport::AlreadyLanded { changes } => {
            format!("{} had already landed on {onto}", plural(changes.len(), "change"))
        }
        LandReport::Ready {
            needs_rebase,
            files_changed,
            changes,
            ..
        } => {
            let how = if *needs_rebase { ", on top of what landed since" } else { "" };
            let (changes, files) = (plural(*changes, "change"), plural(*files_changed, "file"));
            format!("{changes} can land on {onto}{how}: {files}")
        }
        LandReport::Conflicted { conflicts: found, reason, .. } => {
            let reason = reason.as_deref().unwrap_or_default();
            format!("this can't land on {onto} yet\n{}{reason}", conflicts(found))
        }
    }
}

pub fn file_diffs(changes: Vec<FileDiff>) -> String {
    let shown: Vec<WorkspaceDiffFile> = changes
        .into_iter()
        .map(|change| {
            let status = match (change.status, &change.copied) {
                (_, Some(from)) if from.moved => format!("moved from {} to", from.source),
                (_, Some(from)) => format!("copied from {} to", from.source),
                (FileStatus::Added, None) => "added".to_string(),
                (FileStatus::Modified, None) => "modified".to_string(),
                (FileStatus::Deleted, None) => "deleted".to_string(),
            };
            WorkspaceDiffFile {
                path: change.path,
                status,
                binary: change.binary_or_large,
                hunks: change.hunks,
            }
        })
        .collect();
    if shown.is_empty() { "no differences\n".to_string() } else { diff(&shown) }
}

fn is_plain(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().all(|item| !item.is_object() && !item.is_array()),
        Value::Object(fields) => fields.is_empty(),
        _ => true,
    }
}

fn plain(name: &str, value: &Value) -> String {
    match value {
        Value::Null => "-".to_string(),
        Value::String(text) => text.clone(),
        Value::Number(number) if name.ends_with("_ns") => {
            number.as_i64().map_or_else(|| number.to_string(), time)
        }
        Value::Array(items) if items.is_empty() => "none".to_string(),
        Value::Array(items) => {
            items.iter().map(|item| plain("", item)).collect::<Vec<_>>().join(", ")
        }
        Value::Object(_) => "-".to_string(),
        other => other.to_string(),
    }
}

fn indented(out: &mut String, depth: usize, text: &str) {
    for line in text.lines() {
        let _ = writeln!(out, "{:width$}{line}", "", width = depth * 2);
    }
}

fn write_fields(out: &mut String, depth: usize, value: &Value) {
    let Value::Object(fields) = value else {
        indented(out, depth, &plain("", value));
        return;
    };
    for (name, value) in fields {
        let label = name.strip_suffix("_ns").unwrap_or(name).replace('_', " ");
        let is_noise = name.ends_with("signature") || depth > 0 && name.ends_with("public_key");
        if value.is_null() || value.as_str() == Some("") || is_noise {
            continue;
        }
        if is_plain(value) {
            let text = plain(name, value);
            if text.contains('\n') {
                indented(out, depth, &format!("{label}:"));
                indented(out, depth + 1, &text);
            } else {
                indented(out, depth, &format!("{label}: {text}"));
            }
            continue;
        }
        indented(out, depth, &format!("{label}:"));
        write_value(out, depth + 1, value);
    }
}

fn write_value(out: &mut String, depth: usize, value: &Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                let mut block = String::new();
                write_fields(&mut block, 0, item);
                for (index, line) in block.lines().enumerate() {
                    let mark = if index == 0 { "- " } else { "  " };
                    indented(out, depth, &format!("{mark}{line}"));
                }
            }
        }
        _ => write_fields(out, depth, value),
    }
}

fn one_line(item: &Value) -> Option<String> {
    let of = |name: &str| item.get(name).filter(|value| !value.is_null()).map(|value| plain(name, value));
    let id = of("number").or_else(|| of("tag"))?;
    let title = of("title").or_else(|| of("pipeline"))?;
    let state = of("state").unwrap_or_default();
    let by = of("author").or_else(|| of("created_by")).map(|by| format!("  ({by})")).unwrap_or_default();
    let labels = of("labels").filter(|all| all != "none").map(|all| format!("  [{all}]")).unwrap_or_default();
    Some(format!("{id:>5}  {state:<9} {title}{labels}{by}\n"))
}

pub fn value(value: &Value) -> String {
    let mut out = String::new();
    if let Some(items) = value.get("items").and_then(Value::as_array).filter(|items| !items.is_empty())
        && let Some(lines) = items.iter().map(one_line).collect::<Option<String>>()
    {
        return lines;
    }
    match value.get("items").and_then(Value::as_array) {
        Some(items) if items.is_empty() => out.push_str("none\n"),
        Some(items) => write_value(&mut out, 0, &Value::Array(items.clone())),
        None if value.as_array().is_some_and(Vec::is_empty) => out.push_str("none\n"),
        None => write_value(&mut out, 0, value),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{time, value};
    use serde_json::json;

    #[test]
    fn times_are_written_as_utc() {
        assert_eq!(time(0), "1970-01-01 00:00:00Z");
        assert_eq!(time(951_827_696_000_000_000), "2000-02-29 12:34:56Z");
        assert_eq!(time(4_102_444_799_000_000_000), "2099-12-31 23:59:59Z");
        assert_eq!(time(-1), "1969-12-31 23:59:59Z");
    }

    #[test]
    fn answers_are_readable() {
        let page = json!({ "items": [{ "number": 1, "labels": ["a", "b"], "made_at_ns": 0 }], "next": null });
        assert_eq!(value(&page), "- labels: a, b\n  made at: 1970-01-01 00:00:00Z\n  number: 1\n");
        assert_eq!(value(&json!({ "items": [] })), "none\n");
        assert_eq!(value(&json!({ "a": { "b": "x\ny" } })), "a:\n  b:\n    x\n    y\n");
    }
}
