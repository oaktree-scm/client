use crate::args::Global;
use crate::error::{At, CliError, Done, usage};
use crate::home::{Account, Home, ServerHome, read_key};
use crate::output::Report;
use oaktree_auth::{CapabilityToken, IssuedToken};
use oaktree_client::remote::Remote;
use oaktree_client::{Client, ClientError, Identity, SOCKET, Transport, now_ns};
use oaktree_core::RepoPath;
use oaktree_crypto::{HybridKeypair, ObjectId, TrustedRoots};
use oaktree_merge::Signer;
use oaktree_workspace::{Act, Workspace, WorkspaceConfig, WorkspaceError};
use std::cell::RefCell;
use std::env;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::runtime::Runtime;

pub struct Who {
    pub name: String,
    pub key: Option<Arc<HybridKeypair>>,
    token: Option<String>,
}

struct Connection {
    client: Arc<Client>,
    home: ServerHome,
    resumed: Option<IssuedToken>,
    keeps_session: bool,
}

pub struct Session {
    pub global: Global,
    pub home: Home,
    pub may_stream: bool,
    runtime: Runtime,
    open: RefCell<Vec<(String, Connection)>>,
    trusted: RefCell<Vec<ServerHome>>,
}

pub struct Desk {
    pub ws: Workspace,
    pub remote: Option<Arc<Remote>>,
    pub who: Option<Who>,
    dry_run: bool,
}

pub struct Place {
    pub org: Option<String>,
    pub repo: Option<String>,
}

fn set(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

impl Who {
    fn identity(&self) -> Option<Identity> {
        match (&self.token, &self.key) {
            (Some(token), key) => Some(Identity::Token {
                token: token.clone(),
                key: key.clone(),
            }),
            (None, Some(key)) => Some(Identity::Account {
                name: self.name.clone(),
                key: Arc::clone(key),
            }),
            (None, None) => None,
        }
    }
}

impl Session {
    pub fn new(global: Global, may_stream: bool) -> Done<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|error| CliError::Failed(error.to_string()))?;
        Ok(Self {
            global,
            home: Home::find()?,
            may_stream,
            runtime,
            open: RefCell::new(Vec::new()),
            trusted: RefCell::new(Vec::new()),
        })
    }

    pub fn dir(&self) -> Done<PathBuf> {
        let dir = self.global.dir.clone().unwrap_or_else(|| PathBuf::from("."));
        dir.canonicalize().at(&dir)
    }

    pub fn for_real(&self, command: &str) -> Done<()> {
        if self.global.dry_run {
            return usage(format!("'{command}' can't be tried with --dry-run"));
        }
        Ok(())
    }

    pub fn in_background(&self, work: impl Future<Output = ()> + Send + 'static) {
        self.runtime.spawn(work);
    }

    pub fn wait<T>(&self, work: impl Future<Output = Result<T, ClientError>>) -> Done<T> {
        Ok(self.runtime.block_on(work)?)
    }

    fn workspace_config(&self) -> Option<WorkspaceConfig> {
        let root = Workspace::find_root(&self.dir().ok()?).ok()?;
        Workspace::read_config(&root).ok()
    }

    pub fn default_server(&self) -> Done<String> {
        if let Some(server) = &self.global.server {
            return Ok(server.clone());
        }
        if let Some(remote) = self.workspace_config().and_then(|config| config.remote) {
            return Ok(remote.server);
        }
        self.home.settings()?.server.ok_or(CliError::NoServer)
    }

    pub fn who(&self, server: &str) -> Done<Option<Who>> {
        if let Some(token) = set("OAK_TOKEN") {
            let key = match set("OAK_KEY_FILE") {
                Some(path) => {
                    let path = PathBuf::from(path);
                    let missing = || CliError::Failed(format!("{} is missing", path.display()));
                    Some(read_key(&path)?.ok_or_else(missing)?)
                }
                None => None,
            };
            return Ok(Some(Who {
                name: CapabilityToken::decode_unverified(&token)?.claims.actor,
                key,
                token: Some(token),
            }));
        }
        if let Some((token, key)) = self.home.agent(server)? {
            return Ok(Some(Who {
                name: CapabilityToken::decode_unverified(&token)?.claims.actor,
                key: Some(key),
                token: Some(token),
            }));
        }
        let home = self.home.server(server)?;
        let Some(account) = home.account()? else {
            return Ok(None);
        };
        Ok(home.key()?.map(|key| Who {
            name: account.name,
            key: Some(key),
            token: None,
        }))
    }

    pub fn client(&self, server: &str) -> Done<Arc<Client>> {
        let held = |open: &[(String, Connection)]| {
            open.iter().find(|(name, _)| name == server).map(|(_, held)| Arc::clone(&held.client))
        };
        if let Some(client) = held(&self.open.borrow()) {
            return Ok(client);
        }
        let home = self.home.server(server)?;
        let who = self.who(server)?;
        let keeps_session = who.as_ref().is_some_and(|who| who.token.is_none());
        let identity = who.and_then(|who| who.identity()).unwrap_or(Identity::Nobody);
        let mut client = self.connect(server, &home, identity)?;
        if let Some(cache) = set("OAK_CACHE").or(self.home.settings()?.cache) {
            let roots = if cache.starts_with(SOCKET) {
                TrustedRoots::System
            } else {
                self.home.server(&cache)?.roots()?
            };
            client = client.through_cache(&cache, &roots)?;
        }
        let resumed = if keeps_session { home.session() } else { None };
        client.resume_session(resumed.clone());
        let client = Arc::new(client);
        self.open.borrow_mut().push((
            server.to_string(),
            Connection {
                client: Arc::clone(&client),
                home,
                resumed,
                keeps_session,
            },
        ));
        Ok(client)
    }

    pub fn connect(&self, server: &str, home: &ServerHome, identity: Identity) -> Done<Client> {
        let transport = match set("OAK_TRANSPORT").as_deref() {
            None | Some("h2") => Transport::Http2,
            Some("h3") => Transport::Http3,
            Some(other) => return usage(format!("OAK_TRANSPORT is h2 or h3, not '{other}'")),
        };
        let roots = match &self.global.trust {
            Some(certificate) => {
                self.trusted.borrow_mut().push(home.clone());
                TrustedRoots::from_pem(&std::fs::read(certificate).at(certificate)?)?
            }
            None => home.roots()?,
        };
        let _inside = self.runtime.enter();
        Ok(Client::new(server, &roots, transport, identity)?)
    }

    pub fn keep_trust(&self) -> Done<()> {
        if let Some(certificate) = &self.global.trust {
            for home in self.trusted.borrow_mut().drain(..) {
                home.trust(certificate)?;
            }
        }
        Ok(())
    }

    pub fn signed_in(&self, server: &str) -> Done<Arc<Client>> {
        match self.who(server)? {
            Some(_) => self.client(server),
            None => Err(CliError::NotSignedIn(server.to_string())),
        }
    }

    pub fn run(global: Global, may_stream: bool, work: impl FnOnce(&Self) -> Done<Report>) -> Done<Report> {
        let session = Self::new(global, may_stream)?;
        let done = work(&session);
        let saved = session.save_sessions();
        let mut report = done?;
        for problem in [saved, session.keep_trust()].into_iter().filter_map(Result::err) {
            report.warnings.push(format!("this worked, but what to remember for next time was not saved: {problem}"));
        }
        Ok(report)
    }

    fn save_sessions(&self) -> Done<()> {
        for (_, held) in self.open.borrow().iter().filter(|(_, held)| held.keeps_session) {
            if let Some(session) = held.client.session()
                && held.resumed.as_ref() != Some(&session)
                && held.home.account()?.is_some()
            {
                held.home.save_session(&session)?;
            }
        }
        Ok(())
    }

    pub fn sign_in_as(&self, server: &str, name: &str) -> Done<()> {
        self.home.server(server)?.save_account(&Account {
            server: server.to_string(),
            name: name.to_string(),
        })?;
        let mut settings = self.home.settings()?;
        if settings.server.is_none() || settings.name.is_none() {
            settings.server.get_or_insert_with(|| server.to_string());
            settings.name.get_or_insert_with(|| name.to_string());
            self.home.save_settings(&settings)?;
        }
        Ok(())
    }

    pub fn own_name(&self) -> Done<String> {
        if let Ok(server) = self.default_server()
            && let Some(who) = self.who(&server)?
        {
            return Ok(who.name);
        }
        let named = self.home.settings()?.name.or_else(|| set("USER"));
        named.ok_or_else(|| CliError::Usage("say who you are with --author".to_string()))
    }

    pub fn remote(&self, server: &str, org: &str, repo: &str) -> Done<Arc<Remote>> {
        let client = self.client(server)?;
        Ok(Arc::new(Remote::new(client, self.runtime.handle().clone(), org, repo)))
    }

    pub fn place(&self) -> Done<Place> {
        if let Some(name) = &self.global.repo {
            return match name.split_once('/') {
                Some((org, repo)) => Ok(Place {
                    org: Some(org.to_string()),
                    repo: Some(repo.to_string()),
                }),
                None => usage(format!("--repo takes <org>/<repo>, not '{name}'")),
            };
        }
        if let Some(remote) = self.workspace_config().and_then(|config| config.remote) {
            return Ok(Place {
                org: Some(remote.org),
                repo: Some(remote.repo),
            });
        }
        let who = match self.default_server() {
            Ok(server) => self.who(&server)?,
            Err(_) => None,
        };
        Ok(Place {
            org: who.map(|who| who.name).filter(|name| !name.contains(['/', ':'])),
            repo: None,
        })
    }

    pub fn repo_place(&self) -> Done<(String, String)> {
        match self.place()? {
            Place {
                org: Some(org),
                repo: Some(repo),
            } => Ok((org, repo)),
            _ => usage("say which repository with --repo <org>/<repo>"),
        }
    }

    pub fn desk(&self) -> Done<Desk> {
        let (mut ws, remote) = Workspace::discover(self.dir()?, |address| {
            self.remote(&address.server, &address.org, &address.repo)
        })?;
        for path in ws.preserved_edits() {
            crate::output::tell(&format!("kept your edit of {path} while finishing an interrupted command"));
        }
        let who = match &ws.config().remote {
            Some(address) => self.who(&address.server)?,
            None => match self.default_server() {
                Ok(server) => self.who(&server)?,
                Err(_) => None,
            },
        };
        if let Some(who) = &who
            && who.name != ws.config().author
            && !self.global.dry_run
        {
            ws.update_config(WorkspaceConfig {
                author: who.name.clone(),
                ..ws.config().clone()
            })?;
        }
        Ok(Desk {
            ws,
            remote,
            who,
            dry_run: self.global.dry_run,
        })
    }

    pub fn repo_path(&self, root: &Path, given: &str) -> Done<Option<RepoPath>> {
        let mut full = self.dir()?;
        for part in Path::new(given).components() {
            match part {
                Component::ParentDir => drop(full.pop()),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => full = PathBuf::from("/"),
                Component::Normal(name) => full.push(name),
            }
        }
        let inside = full
            .strip_prefix(root)
            .map_err(|_| CliError::Usage(format!("{given} is outside {}", root.display())))?;
        if inside.as_os_str().is_empty() {
            return Ok(None);
        }
        let text = inside
            .to_str()
            .ok_or_else(|| CliError::Usage(format!("{given} is not valid UTF-8")))?;
        Ok(Some(RepoPath::new(text)?))
    }

    pub fn repo_paths(&self, root: &Path, given: &[String]) -> Done<Vec<RepoPath>> {
        let paths: Vec<Option<RepoPath>> =
            given.iter().map(|one| self.repo_path(root, one)).collect::<Done<_>>()?;
        Ok(paths.into_iter().collect::<Option<Vec<_>>>().unwrap_or_default())
    }
}

impl Desk {
    pub fn split(&mut self) -> (&mut Workspace, Act<'_>) {
        (&mut self.ws, act_as(self.who.as_ref(), self.dry_run))
    }

    pub fn connected(&self) -> Done<Arc<Remote>> {
        self.remote.clone().ok_or(CliError::Workspace(WorkspaceError::NotConnected))
    }

    pub fn find(&self, revision: &str) -> Done<String> {
        let error = match self.ws.resolve_revision(revision) {
            Ok(_) => return Ok(revision.to_string()),
            Err(error @ WorkspaceError::RevisionNotFound(_)) => error,
            Err(error) => return Err(error.into()),
        };
        let (base, steps) = match revision.split_once('~') {
            Some((base, steps)) => (base, format!("~{steps}")),
            None => (revision, String::new()),
        };
        let Some(remote) = self.remote.as_ref().filter(|_| !base.is_empty()) else {
            return Err(error.into());
        };
        let on_server = base.strip_prefix("remote/").unwrap_or(base);
        match self.ws.find_remotely(remote, on_server, act_as(self.who.as_ref(), self.dry_run))? {
            Some(id) => Ok(format!("{id}{steps}")),
            None => Err(error.into()),
        }
    }

    pub fn find_id(&self, revision: &str) -> Done<ObjectId> {
        Ok(self.ws.resolve_revision(&self.find(revision)?)?)
    }
}

fn signer_of(who: Option<&Who>) -> Option<Signer<'_>> {
    let who = who?;
    Some(Signer {
        key: who.key.as_deref()?,
        author: Some(&who.name),
    })
}

fn act_as(who: Option<&Who>, dry_run: bool) -> Act<'_> {
    Act {
        signer: signer_of(who),
        timestamp_ns: now_ns(),
        dry_run,
    }
}
