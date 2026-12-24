use oaktree_core::is_hidden;
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{self, ErrorKind, Write};
use std::process::ExitCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Exit {
    #[default]
    Fine = 0,
    Failed = 1,
    Usage = 2,
    NeedsAction = 3,
    Denied = 4,
    NotFound = 5,
    Unreachable = 6,
}

pub const EXIT_CODES: &str = "\
Exit codes: 0 done, 1 failed, 2 wrong usage, 3 conflict or something to do first, \
4 not signed in or not allowed, 5 not found, 6 server unreachable";

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        Self::from(exit as u8)
    }
}

#[derive(Debug, Default)]
pub struct Report {
    pub result: Value,
    pub text: String,
    pub raw: Option<Vec<u8>>,
    pub next: Vec<String>,
    pub warnings: Vec<String>,
    pub exit: Exit,
}

impl Report {
    pub fn new(result: &impl Serialize, text: impl Into<String>) -> Result<Self, serde_json::Error> {
        Ok(Self {
            result: serde_json::to_value(result)?,
            text: text.into(),
            ..Self::default()
        })
    }

    pub fn then(mut self, step: impl Into<String>) -> Self {
        self.next.push(step.into());
        self
    }

    pub fn exiting(mut self, exit: Exit) -> Self {
        self.exit = exit;
        self
    }

    pub fn envelope(&self) -> Value {
        let mut envelope = json!({
            "ok": self.exit == Exit::Fine,
            "result": self.result,
            "next": self.next,
        });
        if !self.warnings.is_empty() {
            envelope["warnings"] = json!(self.warnings);
        }
        envelope
    }

    pub fn readable(&self) -> String {
        let mut text = printable(self.text.trim_end());
        if !self.next.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&next_lines(&self.next));
        }
        text
    }
}

pub fn next_lines(steps: &[String]) -> String {
    let lines: Vec<String> = steps.iter().map(|step| format!("next: {}", printable(step))).collect();
    lines.join("\n")
}

pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut before = None;
    for ch in text.chars() {
        match ch {
            _ if is_hidden(before.replace(ch), ch) => out.extend(ch.escape_unicode()),
            '\n' | '\t' => out.push(ch),
            _ if ch.is_control() => out.extend(ch.escape_unicode()),
            _ => out.push(ch),
        }
    }
    out
}

fn write_all(mut to: impl Write, bytes: &[u8]) -> io::Result<()> {
    match to.write_all(bytes).and_then(|()| to.flush()) {
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(()),
        done => done,
    }
}

pub fn print_bytes(bytes: &[u8]) -> io::Result<()> {
    write_all(io::stdout().lock(), bytes)
}

pub fn print_line(text: &str) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    print_bytes(format!("{text}\n").as_bytes())
}

pub fn tell(text: &str) {
    let _ = write_all(io::stderr().lock(), format!("{}\n", printable(text)).as_bytes());
}
