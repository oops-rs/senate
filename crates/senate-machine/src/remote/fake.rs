//! A stand-in paired machine for a client's tests (`fake-proofs` only):
//! a protocol v6 listener on loopback (or a v5 one, as an older machine)
//! that admits the app's requests as the real one does
//! ([`super::app::admit`]) and serves them from a local daemon socket, a
//! fake daemon's. Its keys are made for the test; the returned
//! [`Credentials`] are the paired device's.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Context;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustls::DistinguishedName;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::{
    APP, Call, Credentials, Envelope, MAX_APP_REQUEST, Pipe, Reply, SESSION, SILENCE_LIMIT, Scopes,
    app, read_message, send, session, tls,
};
use crate::ipc::{self, Request};

/// How the stand-in machine behaves.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// It speaks protocol v6 (sessions, stream keepalives); else it is a
    /// v5 machine, which closes a v6 call unanswered.
    pub v6: bool,
    /// How long it stays quiet on a session or v6 stream before a
    /// keepalive.
    pub keepalive: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            v6: true,
            keepalive: super::KEEPALIVE,
        }
    }
}

/// A running stand-in machine, and what it was asked.
pub struct Stand {
    task: tokio::task::JoinHandle<()>,
    counts: Arc<Counts>,
    sever: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct Counts {
    connections: AtomicUsize,
    sessions: AtomicUsize,
    single_calls: AtomicUsize,
    session_calls: AtomicUsize,
}

impl Stand {
    /// Connections it accepted, of every kind.
    pub fn connections(&self) -> usize {
        self.counts.connections.load(Ordering::SeqCst)
    }

    /// Sessions it served.
    pub fn sessions(&self) -> usize {
        self.counts.sessions.load(Ordering::SeqCst)
    }

    /// Single `app_call`s it served.
    pub fn single_calls(&self) -> usize {
        self.counts.single_calls.load(Ordering::SeqCst)
    }

    /// Requests it served on sessions.
    pub fn session_calls(&self) -> usize {
        self.counts.session_calls.load(Ordering::SeqCst)
    }

    pub fn abort(&self) {
        self.task.abort();
    }

    /// Drop every open connection at once, as a network change would;
    /// it goes on accepting new ones.
    pub fn sever(&self) {
        self.sever.send_modify(|generation| *generation += 1);
    }
}

impl Drop for Stand {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Serve as a paired machine whose daemon is `socket`, for a device with
/// `scopes`, until the handle is aborted.
pub async fn listen(
    socket: PathBuf,
    scopes: Scopes,
) -> anyhow::Result<(Credentials, tokio::task::JoinHandle<()>)> {
    let (credentials, stand) = listen_with(socket, scopes, Options::default()).await?;
    let task = tokio::spawn(async move {
        // Held until this task is aborted, which drops (and stops) it.
        let _stand = stand;
        std::future::pending::<()>().await;
    });
    Ok((credentials, task))
}

/// [`listen`], behaving as `options` say, with what it was asked.
pub async fn listen_with(
    socket: PathBuf,
    scopes: Scopes,
    options: Options,
) -> anyhow::Result<(Credentials, Stand)> {
    let host = rcgen::generate_simple_self_signed(vec![tls::HOST.into(), tls::PAIR.into()])?;
    let device = rcgen::generate_simple_self_signed(vec![tls::HOST.into()])?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let credentials = Credentials {
        at: listener.local_addr()?,
        host: URL_SAFE_NO_PAD.encode(host.cert.der()),
        cert: URL_SAFE_NO_PAD.encode(device.cert.der()),
        key: URL_SAFE_NO_PAD.encode(device.signing_key.serialize_der()),
    };
    let provider = tls::ring_provider();
    let algorithms = provider.signature_verification_algorithms;
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(Arc::new(Pinned {
                device: device.cert.der().to_vec(),
                algorithms,
            }))
            .with_single_cert(
                vec![host.cert.der().clone()],
                PrivateKeyDer::from(PrivatePkcs8KeyDer::from(host.signing_key.serialize_der())),
            )?,
    );
    let counts = Arc::new(Counts::default());
    let shared = counts.clone();
    let (sever, severed) = tokio::sync::watch::channel(0);
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((tcp, _)) = listener.accept().await {
            shared.connections.fetch_add(1, Ordering::SeqCst);
            let config = config.clone();
            let socket = socket.clone();
            let counts = shared.clone();
            let mut severed = severed.clone();
            severed.mark_unchanged();
            connections.spawn(async move {
                tokio::select! {
                    served = serve(tcp, config, socket, (scopes, options), &counts) => {
                        if let Err(error) = served {
                            tracing::debug!("fake remote connection: {error:#}");
                        }
                    }
                    _ = severed.changed() => {}
                }
            });
        }
    });
    Ok((
        credentials,
        Stand {
            task,
            counts,
            sever,
        },
    ))
}

async fn serve(
    tcp: tokio::net::TcpStream,
    config: Arc<rustls::ServerConfig>,
    socket: PathBuf,
    (scopes, options): (Scopes, Options),
    counts: &Counts,
) -> anyhow::Result<()> {
    let tls = tokio_rustls::TlsAcceptor::from(config).accept(tcp).await?;
    let mut wire = Pipe::new(tls);
    let envelope = read_message::<Envelope, _>(&mut wire, MAX_APP_REQUEST).await?;
    anyhow::ensure!(envelope.supported(), "unknown remote protocol version");
    // An older machine knows nothing after v5: it closes the connection.
    anyhow::ensure!(
        options.v6 || envelope.version <= APP,
        "unknown remote protocol version"
    );
    let keepalive = envelope.version >= SESSION;
    let stream = match envelope.call {
        Call::App {
            request,
            user_verified,
        } => {
            counts.single_calls.fetch_add(1, Ordering::SeqCst);
            let answer = match app::admit(&request, &scopes, user_verified) {
                Ok(_) => Reply::App {
                    reply: forward(&socket, &request).await?,
                },
                Err(refusal) => Reply::Refused {
                    message: refusal.message(),
                },
            };
            return send(&mut wire, &answer).await;
        }
        Call::AppSession {} => {
            if !(scopes.app_read || scopes.app_control || scopes.app_speaker) {
                let message = "device has no app grant".into();
                return send(&mut wire, &Reply::Refused { message }).await;
            }
            counts.sessions.fetch_add(1, Ordering::SeqCst);
            send(&mut wire, &Reply::Stream).await?;
            let (reader, writer) = tokio::io::split(wire);
            let socket = &socket;
            session::serve(
                reader,
                writer,
                (options.keepalive, SILENCE_LIMIT),
                |request, user_verified| async move {
                    counts.session_calls.fetch_add(1, Ordering::SeqCst);
                    match app::admit(&request, &scopes, user_verified) {
                        Ok(_) => forward(socket, &request)
                            .await
                            .map_err(|error| format!("{error:#}")),
                        Err(refusal) => Err(refusal.message()),
                    }
                },
            )
            .await;
            return Ok(());
        }
        Call::AppWatch {} => Request::Watch { app: true },
        Call::TimelineWatch { session_id, after } => Request::TimelineWatch { session_id, after },
        Call::ActivityWatch { committees, after } => Request::ActivityWatch { committees, after },
        _ => {
            let message = "not served by the stand-in machine".into();
            return send(&mut wire, &Reply::Refused { message }).await;
        }
    };
    if !scopes.app_read {
        let message = app::Refusal::NoGrant(app::AppScope::Read).message();
        return send(&mut wire, &Reply::Refused { message }).await;
    }
    send(&mut wire, &Reply::Stream).await?;
    let mut daemon = crate::local::Stream::connect(&socket).await?;
    daemon
        .write_all(&ipc::request_line(&socket, &stream).await?)
        .await?;
    if !keepalive {
        tokio::io::copy_bidirectional(&mut wire, &mut daemon).await?;
        return Ok(());
    }
    let (from_daemon, mut to_daemon) = tokio::io::split(daemon);
    let (mut from_device, to_device) = tokio::io::split(wire);
    tokio::select! {
        relayed = session::relay(from_daemon, to_device, options.keepalive) => relayed?,
        copied = tokio::io::copy(&mut from_device, &mut to_daemon) => { copied?; }
    }
    Ok(())
}

/// One request to the daemon, its reply line as the reply.
async fn forward(socket: &std::path::Path, request: &Request) -> anyhow::Result<ipc::Reply> {
    let mut daemon = BufReader::new(crate::local::Stream::connect(socket).await?);
    daemon
        .get_mut()
        .write_all(&ipc::request_line(socket, request).await?)
        .await?;
    let mut line = String::new();
    daemon.read_line(&mut line).await?;
    serde_json::from_str(&line).context("the daemon's reply")
}

/// Only the test device's own certificate.
#[derive(Debug)]
struct Pinned {
    device: Vec<u8>,
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for Pinned {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        if end.as_ref() == self.device.as_slice() {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 required".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ECDSA_NISTP256_SHA256]
    }
}
