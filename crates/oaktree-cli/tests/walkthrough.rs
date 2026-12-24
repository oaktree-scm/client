#[path = "walkthrough/folders.rs"]
mod folders;

use oaktree_client::{Call, now_ns};
use oaktree_server::config::Config;
use oaktree_testing::provider::{CLIENT_ID, CLIENT_SECRET, Provider};
use oaktree_testing::scrape::read_plain;
use oaktree_testing::{Any, Server};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tokio::runtime::Runtime;

struct Office {
    runtime: Runtime,
    server: Option<Server>,
    url: String,
    certificate: PathBuf,
    dir: tempfile::TempDir,
}

struct Person<'a> {
    name: String,
    office: &'a Office,
    home: PathBuf,
    desk: PathBuf,
}

struct Said {
    line: String,
    code: i32,
    out: String,
    err: String,
}

impl Office {
    fn open() -> Any<Self> {
        Self::open_with(|_| {})
    }

    fn open_with(adjust: impl FnOnce(&mut Config)) -> Any<Self> {
        let runtime = Runtime::new()?;
        let server = runtime.block_on(Server::start_with(adjust))?;
        Ok(Self {
            url: server.url.clone(),
            certificate: server.data_dir().join("development-tls/certificate.pem"),
            server: Some(server),
            runtime,
            dir: tempfile::tempdir()?,
        })
    }

    fn person(&self, name: &str) -> Any<Person<'_>> {
        self.register(name, &[])
    }

    fn operator(&self, name: &str) -> Any<Person<'_>> {
        let server = self.server.as_ref().ok_or("closed")?;
        let code = fs::read_to_string(server.data_dir().join("operator.code"))?;
        self.register(name, &["--code", code.trim()])
    }

    fn register(&self, name: &str, more: &[&str]) -> Any<Person<'_>> {
        let person = Person {
            name: name.to_string(),
            office: self,
            home: self.dir.path().join(format!("{name}.home")),
            desk: self.dir.path().join(name),
        };
        fs::create_dir_all(&person.desk)?;
        let trust = self.certificate.display().to_string();
        let words = ["register", name, &self.url, "--trust", &trust];
        person.run(&[&words, more].concat())?.fine()?;
        Ok(person)
    }
}

impl Drop for Office {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            self.runtime.block_on(server.node.stop());
        }
    }
}

impl Person<'_> {
    fn command(&self, folder: &Path, words: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oak"));
        command
            .args(words)
            .current_dir(folder)
            .env("OAK_HOME", &self.home)
            .env_remove("OAK_SERVER")
            .env_remove("OAK_TOKEN")
            .stdin(Stdio::null());
        command
    }

    fn run_in(&self, folder: &Path, words: &[&str]) -> Any<Said> {
        Said::from(words, self.command(folder, words).output()?)
    }

    fn run(&self, words: &[&str]) -> Any<Said> {
        self.run_in(&self.desk, words)
    }

    fn oak(&self, line: &str) -> Any<Said> {
        let words: Vec<&str> = line.split(' ').collect();
        self.run(&words)
    }

    fn json(&self, line: &str) -> Any<Value> {
        let said = self.oak(&format!("{line} --json"))?.fine()?;
        let answer: Value = serde_json::from_str(&said.out)?;
        assert_eq!(answer["ok"], json!(true), "{line}");
        Ok(answer["result"].clone())
    }

    fn write(&self, file: &str, text: &str) -> Any<()> {
        let path = self.desk.join(file);
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        Ok(fs::write(path, text)?)
    }

    fn read(&self, file: &str) -> Any<String> {
        Ok(fs::read_to_string(self.desk.join(file))?)
    }

    fn save(&self, file: &str, text: &str) -> Any<()> {
        self.write(file, text)?;
        self.run(&["commit", "-m", &format!("edit {file}")])?.fine()?;
        Ok(())
    }
}

impl Said {
    fn from(words: &[&str], output: Output) -> Any<Self> {
        Ok(Self {
            line: words.join(" "),
            code: output.status.code().ok_or("killed")?,
            out: String::from_utf8(output.stdout)?,
            err: String::from_utf8(output.stderr)?,
        })
    }

    fn exits(self, code: i32) -> Any<Self> {
        if self.code == code {
            return Ok(self);
        }
        let Self { line, code, out, err } = self;
        Err(format!("oak {line}: exit {code}\n{out}\n{err}").into())
    }

    fn fine(self) -> Any<Self> {
        self.exits(0)
    }
}

const SHARED: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";

fn found(ana: &Person<'_>) -> Any<()> {
    ana.write("shared.txt", SHARED)?;
    ana.write("src/lib.rs", "pub fn one() {}\n")?;
    ana.oak("init")?.fine()?;
    ana.oak("commit -m start")?.fine()?;
    ana.run(&["connect", &format!("{}/ana/app", ana.office.url), "--create"])?.fine()?;
    ana.oak("land")?.fine()?;
    Ok(())
}

fn join(ben: &Person<'_>, more: &[&str]) -> Any<()> {
    fs::remove_dir(&ben.desk)?;
    let into = ben.desk.display().to_string();
    let address = format!("{}/ana/app", ben.office.url);
    let words = ["clone", &address, &into];
    ben.run_in(ben.office.dir.path(), &[&words, more].concat())?.fine()?;
    Ok(())
}

impl Drop for Person<'_> {
    fn drop(&mut self) {
        if self.desk.with_file_name(format!(".{}.oak", self.name)).exists() {
            let _done = Command::new("fusermount3").args(["-uz", "--"]).arg(&self.desk).output();
        }
    }
}

#[test]
fn two_people_work_together_from_the_command_line() -> Any<()> {
    work_together(&[])
}

#[test]
fn a_virtual_checkout_works_the_same_way() -> Any<()> {
    work_together(&["--virtual"])
}

fn work_together(how: &[&str]) -> Any<()> {
    let office = Office::open()?;
    let (ana, ben) = (office.person("ana")?, office.person("ben")?);
    found(&ana)?;
    let hidden = ben.run(&["clone", &format!("{}/ana/app", office.url)])?.exits(5)?;
    assert!(!hidden.err.contains("permission"));
    ana.oak("collaborator set ben --role write")?.fine()?;
    join(&ben, how)?;
    assert_eq!(ben.read("shared.txt")?, SHARED);

    ben.save("shared.txt", &SHARED.replace("one", "ONE"))?;
    ben.save("notes.txt", "from ben\n")?;
    ben.save("src/lib.rs", "pub fn one() {}\npub fn two() {}\n")?;
    assert_eq!(ben.json("status")?["waiting_to_land"], json!(3));
    assert!(ben.oak("land")?.fine()?.out.contains("landed 3 changes on main"));

    ana.save("shared.txt", &SHARED.replace("seven", "SEVEN"))?;
    ana.oak("sync")?.fine()?;
    assert_eq!(ana.read("shared.txt")?, SHARED.replace("one", "ONE").replace("seven", "SEVEN"));
    ana.oak("land")?.fine()?;

    ana.save("shared.txt", "ana wins\n")?;
    ana.oak("land")?.fine()?;
    ben.save("shared.txt", "ben wins\n")?;
    let tried = ben.oak("land --dry-run")?.exits(3)?.out;
    assert!(tried.contains("shared.txt: the same lines changed"), "{tried}");
    let refused = ben.oak("land --json")?.exits(3)?;
    let answer: Value = serde_json::from_str(&refused.out)?;
    assert_eq!(answer["ok"], json!(false));
    assert_eq!(answer["next"], json!(["oak sync"]));
    ben.oak("sync")?.exits(3)?;
    assert_eq!(
        ben.read("shared.txt")?,
        "<<<<<<< theirs\nana wins\n=======\nben wins\n>>>>>>> mine\n"
    );
    assert!(ben.oak("resolve")?.fine()?.out.contains("shared.txt"));
    ben.oak("resolve shared.txt")?.exits(3)?;
    ben.oak("continue")?.exits(3)?;
    ben.oak("resolve shared.txt --mine")?.fine()?;
    ben.oak("continue")?.fine()?;
    ben.oak("land")?.fine()?;
    ana.oak("sync")?.fine()?;
    assert_eq!(ana.read("shared.txt")?, "ben wins\n");

    ana.run(&["commit", "-m", "nothing"])?.exits(1)?;
    ana.write("feature.txt", "new\n")?;
    ana.run(&["commit", "-m", "add a feature\n\nbecause it helps"])?.fine()?;
    let tried = ana.oak("propose --reviewer ben --dry-run")?.fine()?.out;
    assert!(tried.starts_with("dry run, nothing changed; the server was sent "), "{tried}");
    assert!(tried.contains(" objects to check: review "), "{tried}");
    assert_eq!(ana.json("review list")?["items"], json!([]));
    let review = ana.json("propose --reviewer ben")?;
    assert_eq!((&review["title"], &review["description"]), (&json!("add a feature"), &json!("because it helps")));
    ana.write("feature.txt", "newer\n")?;
    ana.oak("commit -m better")?.fine()?;
    ana.oak("propose --review 1")?.fine()?;
    let detail = ben.json("review get 1")?;
    let newest = detail["review"]["iterations"][1]["changes"][1].as_str().ok_or("no change")?;
    let shown = ben.oak("review diff 1")?.fine()?.out;
    assert_eq!(shown, "added feature.txt\n@@ -0,0 +1,1 @@\n+newer\n");
    ben.run(&["review", "comment", "1", "say why", "--path", "feature.txt", "--line", "1"])?.fine()?;
    assert!(ana.oak("review get 1")?.fine()?.out.contains("next: oak review resolve-comment 1 "));
    ana.run(&["review", "comment", "1", "because it helps", "--reply-to", "1"])?.fine()?;
    ana.oak("review resolve-comment 1 1")?.fine()?;
    assert_eq!(ana.json("review get 1")?["open_comments"], json!(0));
    ben.oak(&format!("review verdict 1 approve {}", &newest[..12]))?.fine()?;
    let landed = ben.oak("review land 1")?.fine()?.out;
    assert!(landed.starts_with("landed 2 changes on main; now at ") && landed.ends_with("next: oak sync\n"), "{landed}");
    ana.oak("sync")?.fine()?;
    assert_eq!(ana.json("status")?["waiting_to_land"], json!(0));
    let log = ana.json("log --path feature.txt")?;
    assert_eq!(log.as_array().map(Vec::len), Some(2));
    let blame = ana.oak("blame shared.txt")?.fine()?.out;
    assert!(blame.contains("ben") && blame.contains("ben wins"));
    Ok(())
}

#[test]
fn everyday_local_commands_work_without_a_server() -> Any<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().join("home");
    let root = dir.path().join("work");
    fs::create_dir_all(root.join("deep/er"))?;
    let run_in = |folder: &Path, words: &[&str]| -> Any<Said> {
        let output = Command::new(env!("CARGO_BIN_EXE_oak"))
            .args(words)
            .current_dir(folder)
            .env("OAK_HOME", &home)
            .env("USER", "olga")
            .stdin(Stdio::null())
            .output()?;
        Said::from(words, output)
    };
    let oak = |line: &str| run_in(&root, &line.split(' ').collect::<Vec<_>>());
    let write = |file: &str, text: &str| fs::write(root.join(file), text);
    let read = |file: &str| fs::read_to_string(root.join(file));

    oak("status")?.exits(5)?;
    oak("init --dry-run")?.fine()?;
    assert!(!root.join(".oak").exists());
    oak("init")?.fine()?;
    write("a", "1\n")?;
    write("deep/b", "b\n")?;
    oak("commit -m one --dry-run")?.fine()?;
    assert!(oak("status")?.fine()?.out.contains("no commits yet"));
    oak("commit -m one")?.fine()?;

    write("a", "2\n")?;
    write("deep/b", "bb\n")?;
    run_in(&root.join("deep"), &["commit", "-m", "two", "b"])?.fine()?;
    assert_eq!(oak("diff --names")?.fine()?.out, "modified   a\n");
    assert!(oak("diff")?.fine()?.out.contains("-1\n+2\n"));
    run_in(&root.join("deep/er"), &["restore", "../../a"])?.fine()?;
    assert_eq!(read("a")?, "1\n");
    oak("undo")?.fine()?;
    assert_eq!(read("a")?, "2\n");
    oak("redo")?.fine()?;
    write("a", "2\n")?;
    write("new", "mine\n")?;
    oak("restore .")?.fine()?;
    assert_eq!((read("a")?, read("new")?), ("1\n".into(), "mine\n".into()));
    fs::remove_file(root.join("new"))?;
    oak("restore . --from HEAD~1")?.fine()?;
    assert_eq!(read("deep/b")?, "b\n");
    oak("undo")?.fine()?;
    assert_eq!(read("deep/b")?, "bb\n");
    run_in(&root, &["restore", "../outside"])?.exits(2)?;

    write("a", "stashed\n")?;
    oak("stash")?.fine()?;
    assert_eq!(read("a")?, "1\n");
    oak("stash apply")?.fine()?;
    assert_eq!(read("a")?, "stashed\n");
    assert!(oak("undo --list")?.fine()?.out.contains("  stash apply\n"));
    oak("switch elsewhere")?.exits(5)?;
    oak("commit -m three")?.fine()?;

    oak("switch -c side")?.fine()?;
    write("side", "s\n")?;
    oak("commit -m side")?.fine()?;
    oak("switch main")?.fine()?;
    oak("tag v1 --at side")?.fine()?;
    oak("cherry-pick v1")?.fine()?;
    assert_eq!(read("side")?, "s\n");
    oak("revert HEAD")?.fine()?;
    assert!(!root.join("side").exists());
    oak("merge side")?.fine()?;
    oak("branch side --delete")?.fine()?;
    assert_eq!(oak("show HEAD --file deep/b")?.fine()?.out, "bb\n");
    assert!(oak("search bb")?.fine()?.out.starts_with("deep/b:1:1: bb"));

    for number in 0..12 {
        write("count", &format!("{number}\n"))?;
        oak(&format!("commit -m count-{number}"))?.fine()?;
    }
    let away = oak("switch HEAD~1")?.fine()?.out;
    assert!(away.contains("no branch") || away.contains("detached"), "{away}");
    write("loose", "l\n")?;
    let loose = oak("commit -m loose")?.fine()?.out;
    assert!(loose.contains("on no branch") && loose.contains("oak switch -c"), "{loose}");
    let left = oak("switch main")?.fine()?.out;
    assert!(left.contains("1 change left behind on no branch"), "{left}");
    let hint = left.lines().find_map(|line| line.strip_prefix("next: oak ")).ok_or("no advice")?;
    oak(&hint.replace("<name>", "found-again"))?.fine()?;
    assert!(!oak("switch found-again")?.fine()?.out.contains("left behind"));
    assert_eq!(read("loose")?, "l\n");
    oak("switch main")?.fine()?;

    let inner = root.join("inner");
    fs::create_dir(&inner)?;
    fs::write(inner.join("own"), "o\n")?;
    run_in(&inner, &["init"])?.fine()?;
    let status = oak("status")?.fine()?.out;
    assert!(status.contains("separate   inner") && status.contains("nothing to commit"), "{status}");
    fs::remove_dir_all(&inner)?;

    oak("bisect bad")?.fine()?;
    oak("bisect good v1")?.fine()?;
    let script = "test $(cat count 2>/dev/null || echo 0) -lt 7";
    let said = run_in(&root, &["bisect", "run", "sh", "-c", script])?.fine()?;
    let culprit = said.out.split(' ').next().unwrap_or_default().to_string();
    assert!(oak(&format!("show {culprit}"))?.fine()?.out.contains("count-7"), "{}", said.out);
    oak("bisect reset")?.fine()?;
    assert!(oak("status")?.fine()?.out.contains("on main"));
    oak("fsck")?.fine()?;
    oak("sync")?.exits(3)?;
    oak("guide --install")?.fine()?;
    write("AGENTS.md", &format!("# Mine\n{}\nafter\n", read("AGENTS.md")?))?;
    oak("guide --install")?.fine()?;
    let guide = read("AGENTS.md")?;
    assert!(guide.starts_with("# Mine\n") && guide.ends_with("after\n"));
    assert_eq!(guide.matches("Working with Oak").count(), 1);
    Ok(())
}

#[test]
fn wrong_usage_is_explained_and_never_ignored() -> Any<()> {
    let office = Office::open()?;
    let ana = office.person("ana")?;
    found(&ana)?;
    assert!(ana.oak("comit")?.exits(2)?.err.contains("oak commit"));
    assert!(ana.oak("push")?.exits(2)?.err.contains("oak land"));
    assert!(ana.oak("issue close 1")?.exits(2)?.err.contains("did you mean 'oak issue update'"));
    assert!(ana.oak("issue open x")?.exits(2)?.err.contains("oak issue create"));
    assert!(ana.oak("issue create --titel x")?.exits(2)?.err.contains("--title"));
    assert!(ana.oak("issue get")?.exits(2)?.err.contains("--number"));
    ana.oak("issue get 99")?.exits(5)?;
    ana.oak("logout --dry-run")?.exits(2)?;
    ana.oak("--help")?.fine()?;
    ana.oak("issue create --help")?.fine()?;
    ana.oak("--version")?.fine()?;
    let failed = ana.oak("--json commit")?.exits(2)?;
    let answer: Value = serde_json::from_str(&failed.out)?;
    assert_eq!(answer["error"]["kind"], json!("invalid"));

    ana.write("body.md", "@ana has \u{1b}[31mthoughts\n")?;
    ana.oak("issue create Bug --body-file body.md")?.exits(2)?;
    ana.write("body.md", "@ana has thoughts\n")?;
    let made = ana.json("issue create Bug --body-file body.md --dry-run")?;
    assert_eq!((&made["number"], &made["body"]), (&json!(1), &json!("@ana has thoughts\n")));
    assert_eq!(ana.json("issue list")?["items"], json!([]));
    ana.run(&["issue", "create", "--input", r#"{"title":"Bug","body":"x"}"#])?.fine()?;
    assert_eq!(ana.json("issue get 1")?["title"], json!("Bug"));

    ana.write("oak.toml", "[pipelines.check]\nruns = 1\n")?;
    let warned = ana.oak("commit -m pipelines")?.fine()?.out;
    assert!(warned.contains("no pipeline can run: ") && warned.contains("oak guide pipelines"), "{warned}");
    let set = |rules: &str| ana.oak(&format!("repo set-policy {rules}"));
    assert!(set("--required-checks chekc")?.fine()?.out.contains("no pipeline called chekc"));
    assert_eq!(ana.json("repo set-policy --required-checks none")?["policy"]["required_checks"], json!([]));
    set("--approvals-needed 1")?.fine()?;
    ana.oak("switch -c topic")?.fine()?;
    let refused = ana.oak("land")?.exits(4)?.err;
    assert!(refused.contains("'main' need 1 approval") && refused.contains("oak land --onto topic"), "{refused}");
    let proposed = ana.oak("propose")?.fine()?.out;
    assert!(proposed.contains("no pipeline can run: "), "{proposed}");
    assert!(ana.oak("propose")?.exits(3)?.err.contains("propose --review 1"));
    assert!(ana.oak("review list")?.fine()?.out.contains("1  open      pipelines  (ana)"));
    let missing = ana.run(&["connect", &format!("{}/nobody/app", office.url), "--create"])?.exits(5)?.err;
    assert!(missing.contains("next: oak org create nobody"), "{missing}");
    let ben = office.person("ben")?;
    fs::write(ben.home.join("plain"), "")?;
    let place = format!("--repo ana/app --server {}", office.url);
    ana.oak("repo update --visibility public")?.fine()?;
    let refused = ben.oak(&format!("repo set-policy --approvals-needed 1 {place}"))?.exits(4)?.err;
    assert!(refused.contains("'maintainer' role"), "{refused}");

    let nobody = Person {
        name: "nobody".to_string(),
        office: &office,
        home: office.dir.path().join("untrusting"),
        desk: office.dir.path().to_path_buf(),
    };
    let unknown = nobody.oak(&format!("server info --server {}", office.url))?.exits(6)?.err;
    assert!(unknown.contains("--trust <certificate.pem>"), "{unknown}");
    let trust = office.certificate.display().to_string();
    nobody.oak(&format!("issue get 1 --repo ana/none --server {} --trust {trust}", office.url))?.exits(5)?;
    nobody.oak(&format!("server info --server {}", office.url))?.exits(6)?;
    nobody.oak(&format!("server info --server {} --trust {trust}", office.url))?.fine()?;
    nobody.oak(&format!("server info --server {}", office.url))?.fine()?;

    let stranger = Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(["whoami", "--server", &office.url])
        .env("OAK_HOME", office.dir.path().join("nobody"))
        .output()?;
    assert_eq!(stranger.status.code(), Some(4));
    let gone = ana.oak("--server https://127.0.0.1:1 whoami")?;
    assert_eq!(gone.code, 4, "{}", gone.err);
    Ok(())
}

#[test]
fn a_second_machine_signs_in_with_approval() -> Any<()> {
    let office = Office::open()?;
    let ana = office.person("ana")?;
    let laptop = office.dir.path().join("laptop.home");
    let trust = office.certificate.display().to_string();
    let mut login = Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(["login", &office.url, "--trust", &trust, "--label", "laptop"])
        .env("OAK_HOME", &laptop)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(login.stderr.take().ok_or("no output")?).lines();
    let first = lines.next().ok_or("no code")??;
    let code = first.strip_prefix("code: ").ok_or("no code")?;
    ana.oak(&format!("device approve {code} --server {}", office.url))?.fine()?;
    assert!(login.wait()?.success());
    let on_laptop = |words: &[&str]| -> Any<Said> {
        let output = Command::new(env!("CARGO_BIN_EXE_oak")).args(words).env("OAK_HOME", &laptop).output()?;
        Said::from(words, output)
    };
    assert!(on_laptop(&["whoami"])?.fine()?.out.starts_with("ana on "));
    use std::os::unix::fs::MetadataExt;
    for entry in walk(&laptop)? {
        let mode = fs::metadata(&entry)?.mode() & 0o077;
        assert_eq!(mode, 0, "{} can be read by others", entry.display());
    }
    on_laptop(&["logout"])?.fine()?;
    on_laptop(&["whoami"])?.exits(4)?;
    ana.oak("whoami")?.fine()?;
    Ok(())
}

fn walk(root: &Path) -> Any<Vec<PathBuf>> {
    let mut found = vec![root.to_path_buf()];
    let mut next = 0;
    while next < found.len() {
        if found[next].is_dir() {
            for entry in fs::read_dir(found[next].clone())? {
                found.push(entry?.path());
            }
        }
        next += 1;
    }
    Ok(found)
}

#[test]
fn files_and_events_go_through_the_command() -> Any<()> {
    let office = Office::open()?;
    let ana = office.person("ana")?;
    found(&ana)?;
    ana.oak("release create v1 --revision main")?.fine()?;
    let bytes: Vec<u8> = (0..3_000_000u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let file = office.dir.path().join("tool.bin");
    fs::write(&file, &bytes)?;
    ana.run(&["upload", "v1", &file.display().to_string()])?.fine()?;
    ana.oak("release publish v1")?.fine()?;
    ana.oak("download v1 tool.bin -o ../fetched.bin")?.fine()?;
    assert!(fs::read(office.dir.path().join("fetched.bin"))? == bytes);
    ana.oak("download v1 tool.bin -o ../fetched.bin")?.exits(1)?;

    ana.oak("export ../app.oak")?.fine()?;
    ana.oak("import ../app.oak")?.exits(3)?;
    let about = ana.json("server info")?;
    let other = Office::open()?;
    let olga = other.operator("olga")?;
    let archive = office.dir.path().join("app.oak").display().to_string();
    olga.run(&["import", &archive, "--name", "copy"])?.exits(4)?;
    let small = Office::open_with(|config| config.limits.archive_bytes = 100_000)?;
    let refused = small.person("sam")?.run(&["import", &archive, "--name", "copy"])?;
    assert!(refused.code != 0 && refused.err.contains("over 100000 bytes"), "{}", refused.err);
    let key = about["signing_keys"][0].to_string();
    olga.run(&["server", "trust", "--name", "first", "--public-key", &key])?.fine()?;
    olga.run(&["import", &archive, "--name", "copy"])?.fine()?;
    let copy = other.dir.path().join("copy");
    olga.run_in(other.dir.path(), &["clone", "olga/copy"])?.fine()?;
    assert_eq!(fs::read_to_string(copy.join("shared.txt"))?, SHARED);

    let started = now_ns();
    let events = ana.oak("watch --after 0 --count 1 --json")?.fine()?.out;
    assert!(events.lines().next().is_some_and(|line| line.contains("change.landed")), "{events}");
    ana.oak("watch --seconds 1")?.fine()?;
    assert!(now_ns() - started < 20_000_000_000);
    Ok(())
}

#[test]
fn an_agent_can_do_everything_over_mcp() -> Any<()> {
    let office = Office::open()?;
    let ana = office.person("ana")?;
    let mut server = ana
        .command(&ana.desk, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut to = server.stdin.take().ok_or("no input")?;
    let mut from = BufReader::new(server.stdout.take().ok_or("no output")?).lines();
    let mut ask = |method: &str, params: Value| -> Any<Value> {
        writeln!(to, "{}", json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))?;
        Ok(serde_json::from_str(&from.next().ok_or("closed")??)?)
    };
    let hello = ask("initialize", json!({ "protocolVersion": "2025-06-18" }))?;
    assert_eq!(hello["result"]["protocolVersion"], json!("2025-06-18"));
    assert_eq!(ask("tools/list", json!({}))?["result"]["tools"].as_array().map(Vec::len), Some(3));
    assert_eq!(ask("nonsense", json!({}))?["error"]["code"], json!(-32601));
    let mut tool = |name: &str, arguments: Value| -> Any<Value> {
        let answer = ask("tools/call", json!({ "name": name, "arguments": arguments }))?;
        Ok(answer["result"]["structuredContent"].clone())
    };
    let hits = tool("oak_search", json!({ "query": "open an issue" }))?;
    assert!(hits["result"].to_string().contains("oak issue create"));
    let schema = tool("oak_schema", json!({ "command": "issue create" }))?;
    assert!(schema["result"]["input"]["properties"]["title"].is_object());

    ana.write("a.txt", "a\n")?;
    let mut run = |words: &[&str]| tool("oak_run", json!({ "args": words }));
    assert_eq!(run(&["init"])?["ok"], json!(true));
    assert_eq!(run(&["commit", "-m", "start"])?["ok"], json!(true));
    let address = format!("{}/ana/app", office.url);
    assert_eq!(run(&["connect", &address, "--create"])?["ok"], json!(true));
    assert_eq!(run(&["land"])?["result"]["report"]["status"], json!("landed"));
    assert_eq!(run(&["status", "--bogus"])?["error"]["kind"], json!("invalid"));
    assert_eq!(run(&["watch"])?["ok"], json!(false));
    assert_eq!(run(&["watch", "--after", "0", "--count", "1"])?["result"]["events"][0]["kind"], json!("change.landed"));
    let made = tool(
        "oak_run",
        json!({ "args": ["issue", "create"], "input": { "title": "From an agent" }, "dry_run": true }),
    )?;
    assert_eq!(made["result"]["number"], json!(1));
    let listed = tool("oak_run", json!({ "args": ["issue", "list"] }))?;
    assert_eq!(listed["result"]["items"], json!([]));
    drop(to);
    assert!(server.wait()?.success());
    Ok(())
}

#[test]
fn an_agent_has_its_own_key_and_its_help_is_credited() -> Any<()> {
    let office = Office::open()?;
    let ana = office.person("ana")?;
    found(&ana)?;
    let ben = office.person("ben")?;
    ana.oak("collaborator set ben --role write")?.fine()?;
    join(&ben, &[])?;

    let agents = office.dir.path().join("agents");
    let coder = agents.join("coder").display().to_string();
    let words = ["agent", "coder", "--into", &coder, "--model", "m1", "--path", "src", "--ttl-seconds", "864000"];
    let made = ana.run(&words)?.fine()?.out;
    assert!(made.contains(&format!("OAK_HOME={coder}")) && made.contains("may change   src"), "{made}");
    assert!(made.contains("less than you asked for") && !made.contains("repo.admin"), "{made}");
    assert_eq!(ana.run(&["agent", "coder", "--into", &coder])?.code, 1);

    ana.write("helped.txt", "together\n")?;
    ana.run(&["commit", "-m", "with help", "--helper", &coder])?.fine()?;
    ben.save("other.txt", "first\n")?;
    ben.oak("land")?.fine()?;
    ana.oak("sync")?.fine()?;
    ana.oak("land")?.fine()?;
    let credited = ana.json("change get main")?.to_string();
    assert!(credited.contains("oak.contributors.v1") && credited.contains("/coder"), "{credited}");

    let as_agent = |name: &str| Person {
        name: name.to_string(),
        office: &office,
        home: agents.join(name),
        desk: ana.desk.clone(),
    };
    let agent = as_agent("coder");
    assert!(agent.oak("whoami")?.fine()?.out.contains("may change files only under: src"));
    agent.save("src/own.txt", "by the agent\n")?;
    agent.oak("land")?.fine()?;
    let own = ana.json("change get main")?.to_string();
    assert!(own.contains("/coder"), "{own}");
    agent.oak("repo create second")?.exits(5)?;
    agent.save("outside.txt", "not allowed\n")?;
    assert!(agent.oak("land")?.exits(4)?.err.contains("outside the paths you may change"));
    ana.oak("undo")?.fine()?;
    fs::remove_file(ana.desk.join("outside.txt"))?;

    let made = ana.run(&["agent", "deploy", "--into", &agents.join("deploy").display().to_string(), "--path", "charts", "--lasting"])?;
    assert!(made.fine()?.out.contains("oak service-account remove svc.ana.deploy --org ana"));
    let bot = as_agent("deploy");
    bot.save("charts/one", "1\n")?;
    bot.oak("land")?.fine()?;
    bot.save("src/no.txt", "no\n")?;
    bot.oak("land")?.exits(4)?;
    ana.oak("service-account remove svc.ana.deploy --org ana")?.fine()?;
    bot.oak("whoami")?.exits(4)?;
    Ok(())
}

#[test]
fn an_app_works_where_it_is_installed_and_nowhere_else() -> Any<()> {
    let office = Office::open()?;
    let (ana, ben) = (office.person("ana")?, office.person("ben")?);
    found(&ana)?;
    ben.oak("org create tools")?.fine()?;
    let printed = ben.oak("app-key app.key")?.fine()?.out;
    assert_eq!(printed, ben.oak("app-key app.key")?.fine()?.out);
    let set = "app set --org tools --display-name Checker --permissions repo.read --public-keys";
    let app = ben.json(&format!("{set} {}", printed.trim()))?;
    let id = app["id"].as_str().ok_or("no id")?;
    let set = ana.json(&format!("installation set --org ana --app {id} --permissions repo.read"))?;
    let installation = set["id"].as_str().ok_or("no installation")?;

    let home = office.dir.path().join("checker");
    let into = home.display().to_string();
    ben.run(&["app-key", "app.key", "--sign-in", installation, "--into", &into])?.fine()?;
    let checker = Person {
        name: "checker".to_string(),
        office: &office,
        home,
        desk: ana.desk.clone(),
    };
    assert!(checker.oak("file read main src/lib.rs")?.fine()?.out.contains("fn one"));
    checker.oak("issue create --title no")?.exits(4)?;
    let proof = ben.oak(&format!("app-key app.key --prove {installation}"))?.fine()?.out;
    ben.run(&["app", "sign-in", "--proof", proof.trim()])?.fine()?;
    ben.run(&["app", "sign-in", "--proof", proof.trim()])?.exits(4)?;
    ana.oak(&format!("installation remove {installation} --org ana"))?.fine()?;
    checker.oak("file read main src/lib.rs")?.exits(4)?;
    Ok(())
}

#[test]
fn tags_branches_and_undo_say_what_the_server_has() -> Any<()> {
    let office = Office::open()?;
    let (ana, ben) = (office.person("ana")?, office.person("ben")?);
    found(&ana)?;
    ana.oak("collaborator set ben --role write")?.fine()?;
    join(&ben, &[])?;

    assert!(ana.oak("tag v1")?.fine()?.out.contains("oak tag v1 --share"));
    assert!(ana.oak("tag")?.fine()?.out.contains("v1  (only here)"));
    ana.oak("tag v1 --share --dry-run")?.fine()?;
    assert_eq!(ben.oak("tag")?.fine()?.out, "none\n");
    ana.oak("tag tags/v1 --share")?.fine()?;
    assert!(ben.oak("tag")?.fine()?.out.contains("v1  (only on the server)"));
    ben.oak("switch v1")?.fine()?;
    ben.oak("sync")?.exits(1)?;
    ben.oak("switch main")?.fine()?;

    ana.oak("switch -c side")?.fine()?;
    ana.save("side.txt", "one\n")?;
    let early = ana.oak("tag v2 --share")?.exits(5)?.err;
    assert!(early.contains("oak land"), "{early}");
    ana.oak("land --onto side")?.fine()?;
    ana.oak("sync")?.fine()?;
    assert_eq!(ana.json("status")?["waiting_to_land"], json!(0));
    assert!(ana.oak("propose --onto main --dry-run")?.fine()?.out.contains("review 1 'edit side.txt'"));
    ana.oak("land --onto main --dry-run")?.fine()?;
    ana.oak("tag v2 --share")?.fine()?;
    ben.oak("switch side")?.fine()?;
    assert_eq!(ben.read("side.txt")?, "one\n");
    ben.save("side.txt", "two\n")?;
    assert!(ben.oak("land")?.fine()?.out.contains("on side"));
    ana.oak("sync")?.fine()?;
    assert_eq!(ana.read("side.txt")?, "two\n");
    ana.oak("switch main")?.fine()?;
    assert!(!ana.desk.join("side.txt").exists());

    ana.save("main.txt", "m\n")?;
    let offline = Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(["status"])
        .current_dir(&ana.desk)
        .env("OAK_HOME", office.dir.path().join("nobody"))
        .output()?;
    let offline = String::from_utf8(offline.stdout)?;
    assert!(offline.contains("1 change waiting to land"), "{offline}");
    let undone = ana.oak("undo")?.fine()?.out;
    assert!(!undone.contains("server"), "{undone}");
    ana.oak("redo")?.fine()?;
    ana.oak("land")?.fine()?;
    ana.save("again.txt", "a\n")?;
    ana.oak("land")?.fine()?;
    ana.oak("undo")?.fine()?;
    let undone = ana.oak("undo")?.fine()?.out;
    assert!(undone.contains("the server still has"), "{undone}");
    ana.oak("sync")?.fine()?;
    assert_eq!(ana.read("again.txt")?, "a\n");
    Ok(())
}

#[test]
fn verdicts_are_signed_by_the_command() -> Any<()> {
    let office = Office::open()?;
    let (ana, ben) = (office.person("ana")?, office.person("ben")?);
    found(&ana)?;
    ana.oak("collaborator set ben --role write")?.fine()?;
    ana.oak("repo set-policy --signed-approvals --approvals-needed 1")?.fine()?;
    ana.save("feature.txt", "new\n")?;
    ana.oak("propose")?.fine()?;
    let newest = ana.json("log")?[0]["id"].as_str().ok_or("no change")?.to_string();
    let folder = office.dir.path();
    let decide = ["review", "verdict", "1", "approve", &newest[..12], "--repo", "ana/app"];
    ben.run_in(folder, &decide)?.fine()?;
    let detail = ana.json("review get 1")?;
    assert!(detail.to_string().contains("ed25519_sig"), "{detail}");
    ana.oak("review land 1")?.fine()?;
    Ok(())
}

#[test]
fn landing_is_never_reported_as_a_failure_afterwards() -> Any<()> {
    let office = Office::open()?;
    let (ana, ben) = (office.person("ana")?, office.person("ben")?);
    found(&ana)?;
    ana.oak("collaborator set ben --role write")?.fine()?;
    join(&ben, &[])?;
    ben.save("shared.txt", "from ben\n")?;
    ben.oak("land")?.fine()?;
    ana.save("other.txt", "from ana\n")?;
    ana.write("shared.txt", "not committed yet\n")?;
    let said = ana.oak("land")?.fine()?.out;
    assert!(said.starts_with("landed 1 change on main"), "{said}");
    assert!(said.contains("did not follow") && said.contains("shared.txt"), "{said}");
    assert!(said.ends_with("next: oak sync\n"), "{said}");
    assert_eq!(ana.read("shared.txt")?, "not committed yet\n");
    assert!(ben.oak("sync")?.fine()?.out.contains("sync"));
    assert_eq!(ben.read("other.txt")?, "from ana\n");
    Ok(())
}

fn kept_state(person: &Person<'_>) -> Any<Vec<(PathBuf, Vec<u8>)>> {
    let mut held = Vec::new();
    for path in walk(&person.desk)? {
        let is_state = path.extension().is_some_and(|kind| kind == "json");
        if path.is_file() && (is_state || !path.starts_with(person.desk.join(".oak"))) {
            held.push((path.clone(), fs::read(&path)?));
        }
    }
    held.sort();
    Ok(held)
}

#[test]
fn a_trial_run_leaves_the_workspace_as_it_was() -> Any<()> {
    let office = Office::open()?;
    let (ana, ben) = (office.person("ana")?, office.person("ben")?);
    found(&ana)?;
    ana.oak("collaborator set ben --role write")?.fine()?;
    join(&ben, &[])?;
    ana.save("news.txt", "news\n")?;
    ana.oak("land")?.fine()?;
    let rules = r#"[{"path":"src","readers":["ana"],"writers":null}]"#;
    ana.run(&["repo", "set-path-rules", "--rules", rules])?.fine()?;
    ben.save("mine.txt", "one\n")?;
    ben.save("mine.txt", "two\n")?;
    ben.oak("undo")?.fine()?;
    ben.write("shared.txt", "unsaved\n")?;
    let refs = |person: &Person<'_>| person.json("log remote/main");
    let (files, seen) = (kept_state(&ben)?, refs(&ben)?);
    for line in ["sync", "land", "propose", "stash", "restore .", "switch -c new", "commit -m x", "tag t"] {
        ben.oak(&format!("{line} --dry-run"))?.fine()?;
        assert!(kept_state(&ben)? == files, "{line} changed something");
    }
    assert_eq!(refs(&ben)?, seen);
    ben.oak("restore .")?.fine()?;
    ben.oak("sync")?.fine()?;
    assert!(!ben.desk.join("src").exists());
    assert_eq!(ben.read("news.txt")?, "news\n");
    Ok(())
}

#[test]
fn connecting_elsewhere_forgets_what_the_last_server_had() -> Any<()> {
    let office = Office::open()?;
    let ana = office.person("ana")?;
    found(&ana)?;
    assert_eq!(ana.json("status")?["waiting_to_land"], json!(0));
    ana.run(&["connect", &format!("{}/ana/second", office.url), "--create"])?.fine()?;
    assert_eq!(ana.json("status")?["waiting_to_land"], json!(1));
    ana.oak("land")?.fine()?;
    assert_eq!(ana.json("status")?["waiting_to_land"], json!(0));
    let again = office.dir.path().join("again").display().to_string();
    ana.run(&["clone", &format!("{}/ana/second", office.url), &again])?.fine()?;
    assert_eq!(fs::read_to_string(Path::new(&again).join("shared.txt"))?, SHARED);
    Ok(())
}

#[test]
fn a_recovery_code_brings_an_account_back() -> Any<()> {
    let office = Office::open()?;
    let root = office.operator("olga")?;
    let ana = office.person("ana")?;
    found(&ana)?;
    let trust = office.certificate.display().to_string();
    let given = root.json(&format!("account invite --recovers ana --server {}", office.url))?;
    let code = given["code"].as_str().ok_or("no code")?;
    fs::remove_dir_all(&ana.home)?;
    ana.oak("land")?.exits(4)?;
    ana.run(&["recover", code, &office.url, "--trust", &trust])?.fine()?;
    ana.save("back.txt", "back\n")?;
    ana.oak("land")?.fine()?;
    ana.run(&["recover", code, &office.url])?.exits(1)?;
    Ok(())
}

#[test]
fn work_done_before_connecting_is_signed_with_the_account() -> Any<()> {
    let office = Office::open()?;
    let ana = office.person("ana")?;
    ana.oak("init")?.fine()?;
    ana.write("a.txt", "a\n")?;
    let first = ana.oak("commit -m start")?.fine()?.out;
    assert!(!first.contains("unsigned"), "{first}");
    assert_eq!(ana.json("log")?[0]["author"], json!("ana"));
    Ok(())
}

#[test]
fn the_guide_topics_use_commands_that_exist() -> Any<()> {
    let binary = Path::new(env!("CARGO_BIN_EXE_oak"));
    let mut checked = 0;
    for topic in ["pipelines", "agents", "rules"] {
        let shown = Command::new(binary).args(["guide", topic]).output()?;
        checked += oaktree_testing::scrape::check_commands("oak", binary, &String::from_utf8(shown.stdout)?)?;
    }
    assert!(checked >= 15, "only {checked} commands were checked");
    let example = include_str!("../guide/pipelines.md");
    let example = example.split("```toml\n").nth(1).and_then(|rest| rest.split("```").next());
    let example = oaktree_platform::pipeline_spec::ProjectFile::parse(example.ok_or("no example")?)?;
    assert_eq!(example.pipelines["check"].jobs.len(), 2);
    Ok(())
}

#[test]
fn the_operator_guide_uses_commands_that_exist() -> Any<()> {
    let binary = std::path::Path::new(env!("CARGO_BIN_EXE_oak"));
    let checked: usize = oaktree_server::guide::TOPICS
        .iter()
        .map(|topic| oaktree_testing::scrape::check_commands("oak", binary, topic.text))
        .sum::<Any<usize>>()?;
    assert!(checked >= 5, "only {checked} commands were checked");
    Ok(())
}

#[test]
fn work_that_was_merged_lands_and_syncs() -> Any<()> {
    let office = Office::open()?;
    let (ana, ben) = (office.person("ana")?, office.person("ben")?);
    found(&ana)?;
    ana.oak("collaborator set ben --role write")?.fine()?;
    join(&ben, &[])?;

    ben.oak("switch -c login")?.fine()?;
    ben.save("login.txt", "one\n")?;
    ben.save("login.txt", "two\n")?;
    ben.oak("switch main")?.fine()?;
    ben.save("menu.txt", "menu\n")?;
    ben.oak("merge login")?.fine()?;
    assert_eq!(ben.json("status")?["waiting_to_land"], json!(4));
    ben.oak("land --dry-run")?.fine()?;
    ben.oak("land")?.fine()?;
    assert_eq!(ben.json("status")?["waiting_to_land"], json!(0));
    ana.oak("sync")?.fine()?;
    assert_eq!((ana.read("login.txt")?, ana.read("menu.txt")?), ("two\n".into(), "menu\n".into()));
    let log = ana.json("log")?;
    assert!(log.to_string().contains("edit menu.txt"), "{log}");

    ben.oak("switch -c logout")?.fine()?;
    ben.save("logout.txt", "bye\n")?;
    ben.oak("switch main")?.fine()?;
    ben.save("menu.txt", "ben\n")?;
    ben.oak("merge logout")?.fine()?;
    ana.save("menu.txt", "ana\n")?;
    ana.save("news.txt", "news\n")?;
    ana.oak("land")?.fine()?;
    ben.oak("land")?.exits(3)?;
    ben.oak("sync")?.exits(3)?;
    assert_eq!(
        ben.read("menu.txt")?,
        "<<<<<<< theirs\nana\n=======\nben\n>>>>>>> mine\n"
    );
    ben.oak("resolve menu.txt --mine")?.fine()?;
    ben.oak("continue")?.fine()?;
    assert_eq!(ben.read("news.txt")?, "news\n");
    ben.oak("land")?.fine()?;
    ana.oak("sync")?.fine()?;
    assert_eq!((ana.read("menu.txt")?, ana.read("logout.txt")?), ("ben\n".into(), "bye\n".into()));

    ben.oak("switch -c third")?.fine()?;
    ben.save("third.txt", "3\n")?;
    ben.oak("switch main")?.fine()?;
    ben.save("fourth.txt", "4\n")?;
    ben.oak("merge third")?.fine()?;
    ana.save("news.txt", "more\n")?;
    ana.oak("land")?.fine()?;
    assert!(ben.oak("propose")?.fine()?.out.contains("review 1"));
    ana.oak("review land 1")?.fine()?;
    ben.oak("sync")?.fine()?;
    assert_eq!((ben.read("third.txt")?, ben.read("news.txt")?), ("3\n".into(), "more\n".into()));
    assert_eq!(ben.json("status")?["waiting_to_land"], json!(0));
    Ok(())
}

#[test]
fn a_person_signs_in_through_their_company() -> Any<()> {
    let runtime = Runtime::new()?;
    let provider = runtime.block_on(Provider::start("bo@example.com"))?;
    let office = Office::open_with(|config| config.allow_private_networks = true)?;
    let ana = office.person("ana")?;
    ana.oak("org create acme")?.fine()?;
    ana.run(&[
        "sso", "set", "--org", "acme", "--issuer", &provider.url, "--client-id", CLIENT_ID, "--client-secret",
        CLIENT_SECRET, "--role", "write", "--session-seconds", "3600", "--domains", "[\"example.com\"]",
    ])?
    .fine()?;

    let laptop = office.dir.path().join("laptop.home");
    let trust = office.certificate.display().to_string();
    let mut login = Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(["login", &office.url, "--trust", &trust, "--label", "laptop", "--sso", "acme"])
        .env("OAK_HOME", &laptop)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(login.stderr.take().ok_or("no output")?).lines();
    let code = lines.next().ok_or("no code")??;
    let code = code.strip_prefix("code: ").ok_or("no code")?;
    let page = lines.find_map(|line| line.ok().filter(|line| line.starts_with("http"))).ok_or("no page")?;

    let page = url::Url::parse(&page)?;
    let at = page.socket_addrs(|| None)?[0];
    let path = format!("{}?{}", page.path(), page.query().unwrap_or_default());
    let back = url::Url::parse(&runtime.block_on(read_plain(at, &path))?)?;
    let server = office.server.as_ref().ok_or("closed")?;
    let browser = server.visitor(oaktree_client::Transport::Http2)?;
    let show = |call: Call<'_>| -> Any<String> {
        let reply = runtime.block_on(async { browser.send(call).await?.read(1 << 20).await })?;
        Ok(String::from_utf8(reply)?)
    };
    let arrived = format!("{}?{}", back.path(), back.query().unwrap_or_default());
    let asked = show(Call::get(&arrived))?;
    assert!(asked.contains(code) && asked.contains("laptop"), "{asked}");
    let confirm = asked.split("name=\"confirm\" value=\"").nth(1).and_then(|rest| rest.split('"').next());
    let form = format!("confirm={}", confirm.ok_or("nothing to confirm")?);
    show(Call::post(back.path(), "application/x-www-form-urlencoded", form.into_bytes()))?;
    assert!(login.wait()?.success());

    let said = Command::new(env!("CARGO_BIN_EXE_oak")).arg("whoami").env("OAK_HOME", &laptop).output()?;
    let said = Said::from(&["whoami"], said)?.fine()?.out;
    assert!(said.starts_with("bo.acme on "), "{said}");
    Ok(())
}
