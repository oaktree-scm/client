mod link;
mod outside;
pub mod remote;


use bytes::Bytes;
use http::{HeaderMap, Method, Request, StatusCode, header};
use link::Link;
use oaktree_api::accounts::KeyProof;
use oaktree_api::identity::random_id;
use oaktree_api::operation::Spec;
use oaktree_api::proof::{DpopProof, ProofKey, ProofKeyRequest};
use oaktree_api::registry;
use oaktree_api::runners::RUNNER_SIGN_IN;
use oaktree_api::tokens::{IssuedToken, TokenClaims};
use oaktree_crypto::{HybridKemKeypair, HybridKeypair, ObjectId, SealedEnvelope, TrustedRoots};
use oaktree_protocol::{
    DRY_RUN, ErrorBody, Failure, FetchRequest, IDEMPOTENCY_KEY, PACK_TYPE, PROOF, PackReader,
    begin_pack, end_pack, write_frame,
};
use oaktree_storage::RawCasWireFrame;
use serde::{Deserialize, Serialize};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;
pub use link::{Payload, Reply};
pub use outside::outside_addresses;

const MOST_TRIES: u32 = 5;
const KEPT_AT_ONCE: usize = 8 << 20;
const LONGEST_WAIT: Duration = Duration::from_secs(10);
const LARGEST_ANSWER: usize = 64 << 20;
const RENEW_BEFORE_NS: i64 = 60_000_000_000;
const SIGNED_BEFORE_ASKING: u32 = 2;
const PROOF_KEYS: &str = "/v1/tokens/proof-key";
const UPLOAD_BATCH: usize = 16 << 20;
pub const SOCKET: &str = "unix:";

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("could not reach the server: {0}")]
    Unreachable(String),
    #[error("{}", .1.message)]
    Refused(StatusCode, Failure),
    #[error("unexpected answer from the server: {0}")]
    Unexpected(String),
    #[error("{0}")]
    BadInput(String),
    #[error(transparent)]
    Crypto(#[from] oaktree_crypto::CryptoError),
    #[error(transparent)]
    Api(#[from] oaktree_api::ApiError),
    #[error(transparent)]
    Storage(#[from] oaktree_storage::StorageError),
    #[error(transparent)]
    Protocol(#[from] oaktree_protocol::ProtocolError),
    #[error("could not read JSON: {0}")]
    Json(#[from] serde_json::Error),
}

impl ClientError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Refused(status, _) => Some(status.as_u16()),
            _ => None,
        }
    }

    fn is_about_the_way(&self) -> bool {
        match self {
            Self::Unreachable(_) | Self::Unexpected(_) | Self::Protocol(_) => true,
            Self::Refused(status, _) => status.is_server_error(),
            _ => false,
        }
    }

    fn worth_retrying(&self) -> bool {
        match self {
            Self::Unreachable(_) => true,
            Self::Refused(status, _) => {
                *status == StatusCode::TOO_MANY_REQUESTS
                    || *status == StatusCode::SERVICE_UNAVAILABLE
            }
            _ => false,
        }
    }

    fn wait(&self, attempt: u32) -> Duration {
        let asked = match self {
            Self::Refused(_, failure) => failure.retry_after_ms.map(Duration::from_millis),
            _ => None,
        };
        let longer = Duration::from_millis(100 << attempt.min(10));
        match asked {
            Some(asked) if attempt == 0 => asked,
            Some(asked) => asked.max(longer),
            None => longer,
        }
        .min(LONGEST_WAIT)
    }
}

pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .unwrap_or(0)
}

pub fn time_text(ns: i64) -> String {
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

#[derive(Clone)]
pub enum Identity {
    Nobody,
    Token {
        token: String,
        key: Option<Arc<HybridKeypair>>,
    },
    Account {
        name: String,
        key: Arc<HybridKeypair>,
    },
    Runner {
        id: String,
        key: Arc<HybridKeypair>,
    },
}

impl Identity {
    fn key(&self) -> Option<&Arc<HybridKeypair>> {
        match self {
            Self::Nobody => None,
            Self::Token { key, .. } => key.as_ref(),
            Self::Account { key, .. } | Self::Runner { key, .. } => Some(key),
        }
    }

    fn signs_in(&self) -> bool {
        matches!(self, Self::Account { .. } | Self::Runner { .. })
    }

    fn sign_in(&self) -> Result<Option<(&'static str, KeyProof)>, ClientError> {
        Ok(match self {
            Self::Nobody | Self::Token { .. } => None,
            Self::Account { name, key } => {
                Some(("/v1/sessions", KeyProof::sign_in(name, key, now_ns())?))
            }
            Self::Runner { id, key } => {
                Some(("/v1/runner/sessions", KeyProof::sign(RUNNER_SIGN_IN, id, key, now_ns())?))
            }
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transport {
    #[default]
    Http2,
    Http3,
}

struct Route {
    base: Url,
    host: String,
    port: u16,
    link: Link,
}

struct Shortcut {
    route: Route,
    broken: AtomicBool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldSession {
    #[serde(flatten)]
    pub issued: IssuedToken,
    #[serde(default)]
    pub proof_key: Option<ProofKey>,
}

#[derive(Default)]
struct Proving {
    token: String,
    signed: u32,
    asked: bool,
    refused: bool,
    key: Option<ProofKey>,
}

impl Proving {
    fn with(&mut self, token: &str) -> &mut Self {
        if self.token != token {
            *self = Self {
                token: token.to_string(),
                ..Self::default()
            };
        }
        self
    }

    fn sign_from_now_on(&mut self) -> bool {
        if self.key.take().is_some() {
            self.refused = true;
            self.asked = true;
        }
        self.refused
    }
}

type Credentials = (String, Option<Arc<HybridKeypair>>);

pub struct Client {
    main: Route,
    cache: Option<Shortcut>,
    identity: Identity,
    session: Mutex<Option<IssuedToken>>,
    proving: Mutex<Proving>,
}

pub struct Call<'a> {
    pub method: Method,
    pub path: &'a str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Payload,
    pub signed_in: bool,
}

impl<'a> Call<'a> {
    pub fn get(path: &'a str) -> Self {
        Self {
            method: Method::GET,
            path,
            headers: Vec::new(),
            body: Payload::Held(Bytes::new()),
            signed_in: true,
        }
    }

    pub fn post(path: &'a str, kind: &str, body: impl Into<Bytes>) -> Self {
        Self {
            method: Method::POST,
            headers: vec![("content-type", kind.to_string())],
            body: Payload::Held(body.into()),
            ..Self::get(path)
        }
    }
}

impl Route {
    fn new(base: &str, link: Link) -> Result<Self, ClientError> {
        let bad = |reason: &str| ClientError::BadInput(format!("'{base}': {reason}"));
        let base = Url::parse(base).map_err(|e| bad(&e.to_string()))?;
        if base.scheme() != "https" {
            return Err(bad("the address must start with https://"));
        }
        let host = base.host_str().ok_or_else(|| bad("the address has no host"))?.to_string();
        Ok(Self {
            port: base.port_or_known_default().unwrap_or(443),
            host,
            base,
            link,
        })
    }

    fn address(&self) -> &str {
        self.base.as_str().trim_end_matches('/')
    }
}

impl Client {
    pub fn new(
        base: &str,
        roots: &TrustedRoots,
        transport: Transport,
        identity: Identity,
    ) -> Result<Self, ClientError> {
        let link = match transport {
            Transport::Http2 => Link::http2(roots)?,
            Transport::Http3 => Link::http3(roots)?,
        };
        Ok(Self {
            main: Route::new(base, link)?,
            cache: None,
            identity,
            session: Mutex::new(None),
            proving: Mutex::default(),
        })
    }

    pub fn through_cache(mut self, address: &str, roots: &TrustedRoots) -> Result<Self, ClientError> {
        let route = match address.strip_prefix(SOCKET) {
            Some(path) => Route::new("https://localhost", Link::socket(path.into()))?,
            None => Route::new(address, Link::http2(roots)?)?,
        };
        self.cache = Some(Shortcut {
            route,
            broken: AtomicBool::new(false),
        });
        Ok(self)
    }

    pub fn address(&self) -> &str {
        self.main.address()
    }

    fn issued(&self) -> Option<IssuedToken> {
        self.session.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn proving(&self) -> MutexGuard<'_, Proving> {
        self.proving.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn session(&self) -> Option<HeldSession> {
        let issued = self.issued()?;
        let proof_key = self.proving().with(&issued.token).key.clone();
        Some(HeldSession { issued, proof_key })
    }

    fn is_ours(&self, issued: &IssuedToken) -> bool {
        let ours = self.identity.key().map(|key| key.public_key().key_id);
        TokenClaims::read(&issued.token)
            .is_ok_and(|claims| claims.bound_key_id == ours)
    }

    pub fn resume_session(&self, session: Option<HeldSession>) {
        let session = session.filter(|held| self.is_ours(&held.issued));
        let (issued, key) = match session {
            Some(held) => (Some(held.issued), held.proof_key),
            None => (None, None),
        };
        *self.proving() = Proving {
            token: issued.as_ref().map(|issued| issued.token.clone()).unwrap_or_default(),
            key,
            ..Proving::default()
        };
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = issued;
    }

    fn prove(
        &self,
        key: &HybridKeypair,
        call: &Call<'_>,
        token: &str,
    ) -> Result<String, ClientError> {
        let quick = {
            let mut proving = self.proving();
            let proving = proving.with(token);
            if proving.key.is_none() {
                proving.signed = proving.signed.saturating_add(1);
            }
            proving.key.clone()
        };
        let method = call.method.as_str();
        Ok(match quick {
            Some(quick) => quick.prove(method, call.path, token, now_ns())?,
            None => DpopProof::create(key, method, call.path, token, now_ns())?.encode_header()?,
        })
    }

    async fn prove_quickly_from_now_on(&self, credentials: &Credentials) {
        let (token, Some(key)) = credentials else {
            return;
        };
        {
            let mut proving = self.proving();
            let proving = proving.with(token);
            if proving.asked || proving.key.is_some() || proving.signed < SIGNED_BEFORE_ASKING {
                return;
            }
            proving.asked = true;
        }
        let answer = self.ask_for_proof_key(credentials, key).await;
        let mut proving = self.proving();
        if proving.token != *token {
            return;
        }
        match answer {
            Ok(quick) => proving.key = Some(quick),
            Err(error) => {
                proving.signed = 0;
                proving.asked = !error.worth_retrying();
            }
        }
    }

    async fn ask_for_proof_key(
        &self,
        credentials: &Credentials,
        key: &HybridKeypair,
    ) -> Result<ProofKey, ClientError> {
        let ours = HybridKemKeypair::generate()?;
        let request = ProofKeyRequest::sign(key, &credentials.0, ours.public_key())?;
        let call = Call::post(PROOF_KEYS, "application/json", serde_json::to_vec(&request)?);
        let answer = self.try_once(&self.main, &call, Some(credentials)).await?;
        let sealed: SealedEnvelope = read_json(answer).await?;
        Ok(ProofKey::open(&credentials.0, &ours, &sealed)?)
    }

    async fn credentials(
        &self,
        renew: bool,
    ) -> Result<Option<Credentials>, ClientError> {
        if let Identity::Token { token, key } = &self.identity {
            return Ok(Some((token.clone(), key.clone())));
        }
        let key = self.identity.key().cloned();
        let fresh = |held: &IssuedToken| held.expires_at_ns > now_ns() + RENEW_BEFORE_NS;
        if !renew && let Some(held) = self.issued().filter(fresh) {
            return Ok(Some((held.token, key)));
        }
        let Some((path, proof)) = self.identity.sign_in()? else {
            return Ok(None);
        };
        let body = serde_json::to_vec(&json!({ "proof": proof }))?;
        let call = Call {
            signed_in: false,
            ..Call::post(path, "application/json", body)
        };
        let answer = self.try_once(&self.main, &call, None).await?;
        let issued: IssuedToken = read_json(answer).await?;
        let token = issued.token.clone();
        self.resume_session(Some(HeldSession { issued, proof_key: None }));
        Ok(Some((token, key)))
    }

    pub async fn send_as_is(&self, call: &Call<'_>) -> Result<Reply, ClientError> {
        self.try_once(&self.main, call, None).await
    }

    async fn try_once(
        &self,
        route: &Route,
        call: &Call<'_>,
        credentials: Option<&Credentials>,
    ) -> Result<Reply, ClientError> {
        let address = format!("{}{}", route.address(), call.path);
        let mut request = Request::builder().method(call.method.clone()).uri(address);
        for (name, value) in &call.headers {
            request = request.header(*name, value);
        }
        if let Some((token, key)) = credentials {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            if let Some(key) = key {
                request = request.header(PROOF, self.prove(key, call, token)?);
            }
        }
        let request = request
            .body(call.body.clone())
            .map_err(|e| ClientError::BadInput(e.to_string()))?;
        let answer = route.link.send(&route.host, route.port, request).await?;
        if answer.status.is_success() {
            Ok(answer)
        } else {
            Err(refusal(answer).await)
        }
    }

    pub async fn send(&self, call: Call<'_>) -> Result<Reply, ClientError> {
        self.send_along(&self.main, call, MOST_TRIES).await
    }

    async fn send_along(
        &self,
        route: &Route,
        call: Call<'_>,
        tries: u32,
    ) -> Result<Reply, ClientError> {
        let mut attempt = 0;
        let mut renewed = false;
        loop {
            let tried = async {
                let credentials = if call.signed_in {
                    self.credentials(renewed).await?
                } else {
                    None
                };
                if let Some(credentials) = &credentials {
                    self.prove_quickly_from_now_on(credentials).await;
                }
                self.try_once(route, &call, credentials.as_ref()).await
            }
            .await;
            match tried {
                Err(ClientError::Refused(StatusCode::UNAUTHORIZED, _))
                    if !renewed
                        && call.signed_in
                        && (self.identity.signs_in() || self.proving().sign_from_now_on()) =>
                {
                    renewed = true;
                }
                Err(error) if error.worth_retrying() && attempt + 1 < tries => {
                    tokio::time::sleep(error.wait(attempt)).await;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    pub async fn call(
        &self,
        name: &str,
        input: Value,
        options: &Options,
    ) -> Result<Value, ClientError> {
        let entry = registry::find(name)
            .ok_or_else(|| ClientError::BadInput(format!("there is no operation '{name}'")))?;
        let Value::Object(input) = input else {
            return Err(ClientError::BadInput("the input must be a JSON object".to_string()));
        };
        self.call_spec(&entry.spec, entry.permission.is_some(), input, options).await
    }

    async fn call_spec(
        &self,
        spec: &Spec,
        signed_in: bool,
        mut input: Map<String, Value>,
        options: &Options,
    ) -> Result<Value, ClientError> {
        let path = spec.address(&mut input)?;
        let mut call = Call {
            method: Method::from_bytes(spec.method.as_str().as_bytes())
                .map_err(|e| ClientError::BadInput(e.to_string()))?,
            signed_in,
            ..Call::get(&path)
        };
        if !spec.reads() {
            call.body = Payload::Held(serde_json::to_vec(&input)?.into());
            call.headers.push(("content-type", "application/json".to_string()));
            call.headers.push((IDEMPOTENCY_KEY, random_id()?));
        }
        if options.dry_run {
            call.headers.push((DRY_RUN, "true".to_string()));
        }
        read_json(self.send(call).await?).await
    }

    pub async fn ask<T: DeserializeOwned>(&self, name: &str, input: Value) -> Result<T, ClientError> {
        let answer = self.call(name, input, &Options::default()).await?;
        Ok(serde_json::from_value(answer)?)
    }

    pub async fn missing_objects(
        &self,
        org: &str,
        repo: &str,
        ids: &[ObjectId],
    ) -> Result<Vec<ObjectId>, ClientError> {
        let path = format!("/v1/repos/{org}/{repo}/objects/missing");
        let mut missing = Vec::new();
        for part in ids.chunks(oaktree_protocol::LARGEST_FETCH) {
            let body = serde_json::to_vec(part)?;
            let answer = self.send(Call::post(&path, "application/json", body)).await?;
            missing.extend(read_json::<Vec<ObjectId>>(answer).await?);
        }
        Ok(missing)
    }

    pub async fn upload_objects(
        &self,
        org: &str,
        repo: &str,
        frames: impl IntoIterator<Item = Result<RawCasWireFrame, ClientError>>,
    ) -> Result<u64, ClientError> {
        let path = format!("/v1/repos/{org}/{repo}/objects");
        let mut pack = begin_pack();
        let mut count = 0;
        let mut total = 0;
        let mut frames = frames.into_iter().peekable();
        while let Some(frame) = frames.next() {
            write_frame(&mut pack, &frame?)?;
            count += 1;
            total += 1;
            if pack.len() >= UPLOAD_BATCH || frames.peek().is_none() {
                end_pack(&mut pack, count);
                let body = std::mem::replace(&mut pack, begin_pack());
                self.send(Call::post(&path, PACK_TYPE, body)).await?;
                count = 0;
            }
        }
        Ok(total)
    }

    pub async fn fetch_objects(
        &self,
        org: &str,
        repo: &str,
        request: &FetchRequest,
        mut keep: impl FnMut(Vec<RawCasWireFrame>) -> Result<(), ClientError>,
    ) -> Result<(), ClientError> {
        let path = format!("/v1/repos/{org}/{repo}/objects/fetch");
        let mut left = request.clone();
        let mut arrived = HashSet::new();
        loop {
            let cache = self.cache.as_ref().filter(|c| !c.broken.load(Ordering::Relaxed));
            let (route, tries) = match cache {
                Some(cache) => (&cache.route, 1),
                None => (&self.main, MOST_TRIES),
            };
            let body = Bytes::from(serde_json::to_vec(&left)?);
            let mut note = |frames: Vec<RawCasWireFrame>| {
                let ids: Vec<ObjectId> = frames.iter().map(|frame| frame.id).collect();
                keep(frames)?;
                arrived.extend(ids);
                Ok(())
            };
            let done = self.fetch_along(route, tries, &path, body, &mut note).await;
            let asked = left.objects.len();
            left.objects.retain(|object| !arrived.contains(&object.id));
            match (done, cache) {
                (Err(error), Some(cache)) if error.is_about_the_way() => {
                    cache.broken.store(true, Ordering::Relaxed);
                }
                (Err(error), None) if error.is_about_the_way() && left.objects.len() < asked => {}
                (done, _) => return done,
            }
            if left.objects.is_empty() {
                return Ok(());
            }
        }
    }

    async fn fetch_along(
        &self,
        route: &Route,
        tries: u32,
        path: &str,
        body: Bytes,
        keep: &mut impl FnMut(Vec<RawCasWireFrame>) -> Result<(), ClientError>,
    ) -> Result<(), ClientError> {
        let call = Call::post(path, "application/json", body);
        let mut answer = self.send_along(route, call, tries).await?;
        let mut reader = PackReader::default();
        let mut waiting = Vec::new();
        let mut size = 0;
        let ended = loop {
            let frames = match answer.next().await {
                Ok(Some(part)) => reader.push(&part),
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            };
            match frames {
                Ok(frames) => {
                    size += frames.iter().map(|frame| frame.payload.len()).sum::<usize>();
                    waiting.extend(frames);
                }
                Err(error) => break Err(error.into()),
            }
            if size >= KEPT_AT_ONCE {
                keep(std::mem::take(&mut waiting))?;
                size = 0;
            }
        };
        if !waiting.is_empty() {
            keep(waiting)?;
        }
        ended?;
        Ok(reader.finish()?)
    }
}

pub async fn read_json<T: DeserializeOwned>(answer: Reply) -> Result<T, ClientError> {
    Ok(serde_json::from_slice(&answer.read(LARGEST_ANSWER).await?)?)
}

async fn refusal(answer: Reply) -> ClientError {
    let status = answer.status;
    let retry_after = retry_after(&answer.headers);
    let body = answer.read(1 << 20).await.unwrap_or_default();
    let mut failure = match serde_json::from_slice::<ErrorBody>(&body) {
        Ok(body) => body.error,
        Err(_) => Failure {
            kind: "unknown".to_string(),
            message: format!("the server answered with status {status}"),
            retry_after_ms: None,
        },
    };
    failure.retry_after_ms = failure.retry_after_ms.or(retry_after);
    ClientError::Refused(status, failure)
}

fn retry_after(headers: &HeaderMap) -> Option<u64> {
    let seconds: u64 = headers.get(header::RETRY_AFTER)?.to_str().ok()?.parse().ok()?;
    Some(seconds.saturating_mul(1000))
}
