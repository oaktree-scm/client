use crate::error::{CliError, Done, usage};
use crate::home::{ServerHome, read_key};
use crate::output::{Report, tell};
use crate::session::Session;
use crate::text;
use oaktree_api::accounts::{DeviceLoginStarted, KeyProof};
use oaktree_api::accounts::WhoAmI;
use oaktree_api::apps::prove_installation;
use oaktree_api::orgs::Role;
use oaktree_api::permissions::Permissions;
use oaktree_api::tokens::IssuedToken;
use oaktree_client::{Client, ClientError, Identity, now_ns};
use oaktree_core::RepoPath;
use oaktree_crypto::HybridKeypair;
use oaktree_storage::write_private_file;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn fresh_place(
    session: &Session,
    command: &str,
    address: Option<String>,
) -> Done<(String, ServerHome)> {
    session.for_real(command)?;
    let server = match address {
        Some(address) => address.trim_end_matches('/').to_string(),
        None => session.default_server()?,
    };
    let home = session.home.server(&server)?;
    if let Some(account) = home.account()? {
        return Err(CliError::Failed(format!(
            "this machine is already signed in to {server} as {}; use 'oak logout' first",
            account.name
        )));
    }
    Ok((server, home))
}

fn visitor(session: &Session, server: &str, home: &ServerHome) -> Done<Client> {
    session.connect(server, home, Identity::Nobody)
}

fn signed_in(session: &Session, server: &str, name: &str, how: &str) -> Done<Report> {
    session.sign_in_as(server, name)?;
    let text = format!("{how}; signed in to {server} as {name}");
    Ok(Report::new(&json!({ "account": name, "server": server }), text)?.then("oak whoami"))
}

fn machine_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "a machine".to_string())
}

async fn wait_for_approval(
    client: &Client,
    started: &DeviceLoginStarted,
) -> Result<Option<String>, ClientError> {
    let input = json!({ "device_code": started.device_code });
    while now_ns() < started.expires_at_ns {
        tokio::time::sleep(Duration::from_secs(u64::from(started.poll_every_seconds))).await;
        if let Some(name) = client.ask("device.finish", input.clone()).await? {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

pub fn login(
    session: &Session,
    address: Option<String>,
    label: Option<String>,
    sso: Option<String>,
) -> Done<Report> {
    let (server, home) = fresh_place(session, "login", address)?;
    let key = home.key_or_new()?;
    let client = visitor(session, &server, &home)?;
    let input = json!({
        "public_key": key.public_key(),
        "label": label.unwrap_or_else(machine_name),
    });
    let started: DeviceLoginStarted = session.wait(client.ask("device.start", input))?;
    let left = text::how_long_until(started.expires_at_ns);
    if let Some(org) = sso {
        let input = json!({ "org": org, "user_code": started.user_code });
        let page: Value = session.wait(client.ask("sso.start", input))?;
        let url = page.get("url").and_then(Value::as_str).unwrap_or_default();
        tell(&format!("code: {}", started.user_code));
        tell(&format!("open this within {left} and check that it shows the same code:\n{url}"));
    } else {
        tell(&format!("code: {}", started.user_code));
        tell(&format!(
            "within {left}, on a machine that is signed in: oak device approve {}",
            started.user_code
        ));
    }
    match session.wait(wait_for_approval(&client, &started))? {
        Some(name) => signed_in(session, &server, &name, "approved"),
        None => Err(CliError::Failed("nobody approved the code in time".to_string())),
    }
}

pub fn register(
    session: &Session,
    name: &str,
    address: Option<String>,
    code: Option<String>,
    display_name: Option<String>,
) -> Done<Report> {
    let (server, home) = fresh_place(session, "register", address)?;
    let key = home.key_or_new()?;
    let client = visitor(session, &server, &home)?;
    let input = json!({
        "account": name,
        "public_key": key.public_key(),
        "display_name": display_name,
        "code": code,
    });
    let _: Value = session.wait(client.ask("account.register", input))?;
    signed_in(session, &server, name, "account opened")
}

pub fn recover(
    session: &Session,
    code: &str,
    address: Option<String>,
) -> Done<Report> {
    let (server, home) = fresh_place(session, "recover", address)?;
    let key = home.key_or_new()?;
    let client = visitor(session, &server, &home)?;
    let input = json!({ "code": code, "public_key": key.public_key() });
    let account: Value = session.wait(client.ask("account.recover", input))?;
    let name = account.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    signed_in(session, &server, &name, "account recovered")
}

pub fn logout(session: &Session, force: bool) -> Done<Report> {
    session.for_real("logout")?;
    let server = session.default_server()?;
    let home = session.home.server(&server)?;
    let (Some(account), Some(key)) = (home.account()?, home.key()?) else {
        return Err(CliError::NotSignedIn(server));
    };
    let identity = Identity::Account {
        name: account.name.clone(),
        key: key.clone(),
    };
    let client = session.connect(&server, &home, identity)?;
    let input = json!({ "key_id": key.public_key().key_id_hex() });
    let told = session.wait(client.ask::<Value>("key.remove", input));
    if !force {
        told?;
    }
    home.forget_identity()?;
    let text = format!("{} is signed out of {server}, and this machine's key is gone", account.name);
    Ok(Report::new(&json!({ "account": account.name, "server": server }), text)?)
}

pub fn whoami(session: &Session) -> Done<Report> {
    let server = session.default_server()?;
    let client = session.signed_in(&server)?;
    let me: WhoAmI = session.wait(client.ask("account.show", json!({})))?;
    let mut result = serde_json::to_value(&me)?;
    let mut text = format!("{} on {server}\nmay: {}", me.actor, me.permissions);
    if !me.write_paths.is_empty() {
        let paths: Vec<String> = me.write_paths.iter().map(ToString::to_string).collect();
        text.push_str(&format!("\nmay change files only under: {}", paths.join(", ")));
    }
    if let Value::Object(fields) = &mut result {
        fields.insert("server".to_string(), json!(server));
    }
    Ok(Report::new(&result, text)?)
}

pub fn cache(
    session: &Session,
    address: Option<String>,
    off: bool,
) -> Done<Report> {
    let mut settings = session.home.settings()?;
    if address.is_some() || off {
        session.for_real("cache")?;
        if let (Some(address), Some(certificate)) = (&address, &session.global.trust) {
            session.home.server(address)?.trust(certificate)?;
        }
        settings.cache = address;
        session.home.save_settings(&settings)?;
    }
    let text = match &settings.cache {
        Some(address) => format!("downloads go through {address}"),
        None => "downloads come straight from the server".to_string(),
    };
    Ok(Report::new(&json!({ "cache": settings.cache }), text)?)
}

pub struct NewAgent {
    pub name: String,
    pub into: PathBuf,
    pub paths: Vec<String>,
    pub allow: Vec<String>,
    pub model: Option<String>,
    pub harness: Option<String>,
    pub ttl_seconds: Option<u64>,
    pub everywhere: bool,
}

struct Workplace {
    server: String,
    client: Arc<Client>,
    place: Option<(String, String)>,
    paths: Vec<RepoPath>,
    dir: PathBuf,
}

impl NewAgent {
    fn workplace(&self, session: &Session) -> Done<Workplace> {
        session.for_real("agent")?;
        let dir = session.dir()?.join(&self.into);
        if std::fs::read_dir(&dir).is_ok_and(|mut held| held.next().is_some()) {
            return Err(CliError::Failed(format!("{} is not empty", dir.display())));
        }
        let server = session.default_server()?;
        Ok(Workplace {
            client: session.signed_in(&server)?,
            place: if self.everywhere { None } else { Some(session.repo_place()?) },
            paths: self.paths.iter().map(RepoPath::new).collect::<Result<_, _>>()?,
            server,
            dir,
        })
    }

    fn permissions(&self, own: Permissions) -> Done<Permissions> {
        if self.allow.is_empty() {
            return Ok(own.intersect(Role::Write.permissions()));
        }
        self.allow.iter().try_fold(Permissions::NONE, |sum, name| match Permissions::parse(name) {
            Some(one) => Ok(sum.union(one)),
            None => usage(format!("there is no permission '{name}'; there is {}", Permissions::all())),
        })
    }
}

impl Workplace {
    fn limits(&self) -> Value {
        let mut limits = json!({ "write_paths": self.paths });
        if let Some((org, repo)) = &self.place {
            limits["org"] = json!(org);
            limits["repo"] = json!(repo);
        }
        limits
    }

    fn describe(&self, permissions: Permissions) -> String {
        let place = match &self.place {
            Some((org, repo)) => format!("{org}/{repo}"),
            None => "everything you can reach".to_string(),
        };
        let paths: Vec<String> = self.paths.iter().map(ToString::to_string).collect();
        let paths = if paths.is_empty() { "anything".to_string() } else { paths.join(", ") };
        format!(
            "  in           {place}\n  may          {permissions}\n  may change   {paths}\n  \
             run it with  OAK_HOME={}",
            self.dir.display()
        )
    }
}

pub fn agent(session: &Session, wanted: NewAgent) -> Done<Report> {
    let place = wanted.workplace(session)?;
    let me: WhoAmI = session.wait(place.client.ask("account.show", json!({})))?;
    let permissions = wanted.permissions(me.permissions)?;
    let key = HybridKeypair::generate()?;
    let mut limits = place.limits();
    limits["permissions"] = json!(permissions);
    let mut input = json!({
        "agent": {
            "name": wanted.name,
            "model_id": wanted.model,
            "harness_id": wanted.harness,
            "signing_key": key.public_key(),
        },
        "limits": limits,
        "bound_key": key.public_key(),
    });
    if let Some(seconds) = wanted.ttl_seconds {
        input["ttl_seconds"] = json!(seconds);
    }
    let asked_at = now_ns();
    let made: IssuedToken = session.wait(place.client.ask("token.create", input))?;
    let home = session.home.for_agent(&place.dir, &place.server, &made.actor)?;
    home.save_agent(&key, &made.token)?;
    let mut text = format!(
        "{} may work for {}\n{}",
        made.actor,
        text::how_long_until(made.expires_at_ns),
        place.describe(permissions)
    );
    let given = u64::try_from(made.expires_at_ns.saturating_sub(asked_at)).unwrap_or(0) / 1_000_000_000;
    if wanted.ttl_seconds.is_some_and(|asked| given + 60 < asked) {
        text.push_str(
            "\nthat is less than you asked for: it can't work longer than your own session; \
             '--lasting' makes an account that stays",
        );
    }
    let result = json!({
        "agent": made.actor,
        "token_id": made.token_id,
        "expires_at_ns": made.expires_at_ns,
        "permissions": permissions,
        "write_paths": place.paths,
        "home": place.dir,
    });
    Ok(Report::new(&result, text)?.then(format!("to credit its help: oak commit -m <message> --helper {}", place.dir.display())))
}

fn app_proof_of(session: &Session, file: &Path, installation: &str) -> Done<(Arc<HybridKeypair>, KeyProof)> {
    let file = session.dir()?.join(file);
    let key = read_key(&file)?
        .ok_or_else(|| CliError::Failed(format!("there is no key in {}", file.display())))?;
    let proof = prove_installation(&key, installation, now_ns())?;
    Ok((key, proof))
}

pub fn app_key(session: &Session, file: &Path) -> Done<Report> {
    let file = session.dir()?.join(file);
    let key = match read_key(&file)? {
        Some(key) => key,
        None => {
            session.for_real("app-key")?;
            let key = HybridKeypair::generate()?;
            write_private_file(&file, key.to_hex().as_bytes())?;
            Arc::new(key)
        }
    };
    let public = key.public_key();
    Ok(Report::new(&public, serde_json::to_string(&json!([public]))?)?)
}

pub fn app_proof(session: &Session, file: &Path, installation: &str) -> Done<Report> {
    let (_, proof) = app_proof_of(session, file, installation)?;
    Ok(Report::new(&proof, serde_json::to_string(&proof)?)?)
}

pub fn app_sign_in(session: &Session, file: &Path, installation: &str, into: &Path) -> Done<Report> {
    session.for_real("app-key")?;
    let (key, proof) = app_proof_of(session, file, installation)?;
    let server = session.default_server()?;
    let client = visitor(session, &server, &session.home.server(&server)?)?;
    let made: IssuedToken = session.wait(client.ask("app.sign_in", json!({ "proof": proof })))?;
    let dir = session.dir()?.join(into);
    let home = session.home.for_agent(&dir, &server, &made.actor)?;
    home.save_agent(&key, &made.token)?;
    let text = format!(
        "{} may work for {}\n  run it with  OAK_HOME={}",
        made.actor,
        text::how_long_until(made.expires_at_ns),
        dir.display()
    );
    let result = json!({ "app": made.actor, "expires_at_ns": made.expires_at_ns, "home": dir });
    Ok(Report::new(&result, text)?)
}

pub fn service(session: &Session, wanted: NewAgent) -> Done<Report> {
    let place = wanted.workplace(session)?;
    let (org, repo) = session.repo_place()?;
    let key = HybridKeypair::generate()?;
    let input = json!({
        "org": org,
        "name": wanted.name,
        "public_key": key.public_key(),
        "role": Role::Write,
        "limits": { "repo": repo, "write_paths": place.paths },
    });
    let made: Value = session.wait(place.client.ask("service_account.create", input))?;
    let name = made.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let home = session.home.for_agent(&place.dir, &place.server, &name)?;
    home.save_service(&place.server, &name, &key)?;
    let text = format!(
        "{name} may work until someone removes it\n{}",
        place.describe(Role::Write.permissions())
    );
    let result = json!({ "account": name, "write_paths": place.paths, "home": place.dir });
    Ok(Report::new(&result, text)?.then(format!("oak service-account remove {name} --org {org}")))
}
