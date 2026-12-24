use oaktree_server::config::Tls;
use oaktree_server::{CacheConfig, CacheNode};
use oaktree_testing::scrape::measures;
use oaktree_testing::{Any, Server, free_address};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tokio::runtime::Runtime;

struct Desk {
    home: PathBuf,
    root: PathBuf,
    is_virtual: bool,
}

impl Drop for Desk {
    fn drop(&mut self) {
        if self.is_virtual {
            let _done = Command::new("fusermount3").args(["-uz", "--"]).arg(&self.root).output();
        }
    }
}

impl Desk {
    fn run_in(&self, folder: &Path, words: &[&str]) -> Any<(i32, Value)> {
        let output = Command::new(env!("CARGO_BIN_EXE_oak"))
            .args(words)
            .arg("--json")
            .current_dir(folder)
            .env("OAK_HOME", &self.home)
            .env_remove("OAK_SERVER")
            .env_remove("OAK_TOKEN")
            .stdin(Stdio::null())
            .output()?;
        let said = String::from_utf8(output.stdout)?;
        let answer = serde_json::from_str(&said)
            .map_err(|_| format!("{words:?}: {said}{}", String::from_utf8_lossy(&output.stderr)))?;
        Ok((output.status.code().ok_or("killed")?, answer))
    }

    fn oak(&self, line: &str) -> Any<(i32, Value)> {
        self.run_in(&self.root, &line.split(' ').collect::<Vec<_>>())
    }

    fn fine(&self, line: &str) -> Any<Value> {
        let (code, answer) = self.oak(line)?;
        if code != 0 {
            return Err(format!("{line}: {answer}").into());
        }
        Ok(answer["result"].clone())
    }

    fn own(&self) -> Any<Vec<PathBuf>> {
        let name = self.root.file_name().ok_or("no name")?.to_string_lossy().into_owned();
        let own = self.root.with_file_name(format!(".{name}.oak")).join("view/own");
        Ok(everything(&own)?.into_iter().filter(|(_, what)| what != "directory").map(|(path, _)| path).collect())
    }
}

fn everything(at: &Path) -> Any<BTreeMap<PathBuf, String>> {
    let mut found = BTreeMap::new();
    let mut waiting = vec![at.to_path_buf()];
    while let Some(directory) = waiting.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            let short = path.strip_prefix(at)?.to_path_buf();
            if short == Path::new(".oak") {
                continue;
            }
            let meta = fs::symlink_metadata(&path)?;
            let what = if meta.is_dir() {
                waiting.push(path);
                "directory".to_string()
            } else if meta.is_symlink() {
                format!("to {}", fs::read_link(&path)?.display())
            } else {
                let runs = meta.permissions().mode() & 0o111 != 0;
                format!("{runs} {}", fs::read_to_string(&path)?)
            };
            found.insert(short, what);
        }
    }
    Ok(found)
}

fn tidy(at: &Path) -> Any<bool> {
    let mut empty = true;
    for entry in fs::read_dir(at)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || entry.file_name() == ".oak" || !tidy(&entry.path())? {
            empty = false;
        }
    }
    if empty {
        fs::remove_dir(at)?;
    }
    Ok(empty)
}

fn files_only(found: BTreeMap<PathBuf, String>) -> BTreeMap<PathBuf, String> {
    found.into_iter().filter(|(_, what)| what != "directory").collect()
}

struct Yard {
    runtime: Runtime,
    server: Option<Server>,
    url: String,
    dir: tempfile::TempDir,
}

impl Yard {
    fn open() -> Any<Self> {
        let runtime = Runtime::new()?;
        let server = runtime.block_on(Server::start())?;
        Ok(Self {
            url: server.url.clone(),
            server: Some(server),
            runtime,
            dir: tempfile::tempdir()?,
        })
    }

    fn founder(&self) -> Any<Desk> {
        let desk = Desk {
            home: self.dir.path().join("home"),
            root: self.dir.path().join("first"),
            is_virtual: false,
        };
        fs::create_dir(&desk.root)?;
        let server = self.server.as_ref().ok_or("closed")?;
        let trust = server.data_dir().join("development-tls/certificate.pem").display().to_string();
        desk.fine(&format!("register ana {} --trust {trust}", self.url))?;
        Ok(desk)
    }

    fn clone_as(&self, name: &str, is_virtual: bool) -> Any<Desk> {
        let desk = Desk {
            home: self.dir.path().join("home"),
            root: self.dir.path().join(name),
            is_virtual,
        };
        let address = format!("{}/ana/app", self.url);
        let into = desk.root.display().to_string();
        let mut words = vec!["clone", &address, &into];
        words.extend(is_virtual.then_some("--virtual"));
        let (code, answer) = desk.run_in(self.dir.path(), &words)?;
        assert_eq!(code, 0, "{answer}");
        Ok(desk)
    }
}

impl Drop for Yard {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            self.runtime.block_on(server.node.stop());
        }
    }
}

fn publish(desk: &Desk, url: &str) -> Any<()> {
    desk.fine("init")?;
    desk.fine("commit -m start")?;
    desk.fine(&format!("connect {url}/ana/app --create"))?;
    desk.fine("land")?;
    Ok(())
}

#[test]
fn files_are_loaded_when_read_and_only_edits_take_space() -> Any<()> {
    let yard = Yard::open()?;
    let first = yard.founder()?;
    for number in 0..200 {
        let folder = first.root.join(format!("part{}/deep", number % 10));
        fs::create_dir_all(&folder)?;
        fs::write(folder.join(format!("file{number}")), format!("{number}\n").repeat(300))?;
    }
    publish(&first, &yard.url)?;

    let lazy = yard.clone_as("lazy", true)?;
    assert!(lazy.own()?.is_empty());
    let status = lazy.fine("status")?;
    assert_eq!((&status["hydration_mode"], &status["modified"]), (&json!("virtual"), &json!([])));
    assert_eq!(fs::read_to_string(lazy.root.join("part3/deep/file43"))?, "43\n".repeat(300));
    fs::write(lazy.root.join("part3/deep/file43"), "changed\n")?;
    fs::remove_file(lazy.root.join("part4/deep/file44"))?;
    fs::write(lazy.root.join("new"), "new\n")?;
    let status = lazy.fine("status")?;
    assert_eq!(status["modified"], json!(["part3/deep/file43"]));
    assert_eq!(status["deleted"], json!(["part4/deep/file44"]));
    assert_eq!(status["added"], json!(["new"]));

    lazy.run_in(yard.dir.path(), &["unmount", &lazy.root.display().to_string()])?;
    assert!(!lazy.root.join("part3").exists());
    let (code, answer) = lazy.oak("status")?;
    assert_eq!((code, &answer["error"]["kind"]), (3, &json!("not_mounted")));
    lazy.fine("log")?;
    lazy.run_in(yard.dir.path(), &["mount", &lazy.root.display().to_string()])?;
    assert_eq!(lazy.fine("status")?["added"], json!(["new"]));

    lazy.fine("commit -m work")?;
    lazy.fine("land")?;
    first.fine("sync")?;
    assert_eq!(files_only(everything(&first.root)?), files_only(everything(&lazy.root)?));
    fs::write(first.root.join("part5/deep/file5"), "from the first\n")?;
    first.fine("commit -m more")?;
    first.fine("land")?;
    lazy.fine("sync")?;
    assert!(lazy.own()?.is_empty());
    assert_eq!(fs::read_to_string(lazy.root.join("part5/deep/file5"))?, "from the first\n");
    assert_eq!(lazy.fine("status")?["modified"], json!([]));
    let (code, _) = lazy.oak("sparse part1")?;
    assert_ne!(code, 0);
    Ok(())
}

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }

    fn path(&mut self) -> String {
        let depth = 1 + self.roll(3);
        (0..depth).map(|_| ["a", "b", "c"][self.roll(3)]).collect::<Vec<_>>().join("/")
    }
}

fn edit(root: &Path, what: usize, path: &str, text: &str) -> bool {
    let place = root.join(path);
    let write = || {
        fs::create_dir_all(place.parent().unwrap_or(root))?;
        fs::write(&place, text)
    };
    match what {
        0..=4 => write().is_ok(),
        5 => fs::remove_file(&place).is_ok(),
        6 => fs::remove_dir_all(&place).is_ok(),
        7 => symlink("a", &place).is_ok(),
        _ => {
            place.is_file()
                && fs::set_permissions(&place, fs::Permissions::from_mode(0o755)).is_ok()
        }
    }
}

const COMMANDS: [&str; 16] = [
    "commit -m work",
    "commit -m work",
    "commit -m work",
    "switch main",
    "switch side",
    "switch other",
    "stash",
    "stash apply",
    "undo",
    "redo",
    "restore a",
    "restore b",
    "revert HEAD",
    "merge side",
    "abort",
    "sync",
];

#[test]
fn every_command_leaves_the_same_files_as_in_an_ordinary_checkout() -> Any<()> {
    std::thread::scope(|scope| {
        let runs: Vec<_> = [0x51ed_270b_9f1c_a5a7, 0x0123_4567_89ab_cdef, 0x9e37_79b9_7f4a_7c15]
            .into_iter()
            .map(|seed| scope.spawn(move || compare(seed).map_err(|error| format!("seed {seed:x}: {error}"))))
            .collect();
        for run in runs {
            run.join().map_err(|_| "a comparison failed")??;
        }
        Ok(())
    })
}

fn compare(seed: u64) -> Any<()> {
    let yard = Yard::open()?;
    let first = yard.founder()?;
    let mut dice = Dice(seed);
    for _ in 0..12 {
        edit(&first.root, 0, &dice.path(), "at first\n");
    }
    publish(&first, &yard.url)?;
    let desks = [yard.clone_as("plain", false)?, yard.clone_as("lazy", true)?];
    for desk in &desks {
        desk.fine("switch -c side")?;
        desk.fine("switch -c other")?;
    }
    let mut worked = BTreeMap::new();
    for round in 0..150 {
        let line = if round % 25 == 24 {
            edit(&first.root, 0, &dice.path(), &format!("from first {round}\n"));
            first.oak("commit -m theirs")?;
            first.oak("sync")?;
            first.oak("land")?;
            "sync".to_string()
        } else if dice.roll(2) == 0 {
            let (what, path, text) = (dice.roll(9), dice.path(), format!("{}\n", dice.roll(4)));
            let done = desks.each_ref().map(|desk| edit(&desk.root, what, &path, &text));
            assert_eq!(done[0], done[1], "round {round}: {what} on {path}");
            format!("edit {what} {path}")
        } else {
            COMMANDS[dice.roll(COMMANDS.len())].to_string()
        };
        if !line.starts_with("edit") {
            let codes = [desks[0].oak(&line)?, desks[1].oak(&line)?];
            let said = codes.each_ref().map(|(_, answer)| &answer["error"]["message"]);
            assert_eq!(codes[0].0, codes[1].0, "round {round}, {line}: {said:?}");
            if codes[0].0 == 0 {
                *worked.entry(line.clone()).or_insert(0) += 1;
            }
        }
        for desk in &desks {
            tidy(&desk.root)?;
        }
        let [plain, lazy] = desks.each_ref().map(|desk| everything(&desk.root));
        assert_eq!(lazy?, plain?, "round {round}, {line}");
        let [plain, lazy] = desks.each_ref().map(|desk| desk.fine("status"));
        let (plain, lazy) = (plain?, lazy?);
        for part in ["added", "modified", "deleted", "unresolved", "active_branch"] {
            assert_eq!(lazy[part], plain[part], "round {round}, {line}: {part}");
        }
    }
    assert!(worked.len() >= 8, "{worked:?}");
    Ok(())
}

#[test]
fn a_virtual_checkout_hides_what_is_hidden_runs_programs_and_uses_a_cache() -> Any<()> {
    let yard = Yard::open()?;
    let first = yard.founder()?;
    for (path, text) in [("open/a", "open\n"), ("closed/b", "closed\n")] {
        let place = first.root.join(path);
        fs::create_dir_all(place.parent().ok_or("no folder")?)?;
        fs::write(place, text)?;
    }
    fs::copy("/usr/bin/true", first.root.join("open/run"))?;
    publish(&first, &yard.url)?;
    let rules = json!([{ "path": "closed", "readers": ["ana"] }]).to_string();
    let (code, answer) = first.run_in(&first.root, &["repo", "set-path-rules", "--rules", &rules])?;
    assert_eq!(code, 0, "{answer}");

    let server = yard.server.as_ref().ok_or("closed")?;
    let trust = server.data_dir().join("development-tls/certificate.pem");
    let address = free_address()?;
    let near = yard.dir.path().join("near");
    let metrics = free_address()?;
    let cache = yard.runtime.block_on(CacheNode::start(CacheConfig {
        upstream_certificates: Some(trust.clone()),
        listen: vec![address],
        tls: Some(Tls::Development),
        metrics_listen: Some(metrics),
        ..CacheConfig::new(&yard.url, &near)
    }))?;
    let ben = Desk {
        home: yard.dir.path().join("ben"),
        root: yard.dir.path().join("lazy"),
        is_virtual: true,
    };
    let alone = |words: &[&str]| -> Any<Value> {
        let (code, answer) = ben.run_in(yard.dir.path(), words)?;
        if code == 0 { Ok(answer["result"].clone()) } else { Err(format!("{words:?}: {answer}").into()) }
    };
    alone(&["register", "ben", &yard.url, "--trust", &trust.display().to_string()])?;
    first.fine("collaborator set ben --role write")?;
    let own = near.join("development-tls/certificate.pem").display().to_string();
    alone(&["cache", &format!("https://127.0.0.1:{}", address.port()), "--trust", &own])?;
    alone(&["clone", &format!("{}/ana/app", yard.url), "lazy", "--virtual"])?;

    assert_eq!(fs::read_to_string(ben.root.join("open/a"))?, "open\n");
    assert!(!ben.root.join("closed/b").exists());
    assert!(fs::read(ben.root.join("closed/b")).is_err());
    assert!(Command::new(ben.root.join("open/run")).status()?.success(), "a program could not be run");
    let status = ben.fine("status")?;
    assert_eq!((&status["modified"], &status["deleted"]), (&json!([]), &json!([])), "{status}");
    fs::write(ben.root.join("open/a"), "changed\n")?;
    ben.fine("commit -m work")?;
    ben.fine("land")?;
    first.fine("sync")?;
    assert_eq!(fs::read_to_string(first.root.join("open/a"))?, "changed\n");
    assert_eq!(fs::read_to_string(first.root.join("closed/b"))?, "closed\n");
    let seen = yard.runtime.block_on(measures(metrics))?;
    let held: f64 = seen.iter().filter(|(name, _)| name.contains("objects")).map(|(_, value)| value).sum();
    assert!(held > 0.0, "nothing went through the cache: {seen:?}");
    yard.runtime.block_on(cache.stop());
    Ok(())
}
