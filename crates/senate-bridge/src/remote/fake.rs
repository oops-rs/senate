//! A stand-in paired machine for a client's tests (`fake-proofs` only):
//! a protocol v5 listener on loopback that admits the app's requests as
//! the real one does ([`super::app::admit`]) and serves them from a local
//! daemon socket, a fake daemon's. Its keys are made for the test; the
//! returned [`Credentials`] are the paired device's.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustls::DistinguishedName;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::{
    Call, Credentials, Envelope, MAX_APP_REQUEST, Pipe, Reply, Scopes, app, read_message, send, tls,
};
use crate::ipc::{self, Request};

/// Serve as a paired machine whose daemon is `socket`, for a device with
/// `scopes`, until the handle is aborted.
pub async fn listen(
    socket: PathBuf,
    scopes: Scopes,
) -> anyhow::Result<(Credentials, tokio::task::JoinHandle<()>)> {
    let host = rcgen::generate_simple_self_signed(vec![tls::HOST.into(), tls::PAIR.into()])?;
    let device = rcgen::generate_simple_self_signed(vec![tls::HOST.into()])?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let credentials = Credentials {
        at: listener.local_addr()?,
        host: URL_SAFE_NO_PAD.encode(host.cert.der()),
        cert: URL_SAFE_NO_PAD.encode(device.cert.der()),
        key: URL_SAFE_NO_PAD.encode(device.signing_key.serialize_der()),
    };
    let provider = rustls::crypto::ring::default_provider();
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
    let task = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let config = config.clone();
            let socket = socket.clone();
            tokio::spawn(async move {
                if let Err(error) = serve(tcp, config, socket, scopes).await {
                    tracing::debug!("fake remote connection: {error:#}");
                }
            });
        }
    });
    Ok((credentials, task))
}

async fn serve(
    tcp: tokio::net::TcpStream,
    config: Arc<rustls::ServerConfig>,
    socket: PathBuf,
    scopes: Scopes,
) -> anyhow::Result<()> {
    let tls = tokio_rustls::TlsAcceptor::from(config).accept(tcp).await?;
    let mut wire = Pipe::new(tls);
    let envelope = read_message::<Envelope, _>(&mut wire, MAX_APP_REQUEST).await?;
    anyhow::ensure!(envelope.supported(), "unknown remote protocol version");
    let stream = match envelope.call {
        Call::App {
            request,
            user_verified,
        } => {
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
    tokio::io::copy_bidirectional(&mut wire, &mut daemon).await?;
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
