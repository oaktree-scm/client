use crate::error::{At, CliError, Done};
use oaktree_auth::{CapabilityToken, IssuedToken};
use oaktree_client::SOCKET;
use oaktree_core::Contribution;
use oaktree_crypto::{HybridKeypair, TrustedRoots};
use oaktree_storage::write_private_file;
use oaktree_workspace::Helper;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use url::Url;

const SETTINGS: &str = "config.toml";
const ACCOUNT: &str = "account.json";
const KEY: &str = "key";
const TOKEN: &str = "token";
const SESSION: &str = "session.json";
const ROOTS: &str = "roots.pem";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub name: Option<String>,
    pub server: Option<String>,
    pub cache: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub server: String,
    pub name: String,
}

pub struct Home {
    dir: PathBuf,
}

#[derive(Clone)]
pub struct ServerHome {
    dir: PathBuf,
}

fn read_if_there(path: &Path) -> Done<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).at(path),
    }
}

fn private_dir(path: &Path) -> Done<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path).at(path)
}

pub fn read_key(path: &Path) -> Done<Option<Arc<HybridKeypair>>> {
    let Some(text) = read_if_there(path)? else {
        return Ok(None);
    };
    let damaged = || CliError::Failed(format!("{} does not hold a key", path.display()));
    let text = String::from_utf8(text).map_err(|_| damaged())?;
    Ok(Some(Arc::new(HybridKeypair::from_hex(&text).map_err(|_| damaged())?)))
}

impl Home {
    pub fn find() -> Done<Self> {
        let set = |name: &str| env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        let dir = set("OAK_HOME")
            .or_else(|| set("XDG_CONFIG_HOME").map(|dir| dir.join("oak")))
            .or_else(|| set("HOME").map(|dir| dir.join(".config/oak")))
            .ok_or_else(|| {
                CliError::Usage("set OAK_HOME to say where your keys are kept".to_string())
            })?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn settings(&self) -> Done<Settings> {
        let path = self.dir.join(SETTINGS);
        let text = read_if_there(&path)?.unwrap_or_default();
        toml::from_slice(&text)
            .map_err(|error| CliError::Failed(format!("{}: {error}", path.display())))
    }

    pub fn save_settings(&self, settings: &Settings) -> Done<()> {
        private_dir(&self.dir)?;
        let text = toml::to_string(settings).map_err(|error| CliError::Failed(error.to_string()))?;
        Ok(write_private_file(&self.dir.join(SETTINGS), text.as_bytes())?)
    }

    pub fn agent(&self, server: &str) -> Done<Option<(String, Arc<HybridKeypair>)>> {
        let Some(token) = read_if_there(&self.dir.join(TOKEN))? else {
            return Ok(None);
        };
        let token = String::from_utf8_lossy(&token).trim().to_string();
        let is_for_it = self.settings()?.server.as_deref() == Some(server);
        Ok(read_key(&self.dir.join(KEY))?.filter(|_| is_for_it).map(|key| (token, key)))
    }

    pub fn for_agent(&self, dir: &Path, server: &str, name: &str) -> Done<Self> {
        let home = Self { dir: dir.to_path_buf() };
        home.save_settings(&Settings {
            name: Some(name.to_string()),
            server: Some(server.to_string()),
            cache: self.settings()?.cache,
        })?;
        let cache = self.settings()?.cache.filter(|cache| !cache.starts_with(SOCKET));
        for address in std::iter::once(server).chain(cache.as_deref()) {
            if let Some(roots) = read_if_there(&self.server(address)?.dir.join(ROOTS))? {
                home.server(address)?.write(ROOTS, &roots)?;
            }
        }
        Ok(home)
    }

    pub fn save_agent(&self, key: &HybridKeypair, token: &str) -> Done<()> {
        write_private_file(&self.dir.join(KEY), key.to_hex().as_bytes())?;
        Ok(write_private_file(&self.dir.join(TOKEN), token.as_bytes())?)
    }

    pub fn save_service(&self, server: &str, name: &str, key: &HybridKeypair) -> Done<()> {
        let place = self.server(server)?;
        place.write(KEY, key.to_hex().as_bytes())?;
        place.save_account(&Account {
            server: server.to_string(),
            name: name.to_string(),
        })
    }

    pub fn server(&self, address: &str) -> Done<ServerHome> {
        let url = Url::parse(address)
            .map_err(|error| CliError::Usage(format!("'{address}' is not an address: {error}")))?;
        let host = url
            .host_str()
            .ok_or_else(|| CliError::Usage(format!("'{address}' has no host")))?;
        let port = url.port_or_known_default().unwrap_or(443);
        let name = format!("{host}_{port}").replace(['/', ':', '[', ']'], "_");
        Ok(ServerHome {
            dir: self.dir.join("servers").join(name),
        })
    }
}

impl ServerHome {
    fn read<T: DeserializeOwned>(&self, name: &str) -> Done<Option<T>> {
        let held = read_if_there(&self.dir.join(name))?;
        Ok(held.map(|bytes| serde_json::from_slice(&bytes)).transpose()?)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Done<()> {
        private_dir(&self.dir)?;
        Ok(write_private_file(&self.dir.join(name), bytes)?)
    }

    pub fn account(&self) -> Done<Option<Account>> {
        self.read(ACCOUNT)
    }

    pub fn key(&self) -> Done<Option<Arc<HybridKeypair>>> {
        read_key(&self.dir.join(KEY))
    }

    pub fn key_or_new(&self) -> Done<Arc<HybridKeypair>> {
        if let Some(key) = self.key()? {
            return Ok(key);
        }
        let key = HybridKeypair::generate()?;
        self.write(KEY, key.to_hex().as_bytes())?;
        Ok(Arc::new(key))
    }

    pub fn session(&self) -> Option<IssuedToken> {
        self.read(SESSION).ok().flatten()
    }

    pub fn save_session(&self, session: &IssuedToken) -> Done<()> {
        self.write(SESSION, &serde_json::to_vec(session)?)
    }

    pub fn save_account(&self, account: &Account) -> Done<()> {
        self.write(ACCOUNT, &serde_json::to_vec_pretty(account)?)?;
        self.remove(SESSION)
    }

    pub fn roots(&self) -> Done<TrustedRoots> {
        match read_if_there(&self.dir.join(ROOTS))? {
            Some(pem) => Ok(TrustedRoots::from_pem(&pem)?),
            None => Ok(TrustedRoots::System),
        }
    }

    pub fn trust(&self, certificate: &Path) -> Done<()> {
        let pem = fs::read(certificate).at(certificate)?;
        TrustedRoots::from_pem(&pem)?;
        self.write(ROOTS, &pem)
    }

    fn remove(&self, name: &str) -> Done<()> {
        let path = self.dir.join(name);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error).at(&path),
            _ => Ok(()),
        }
    }

    pub fn forget_identity(&self) -> Done<()> {
        for name in [SESSION, ACCOUNT, KEY] {
            self.remove(name)?;
        }
        Ok(())
    }
}

pub fn helper(dir: &Path) -> Done<Helper> {
    let path = dir.join(TOKEN);
    let missing = || CliError::Failed(format!("{} is missing", dir.join(KEY).display()));
    let claims = CapabilityToken::decode_unverified(fs::read_to_string(&path).at(&path)?.trim())?.claims;
    let not_an_agent = || CliError::Failed(format!("{} is not an agent's token", path.display()));
    let agent = claims.agent.ok_or_else(not_an_agent)?;
    Ok(Helper {
        contribution: Contribution {
            contributor_id: claims.actor,
            root_sponsor: claims.subject.key(),
            role: agent.role,
            model_id: agent.model_id,
            harness_id: agent.harness_id,
        },
        key: read_key(&dir.join(KEY))?.ok_or_else(missing)?,
    })
}
