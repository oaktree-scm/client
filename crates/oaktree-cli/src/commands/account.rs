use super::online::trust;
use crate::args::Trust;
use crate::error::{CliError, Done};
use crate::home::{AgentHome, ServerHome};
use crate::output::{Report, tell};
use crate::session::Session;
use crate::text;
use oaktree_auth::{DeviceLoginStarted, IssuedToken};
use oaktree_client::{Client, ClientError, Identity, SOCKET, now_ns};
use oaktree_platform::accounts::WhoAmI;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

fn fresh_place(
    session: &Session,
    command: &str,
    address: Option<String>,
    certificates: &Trust,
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
    trust(&home, certificates)?;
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
    certificates: &Trust,
) -> Done<Report> {
    let (server, home) = fresh_place(session, "login", address, certificates)?;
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
    certificates: &Trust,
) -> Done<Report> {
    let (server, home) = fresh_place(session, "register", address, certificates)?;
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
    certificates: &Trust,
) -> Done<Report> {
    let (server, home) = fresh_place(session, "recover", address, certificates)?;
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
    let text = format!("{} on {server}\nmay: {}", me.actor, me.permissions);
    if let Value::Object(fields) = &mut result {
        fields.insert("server".to_string(), json!(server));
    }
    Ok(Report::new(&result, text)?)
}

pub fn cache(
    session: &Session,
    address: Option<String>,
    off: bool,
    certificates: &Trust,
) -> Done<Report> {
    let mut settings = session.home.settings()?;
    if address.is_some() || off {
        session.for_real("cache")?;
        if let Some(address) = &address
            && !address.starts_with(SOCKET)
        {
            trust(&session.home.server(address)?, certificates)?;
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

pub fn agent(
    session: &Session,
    mut spec: Value,
    into: &Path,
    ttl_seconds: Option<u64>,
    everywhere: bool,
) -> Done<Report> {
    session.for_real("agent")?;
    let server = session.default_server()?;
    let client = session.signed_in(&server)?;
    let limits = if everywhere {
        json!({})
    } else {
        let (org, repo) = session.repo_place()?;
        json!({ "org": org, "repo": repo })
    };
    let into = session.dir()?.join(into);
    let place = AgentHome::create(&into)?;
    let public_key = json!(place.key()?.public_key());
    spec["signing_key"] = public_key.clone();
    let mut input = json!({ "agent": spec, "limits": limits, "bound_key": public_key });
    if let Some(seconds) = ttl_seconds {
        input["ttl_seconds"] = json!(seconds);
    }
    let made: IssuedToken = session.wait(client.ask("token.create", input))?;
    place.save_token(&made.token)?;
    let (key, token) = (place.key_path(), place.token_path());
    let text = format!(
        "{} may work for {}; it uses\n  OAK_KEY_FILE={}\n  OAK_TOKEN=\"$(cat {})\"",
        made.actor,
        text::how_long_until(made.expires_at_ns),
        key.display(),
        token.display()
    );
    let result = json!({
        "agent": made.actor,
        "token_id": made.token_id,
        "expires_at_ns": made.expires_at_ns,
        "key_file": key,
        "token_file": token,
    });
    Ok(Report::new(&result, text)?.then(format!("oak commit --helper {}", into.display())))
}
