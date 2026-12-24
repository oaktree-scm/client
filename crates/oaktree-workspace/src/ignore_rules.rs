use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use crate::{IoContext, WorkspaceError};

pub const IGNORE_FILE_NAME: &str = ".oakignore";
pub const DEFAULT_IGNORE_FILE: &str = "target/\nnode_modules/\n.env\n";

struct Rule {
    negated: bool,
    directories_only: bool,
}

struct IgnoreFile {
    base: String,
    matcher: GlobSet,
    rules: Vec<Rule>,
}

impl IgnoreFile {
    fn parse(base: &str, text: &str) -> Result<Self, WorkspaceError> {
        let mut globs = GlobSetBuilder::new();
        let mut rules = Vec::new();
        for (index, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, line) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let (directories_only, line) = match line.strip_suffix('/') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let pattern = if line.contains('/') {
                line.trim_start_matches('/').to_string()
            } else {
                format!("**/{line}")
            };
            let glob = GlobBuilder::new(&pattern)
                .literal_separator(true)
                .backslash_escape(true)
                .build()
                .map_err(|e| invalid_rule(base, index, &e))?;
            globs.add(glob);
            rules.push(Rule {
                negated,
                directories_only,
            });
        }
        Ok(Self {
            base: base.to_string(),
            matcher: globs.build().map_err(|e| invalid_rule(base, 0, &e))?,
            rules,
        })
    }

    fn verdict(&self, path: &str, is_dir: bool) -> Option<bool> {
        let relative = if self.base.is_empty() {
            path
        } else {
            path.strip_prefix(self.base.as_str())?.strip_prefix('/')?
        };
        self.matcher
            .matches(relative)
            .into_iter()
            .rev()
            .map(|index| &self.rules[index])
            .find(|rule| is_dir || !rule.directories_only)
            .map(|rule| !rule.negated)
    }
}

fn invalid_rule(base: &str, index: usize, error: &globset::Error) -> WorkspaceError {
    let file = if base.is_empty() {
        IGNORE_FILE_NAME.to_string()
    } else {
        format!("{base}/{IGNORE_FILE_NAME}")
    };
    WorkspaceError::InvalidIgnoreRule(format!("{file}:{}: {error}", index + 1))
}

#[derive(Clone, Default)]
pub struct IgnoreRules {
    files: Vec<Arc<IgnoreFile>>,
}

impl IgnoreRules {
    pub fn enter_directory(&self, root: &Path, relative: &str) -> Result<Self, WorkspaceError> {
        let path = root.join(relative).join(IGNORE_FILE_NAME);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::IsADirectory) => {
                return Ok(self.clone());
            }
            Err(e) => return Err(e).at(&path),
        };
        let mut next = self.clone();
        next.files.push(Arc::new(IgnoreFile::parse(relative, &String::from_utf8_lossy(&bytes))?));
        Ok(next)
    }

    pub fn is_ignored(&self, path: &str, is_dir: bool) -> bool {
        self.files
            .iter()
            .rev()
            .find_map(|file| file.verdict(path, is_dir))
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_from_another_editor_still_works() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join(IGNORE_FILE_NAME), b"\xef\xbb\xbftarget/\r\n# caf\xe9\r\n*.log\r\n")?;
        let rules = IgnoreRules::default().enter_directory(dir.path(), "")?;
        assert!(rules.is_ignored("target", true) && rules.is_ignored("a/x.log", false));
        assert!(!rules.is_ignored("x.txt", false));
        fs::create_dir_all(dir.path().join("odd").join(IGNORE_FILE_NAME))?;
        assert!(rules.enter_directory(dir.path(), "odd")?.is_ignored("odd/x.log", false));
        Ok(())
    }

    #[test]
    fn rules_follow_order_anchoring_and_directory_markers() -> Result<(), WorkspaceError> {
        let rules = IgnoreRules {
            files: vec![
                Arc::new(IgnoreFile::parse(
                    "",
                    "# build output\ntarget/\n*.log\n!keep.log\n/only-root\ndocs/*.tmp\n",
                )?),
                Arc::new(IgnoreFile::parse("sub", "!debug.log\n")?),
            ],
        };
        let cases = [
            ("target", true, true),
            ("a/target", true, true),
            ("target", false, false),
            ("x.log", false, true),
            ("a/b/x.log", false, true),
            ("keep.log", false, false),
            ("only-root", false, true),
            ("a/only-root", false, false),
            ("docs/x.tmp", false, true),
            ("docs/deep/x.tmp", false, false),
            ("sub/debug.log", false, false),
            ("sub/other.log", false, true),
        ];
        for (path, is_dir, expected) in cases {
            assert_eq!(rules.is_ignored(path, is_dir), expected, "{path}");
        }
        Ok(())
    }
}
