use super::{Office, Person, Said, join};
use oaktree_testing::Any;
use oaktree_testing::disk::{Dice, seed};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

const STEPS: usize = 70;
const FOLDERS: [&str; 4] = ["", "docs/", "-d/été 1/", "a/b/c/d/e/f/"];
const NAMES: [&str; 18] = [
    "plain.txt",
    "with space.txt",
    " spaces around ",
    "-rf",
    "--help",
    "#hash",
    "!bang",
    "*.log",
    "[set]?.txt",
    "quote's \"both\".txt",
    "$HOME `id`; & |.sh",
    "100%25 a+b=c?d&e.txt",
    ".hidden",
    "dots...",
    "日本語.md",
    "👩\u{200d}🚀.txt",
    "می\u{200c}خواهم.md",
    "e\u{301}.txt",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Program,
    Link,
}

#[derive(Clone, PartialEq, Eq)]
struct Item {
    kind: Kind,
    bytes: Vec<u8>,
}

type Files = BTreeMap<String, Item>;

impl std::fmt::Debug for Item {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let start = String::from_utf8_lossy(&self.bytes[..self.bytes.len().min(24)]);
        write!(f, "{:?} of {}: {start:?}", self.kind, self.bytes.len())
    }
}

fn scan_into(root: &Path, dir: &Path, all: &mut Files) -> Any<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path == root.join(".oak") {
            continue;
        }
        let about = fs::symlink_metadata(&path)?;
        if about.is_dir() {
            scan_into(root, &path, all)?;
            continue;
        }
        let name = path.strip_prefix(root)?.to_str().ok_or("not text")?.to_string();
        let item = if about.is_symlink() {
            let target = fs::read_link(&path)?.into_os_string().into_encoded_bytes();
            Item { kind: Kind::Link, bytes: target }
        } else {
            let is_program = about.permissions().mode() & 0o100 != 0;
            let kind = if is_program { Kind::Program } else { Kind::Plain };
            Item { kind, bytes: fs::read(&path)? }
        };
        all.insert(name, item);
    }
    Ok(())
}

fn scan(root: &Path) -> Any<Files> {
    let mut all = Files::new();
    scan_into(root, root, &mut all)?;
    Ok(all)
}

fn put(root: &Path, name: &str, item: Option<&Item>) -> Any<()> {
    let path = root.join(name);
    if path.symlink_metadata().is_ok() {
        fs::remove_file(&path)?;
    }
    let Some(item) = item else {
        return Ok(());
    };
    fs::create_dir_all(path.parent().ok_or("no folder")?)?;
    if item.kind == Kind::Link {
        return Ok(symlink(std::str::from_utf8(&item.bytes)?, path)?);
    }
    fs::write(&path, &item.bytes)?;
    let mode = if item.kind == Kind::Program { 0o755 } else { 0o644 };
    Ok(fs::set_permissions(path, fs::Permissions::from_mode(mode))?)
}

fn some_bytes(number: usize, dice: &mut Dice) -> Vec<u8> {
    let size = match dice.below(20) {
        0 => return Vec::new(),
        1 => 3_000_000,
        2..5 => 100_000,
        _ => return format!("text {number}\n").into_bytes(),
    };
    (0..size).map(|at| if at % 1000 == 0 { 0 } else { dice.below(256) as u8 }).collect()
}

fn edit(files: &mut Files, number: usize, dice: &mut Dice) -> BTreeSet<String> {
    let mut touched = BTreeSet::new();
    for one in 0..1 + dice.below(5) {
        let number = number * 10 + one;
        let known: Vec<String> =
            files.keys().filter(|path| !path.starts_with(".oakignore")).cloned().collect();
        let old = known.get(dice.below(known.len())).cloned();
        let new = format!("{}{}", FOLDERS[dice.below(FOLDERS.len())], NAMES[dice.below(NAMES.len())]);
        let plain = Item { kind: Kind::Plain, bytes: some_bytes(number, dice) };
        match (dice.below(10), old) {
            (0, Some(old)) => {
                files.remove(&old);
                touched.insert(old);
            }
            (1, Some(old)) => {
                if let Some(item) = files.remove(&old) {
                    files.insert(new.clone(), item);
                }
                touched.extend([old, new]);
            }
            (2, Some(old)) => {
                if let Some(item) = files.get_mut(&old) {
                    item.kind = match item.kind {
                        Kind::Plain => Kind::Program,
                        Kind::Program => Kind::Plain,
                        Kind::Link => Kind::Link,
                    };
                }
                touched.insert(old);
            }
            (3, _) => {
                let bytes = format!("nowhere/{number}").into_bytes();
                files.insert(new.clone(), Item { kind: Kind::Link, bytes });
                touched.insert(new);
            }
            (4..7, Some(old)) => {
                files.insert(old.clone(), plain);
                touched.insert(old);
            }
            _ => {
                files.insert(new.clone(), plain);
                touched.insert(new);
            }
        }
    }
    touched
}

fn both(base: Option<&Item>, mine: Option<&Item>, theirs: Option<&Item>) -> Result<Option<Item>, ()> {
    if mine == theirs || base == theirs {
        return Ok(mine.cloned());
    }
    if base == mine {
        return Ok(theirs.cloned());
    }
    let (Some(mine), Some(theirs)) = (mine, theirs) else {
        return Err(());
    };
    if [Some(mine), Some(theirs), base].iter().flatten().any(|item| item.kind == Kind::Link) {
        return Err(());
    }
    let choose = |was_mine: bool, was_theirs: bool| (was_mine || was_theirs).then_some(was_theirs);
    let is_text = !mine.bytes.contains(&0) && !theirs.bytes.contains(&0);
    let of = |item: &Item| match base {
        Some(base) => base.bytes == item.bytes,
        None => is_text && item.bytes.is_empty(),
    };
    let same_kind = |item: &Item| base.is_some_and(|base| base.kind == item.kind);
    let kind = match mine.kind == theirs.kind {
        true => mine.kind,
        false => match choose(same_kind(mine), same_kind(theirs)).ok_or(())? {
            true => mine.kind,
            false => theirs.kind,
        },
    };
    let bytes = match mine.bytes == theirs.bytes {
        true => &mine.bytes,
        false => match choose(of(mine), of(theirs)).ok_or(())? {
            true => &mine.bytes,
            false => &theirs.bytes,
        },
    };
    Ok(Some(Item { kind, bytes: bytes.clone() }))
}

fn replay(base: &Files, mine: &Files, onto: &Files) -> (Files, BTreeSet<String>) {
    let (mut done, mut clashes) = (onto.clone(), BTreeSet::new());
    for path in base.keys().chain(mine.keys()).collect::<BTreeSet<_>>() {
        match both(base.get(path), mine.get(path), onto.get(path)) {
            Ok(Some(item)) => drop(done.insert(path.clone(), item)),
            Ok(None) => drop(done.remove(path)),
            Err(()) => drop(clashes.insert(path.clone())),
        }
    }
    (done, clashes)
}

struct Folder<'a> {
    person: Person<'a>,
    base: Files,
    commits: Vec<Files>,
}

impl Folder<'_> {
    fn now(&self) -> &Files {
        self.commits.last().unwrap_or(&self.base)
    }

    fn check(&self, told: &str) -> Any<()> {
        let seen = scan(&self.person.desk)?;
        let wanted = self.now();
        let paths: BTreeSet<&String> = seen.keys().chain(wanted.keys()).collect();
        for path in paths {
            let (seen, wanted) = (seen.get(path), wanted.get(path));
            if seen != wanted {
                return Err(format!("{told}: {path:?}: wanted {wanted:?}, found {seen:?}").into());
            }
        }
        let status = self.person.json("status")?;
        let kinds = ["modified", "added", "deleted", "untrackable", "unresolved"];
        if kinds.iter().any(|kind| status[*kind] != serde_json::json!([])) {
            return Err(format!("{told}: not clean: {status}").into());
        }
        Ok(())
    }

    fn commit(&mut self, number: usize, dice: &mut Dice) -> Any<()> {
        let before = self.now().clone();
        let mut files = before.clone();
        for path in edit(&mut files, number, dice) {
            put(&self.person.desk, &path, files.get(&path))?;
        }
        if files == before {
            return Ok(());
        }
        self.person.run(&["commit", "-m", &format!("edit {number} 👩\u{200d}🚀")])?.fine()?;
        self.commits.push(files);
        Ok(())
    }

    fn sync(&mut self, main: &Files, dice: &mut Dice) -> Any<usize> {
        let choice = ["--mine", "--theirs"][dice.below(2)];
        let mut said: Said = self.person.oak("sync")?;
        let (mut before, mut onto) = (std::mem::replace(&mut self.base, main.clone()), main.clone());
        let mut clashing = 0;
        for commit in &mut self.commits {
            let (mut done, clashes) = replay(&before, commit, &onto);
            if !clashes.is_empty() {
                clashing += 1;
                said.exits(3).map_err(|e| format!("{clashes:?} should clash: {e}"))?;
                let listed = self.person.oak("resolve")?.fine()?.out;
                let count = listed.lines().filter(|line| line.starts_with("  conflict  ")).count();
                if count != clashes.len() || !clashes.iter().all(|path| listed.contains(path.as_str())) {
                    return Err(format!("wanted {clashes:?}, found {listed}").into());
                }
                let mut words = vec!["resolve", choice, "--"];
                words.extend(clashes.iter().map(String::as_str));
                self.person.run(&words)?.fine()?;
                let from = if choice == "--mine" { &*commit } else { &onto };
                for path in &clashes {
                    match from.get(path) {
                        Some(item) => drop(done.insert(path.clone(), item.clone())),
                        None => drop(done.remove(path)),
                    }
                }
                said = self.person.oak("continue")?;
            }
            before = std::mem::replace(commit, done.clone());
            onto = done;
        }
        said.fine()?;
        let mut last = self.base.clone();
        self.commits.retain(|commit| std::mem::replace(&mut last, commit.clone()) != *commit);
        Ok(clashing)
    }

    fn land(&mut self, main: &mut Files) -> Any<bool> {
        if self.commits.is_empty() {
            self.person.oak("land")?.exits(1)?;
            return self.sync(main, &mut Dice::new(0)).map(|_| true);
        }
        let (mut before, mut onto) = (&self.base, main.clone());
        for commit in &self.commits {
            let (done, clashes) = replay(before, commit, &onto);
            if !clashes.is_empty() {
                self.person.oak("land")?.exits(3).map_err(|e| format!("{clashes:?}: {e}"))?;
                return Ok(false);
            }
            (before, onto) = (commit, done);
        }
        let said = self.person.oak("land")?;
        said.exits(i32::from(onto == *main))?;
        self.person.oak("sync")?.fine()?;
        self.commits.clear();
        self.base = onto.clone();
        *main = onto;
        Ok(true)
    }
}

#[test]
fn folders_full_of_odd_files_always_end_up_the_same() -> Any<()> {
    let mut dice = Dice::new(seed());
    let office = Office::open()?;
    let ana = office.person("ana")?;
    ana.oak("init")?.fine()?;
    ana.oak("commit --allow-empty -m start")?.fine()?;
    ana.run(&["connect", &format!("{}/ana/app", office.url), "--create"])?.fine()?;
    ana.oak("land")?.fine()?;
    let mut main = scan(&ana.desk)?;
    let mut folders = vec![Folder { person: ana, base: main.clone(), commits: Vec::new() }];
    for (name, how) in [("ben", &[][..]), ("cho", &["--virtual"][..])] {
        let person = office.person(name)?;
        folders[0].person.oak(&format!("collaborator set {name} --role write"))?.fine()?;
        join(&person, how)?;
        folders.push(Folder { person, base: main.clone(), commits: Vec::new() });
    }
    let (mut landed, mut refused, mut clashing) = (0, 0, 0);
    for step in 1..=STEPS {
        let which = dice.below(folders.len());
        let folder = &mut folders[which];
        let kind = dice.below(10);
        let told = format!("step {step}, {}, {kind}", folder.person.name);
        let done = match kind {
            0..6 => folder.commit(step, &mut dice),
            6..8 => folder.sync(&main, &mut dice).map(|clashes| clashing += clashes),
            _ => folder.land(&mut main).map(|is_done| match is_done {
                true => landed += 1,
                false => refused += 1,
            }),
        };
        done.map_err(|e| format!("{told}: {e}"))?;
        folder.check(&told)?;
    }
    for folder in &mut folders {
        folder.sync(&main, &mut dice)?;
        folder.land(&mut main)?;
    }
    for folder in &mut folders {
        folder.sync(&main, &mut dice)?;
        folder.check("at the end")?;
        assert!(*folder.now() == main);
        folder.person.oak("fsck")?.fine()?;
    }
    println!("{} files, {landed} landings, {refused} refused, {clashing} conflicts", main.len());
    Ok(())
}
