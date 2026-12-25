use crate::ClientError;
use bytes::{Buf, Bytes};
use h3::client::{RequestStream, SendRequest as SendH3};
use h3_quinn::{BidiStream, OpenStreams};
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody};
use http_body_util::combinators::BoxBody;
use hyper::body::Frame;
use hyper::body::Incoming;
use hyper::client::conn::http2::{SendRequest as SendH2, self};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use oaktree_crypto::{TrustedRoots, client_config, quic_client_config};
use oaktree_dial::first_to_answer;
use quinn::Endpoint;
use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

const TIME_TO_CONNECT: Duration = Duration::from_secs(10);
const TIME_TO_ANSWER: Duration = Duration::from_secs(120);
const PING_EVERY: Duration = Duration::from_secs(20);
const LARGEST_HEADERS: u32 = 128 * 1024;
const WINDOW: u32 = 8 << 20;
const FILE_PART: usize = 1 << 20;
const SLOWEST_BYTES_PER_SECOND: u64 = 64 << 10;

type OutgoingBody = BoxBody<Bytes, io::Error>;

#[derive(Debug, Clone)]
pub enum Payload {
    Held(Bytes),
    File(PathBuf),
}

async fn read_part(file: &mut File) -> io::Result<Bytes> {
    let mut part = Vec::with_capacity(FILE_PART);
    file.take(FILE_PART as u64).read_to_end(&mut part).await?;
    Ok(part.into())
}

impl Payload {
    async fn open(path: &PathBuf) -> Result<(File, u64), ClientError> {
        let bad = |e: io::Error| ClientError::BadInput(format!("{}: {e}", path.display()));
        let file = File::open(path).await.map_err(bad)?;
        let size = file.metadata().await.map_err(bad)?.len();
        Ok((file, size))
    }

    async fn into_body(self) -> Result<(OutgoingBody, Duration), ClientError> {
        match self {
            Self::Held(bytes) => {
                let time = time_to_send(bytes.len() as u64);
                Ok((Full::new(bytes).map_err(|never| match never {}).boxed(), time))
            }
            Self::File(path) => {
                let (file, size) = Self::open(&path).await?;
                let parts = futures_util::stream::try_unfold(file, |mut file| async move {
                    let part = read_part(&mut file).await?;
                    Ok((!part.is_empty()).then(|| (Frame::data(part), file)))
                });
                Ok((BodyExt::boxed(StreamBody::new(parts)), time_to_send(size)))
            }
        }
    }
}

fn time_to_send(bytes: u64) -> Duration {
    TIME_TO_ANSWER + Duration::from_secs(bytes / SLOWEST_BYTES_PER_SECOND)
}

pub enum Link {
    Http2 {
        tls: Arc<ClientConfig>,
        held: Reusable,
    },
    Http3 {
        endpoint: Endpoint,
        held: Mutex<Option<SendH3<OpenStreams, Bytes>>>,
    },
    Socket {
        path: PathBuf,
        held: Reusable,
    },
}

type Reusable = Mutex<Option<SendH2<OutgoingBody>>>;

async fn send_h2(
    held: &Reusable,
    fresh: impl Future<Output = Result<SendH2<OutgoingBody>, ClientError>>,
    place: &str,
    request: Request<Payload>,
) -> Result<Reply, ClientError> {
    let mut sender = {
        let mut held = held.lock().await;
        match held.as_ref().filter(|sender| !sender.is_closed()) {
            Some(sender) => sender.clone(),
            None => {
                let fresh = timeout(TIME_TO_CONNECT, fresh)
                    .await
                    .map_err(|_| lost(format!("{place} did not answer")))??;
                held.insert(fresh).clone()
            }
        }
    };
    let (head, body) = request.into_parts();
    let (body, time) = body.into_body().await?;
    sender.ready().await.map_err(lost)?;
    let answer = timeout(time, sender.send_request(Request::from_parts(head, body)))
        .await
        .map_err(|_| lost("the server took too long to answer"))?
        .map_err(lost)?;
    Ok(reply(answer.map(ReplyBody::Http2)))
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    body: ReplyBody,
}

enum ReplyBody {
    Http2(Incoming),
    Http3(Box<RequestStream<BidiStream<Bytes>, Bytes>>),
}

fn lost(error: impl std::fmt::Display) -> ClientError {
    ClientError::Unreachable(error.to_string())
}

impl Reply {
    pub async fn next(&mut self) -> Result<Option<Bytes>, ClientError> {
        match &mut self.body {
            ReplyBody::Http2(body) => loop {
                match body.frame().await.transpose().map_err(lost)? {
                    None => return Ok(None),
                    Some(frame) => {
                        if let Ok(data) = frame.into_data()
                            && !data.is_empty()
                        {
                            return Ok(Some(data));
                        }
                    }
                }
            },
            ReplyBody::Http3(stream) => Ok(stream
                .recv_data()
                .await
                .map_err(lost)?
                .map(|mut data| data.copy_to_bytes(data.remaining()))),
        }
    }

    pub async fn read(mut self, limit: usize) -> Result<Vec<u8>, ClientError> {
        let mut all = Vec::new();
        while let Some(part) = self.next().await? {
            if all.len() + part.len() > limit {
                return Err(ClientError::Unexpected(format!("the answer is over {limit} bytes")));
            }
            all.extend_from_slice(&part);
        }
        Ok(all)
    }
}

impl Link {
    pub fn http2(roots: &TrustedRoots) -> Result<Self, ClientError> {
        Ok(Self::Http2 {
            tls: client_config(roots, &[b"h2"])?,
            held: Mutex::new(None),
        })
    }

    pub fn http3(roots: &TrustedRoots) -> Result<Self, ClientError> {
        let any = SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0));
        let mut endpoint = Endpoint::client(any)
            .or_else(|_| Endpoint::client(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))))
            .map_err(lost)?;
        endpoint.set_default_client_config(quic_client_config(roots)?);
        Ok(Self::Http3 {
            endpoint,
            held: Mutex::new(None),
        })
    }

    pub fn socket(path: PathBuf) -> Self {
        Self::Socket {
            path,
            held: Mutex::new(None),
        }
    }

    pub async fn send(
        &self,
        host: &str,
        port: u16,
        request: Request<Payload>,
    ) -> Result<Reply, ClientError> {
        match self {
            Self::Http2 { tls, held } => {
                let place = format!("{host}:{port}");
                send_h2(held, connect_h2(tls, host, port), &place, request).await
            }
            Self::Socket { path, held } => {
                let place = path.display().to_string();
                let fresh = async {
                    let stream = UnixStream::connect(path)
                        .await
                        .map_err(|e| lost(format!("{place}: {e}")))?;
                    start_h2(stream).await
                };
                send_h2(held, fresh, &place, request).await
            }
            Self::Http3 { endpoint, held } => {
                let (head, body) = request.into_parts();
                let mut sender = {
                    let mut held = held.lock().await;
                    match held.as_ref() {
                        Some(sender) => sender.clone(),
                        None => {
                            let fresh = timeout(TIME_TO_CONNECT, connect_h3(endpoint, host, port))
                                .await
                                .map_err(|_| lost(format!("{host}:{port} did not answer")))??;
                            held.insert(fresh).clone()
                        }
                    }
                };
                let sent = send_h3(&mut sender, Request::from_parts(head, ()), body).await;
                if sent.is_err() {
                    held.lock().await.take();
                }
                sent
            }
        }
    }
}

fn reply(answer: Response<ReplyBody>) -> Reply {
    let (head, body) = answer.into_parts();
    Reply {
        status: head.status,
        headers: head.headers,
        body,
    }
}

async fn reach<T, F>(
    host: &str,
    port: u16,
    dial: impl Fn(SocketAddr) -> F,
) -> Result<T, ClientError>
where
    F: Future<Output = Result<T, ClientError>>,
{
    let found = tokio::net::lookup_host((host.trim_matches(['[', ']']), port))
        .await
        .map_err(|e| lost(format!("{host}: {e}")))?;
    first_to_answer(found.collect(), dial)
        .await
        .map_err(|error| error.unwrap_or_else(|| lost(format!("{host} has no address"))))
}

async fn connect_h2(
    tls: &Arc<ClientConfig>,
    host: &str,
    port: u16,
) -> Result<SendH2<OutgoingBody>, ClientError> {
    let tcp = reach(host, port, |address| async move {
        TcpStream::connect(address).await.map_err(|e| lost(format!("{host}:{port}: {e}")))
    })
    .await?;
    tcp.set_nodelay(true).map_err(lost)?;
    let name = ServerName::try_from(host.trim_matches(['[', ']']).to_string()).map_err(lost)?;
    let tls = TlsConnector::from(Arc::clone(tls))
        .connect(name, tcp)
        .await
        .map_err(|e| lost(format!("{host}: {e}")))?;
    start_h2(tls).await
}

async fn start_h2<S>(stream: S) -> Result<SendH2<OutgoingBody>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, connection) = http2::Builder::new(TokioExecutor::new())
        .timer(TokioTimer::new())
        .initial_stream_window_size(WINDOW)
        .initial_connection_window_size(WINDOW * 4)
        .max_header_list_size(LARGEST_HEADERS)
        .keep_alive_interval(PING_EVERY)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(lost)?;
    tokio::spawn(connection);
    Ok(sender)
}

async fn connect_h3(
    endpoint: &Endpoint,
    host: &str,
    port: u16,
) -> Result<SendH3<OpenStreams, Bytes>, ClientError> {
    let bare = host.trim_matches(['[', ']']);
    let connection = reach(host, port, |address| async move {
        endpoint.connect(address, bare).map_err(lost)?.await.map_err(lost)
    })
    .await?;
    let (mut driver, sender) = h3::client::builder()
        .max_field_section_size(u64::from(LARGEST_HEADERS))
        .build(h3_quinn::Connection::new(connection))
        .await
        .map_err(lost)?;
    tokio::spawn(async move {
        std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });
    Ok(sender)
}

async fn send_h3(
    sender: &mut SendH3<OpenStreams, Bytes>,
    head: Request<()>,
    body: Payload,
) -> Result<Reply, ClientError> {
    let mut stream = sender.send_request(head).await.map_err(lost)?;
    let mut refused_early = None;
    match body {
        Payload::Held(bytes) if bytes.is_empty() => {}
        Payload::Held(bytes) => refused_early = stream.send_data(bytes).await.err(),
        Payload::File(path) => {
            let (mut file, _) = Payload::open(&path).await?;
            while refused_early.is_none() {
                let part = read_part(&mut file)
                    .await
                    .map_err(|e| ClientError::BadInput(format!("{}: {e}", path.display())))?;
                if part.is_empty() {
                    break;
                }
                refused_early = stream.send_data(part).await.err();
            }
        }
    }
    if refused_early.is_none() {
        refused_early = stream.finish().await.err();
    }
    match timeout(TIME_TO_ANSWER, stream.recv_response()).await {
        Ok(Ok(answer)) => Ok(reply(answer.map(|()| ReplyBody::Http3(Box::new(stream))))),
        Ok(Err(error)) => Err(lost(refused_early.unwrap_or(error))),
        Err(_) => Err(lost("the server took too long to answer")),
    }
}
