use super::{Identity, Machine, Service, fingerprint};
use anyhow::Context;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, Error, RootCertStore, ServerConfig,
    SignatureScheme, client::danger::HandshakeSignatureValid,
};
use std::path::Path;
use std::sync::{Arc, Weak};

pub(super) const HOST: &str = "machine.senate.invalid";
pub(super) const PAIR: &str = "pair.senate.invalid";

fn key(
    dir: &Path,
    identity: &Identity,
) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    Ok((
        vec![CertificateDer::from(
            URL_SAFE_NO_PAD.decode(&identity.cert)?,
        )],
        PrivatePkcs8KeyDer::from(identity.secret(dir)?).into(),
    ))
}

/// Both TLS configurations share a single parsed signer.
pub(super) async fn host_key(
    dir: &Path,
    identity: &Identity,
) -> anyhow::Result<Arc<rustls::sign::CertifiedKey>> {
    let load = |dir: &Path, identity: &Identity| {
        let (cert, secret) = key(dir, identity)?;
        Ok(Arc::new(rustls::sign::CertifiedKey::from_der(
            cert,
            secret,
            &ring_provider(),
        )?))
    };
    #[cfg(target_os = "macos")]
    if identity.keychain {
        let identity = identity.clone();
        let dir = dir.to_owned();
        return super::read_host_key(move || load(&dir, &identity)).await;
    }
    load(dir, identity)
}

/// `rustls 0.23.48` deprecated the `ring` provider in favour of post-quantum
/// `aws-lc-rs`; Senate intentionally keeps the pure-Rust/ring feature set.
#[allow(deprecated)]
pub(super) fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

pub(super) fn client(dir: &Path, machine: &Machine) -> anyhow::Result<Arc<ClientConfig>> {
    client_with(
        &machine.host,
        &machine.identity.cert,
        machine.identity.client_secret(dir)?,
    )
}

#[derive(Clone)]
pub(super) enum ClientTls {
    Ready(Arc<ClientConfig>),
    #[cfg(any(target_os = "macos", test))]
    Node(
        futures::future::Shared<futures::future::BoxFuture<'static, Result<Arc<ClientConfig>, ()>>>,
    ),
}

impl ClientTls {
    pub(super) fn open(dir: &Path, machine: &Machine, node: bool) -> anyhow::Result<Self> {
        // The node preflight only validates the profile. A delayed Keychain
        // lookup must not abort startup and make launchd repeat the prompt.
        #[cfg(target_os = "macos")]
        if node && machine.identity.keychain {
            uuid::Uuid::parse_str(&machine.identity.key).context("invalid key reference")?;
            fingerprint(&URL_SAFE_NO_PAD.decode(&machine.host)?.into())?;
            fingerprint(&URL_SAFE_NO_PAD.decode(&machine.identity.cert)?.into())?;
            let machine = machine.clone();
            let dir = dir.to_owned();
            return Ok(Self::deferred(async move {
                super::read_host_key(move || {
                    let secret = machine.identity.secret(&dir)?;
                    client_with(&machine.host, &machine.identity.cert, secret)
                })
                .await
            }));
        }
        #[cfg(not(target_os = "macos"))]
        let _ = node;
        client(dir, machine).map(Self::Ready)
    }

    #[cfg(any(target_os = "macos", test))]
    fn deferred(
        load: impl Future<Output = anyhow::Result<Arc<ClientConfig>>> + Send + 'static,
    ) -> Self {
        use futures::FutureExt;
        Self::Node(async move {
            load.await.map_err(|error| {
                tracing::warn!(%error, "node client key unavailable; restore access and restart the service");
            })
        }.boxed().shared())
    }

    pub(super) async fn get(&self) -> anyhow::Result<Arc<ClientConfig>> {
        match self {
            Self::Ready(config) => Ok(config.clone()),
            // Only the connection attempt expires. Keep the lookup alive
            // and latch a refusal so reconnects cannot cause repeated UI.
            #[cfg(any(target_os = "macos", test))]
            Self::Node(pending) => tokio::time::timeout(KEY_WAIT, pending.clone())
                .await
                .context("node client key still pending")?
                .map_err(|()| anyhow::anyhow!("node client key unavailable")),
        }
    }
}

/// A client for the pinned `host` certificate with this device's `cert`
/// and PKCS#8 `secret` (base64url DER certificates).
pub(super) fn client_with(
    host: &str,
    cert: &str,
    secret: Vec<u8>,
) -> anyhow::Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(URL_SAFE_NO_PAD.decode(host)?))
        .context("invalid pinned host certificate")?;
    let (cert, secret) = (
        vec![CertificateDer::from(URL_SAFE_NO_PAD.decode(cert)?)],
        PrivateKeyDer::from(PrivatePkcs8KeyDer::from(secret)),
    );
    let mut config = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_client_auth_cert(cert, secret)?;
    config.resumption = rustls::client::Resumption::disabled();
    config.enable_early_data = false;
    Ok(Arc::new(config))
}

#[derive(Debug)]
struct Clients {
    service: Weak<Service>,
    pairing: bool,
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for Clients {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        // Enrollment is a separate SNI and endpoint. It still verifies
        // possession through CertificateVerify, then requires the one-time
        // offer. Every operational handshake requires a live enrolled pin.
        let rejected = || Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        if !chain.is_empty() || end.len() > 2048 {
            return Err(rejected());
        }
        let id = fingerprint(end)?;
        if !self.pairing && self.service.upgrade().and_then(|s| s.device(&id)).is_none() {
            return Err(rejected());
        }
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.3 required".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        if signature.scheme != SignatureScheme::ECDSA_NISTP256_SHA256 {
            return Err(Error::General("unsupported device key".into()));
        }
        rustls::crypto::verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ECDSA_NISTP256_SHA256]
    }
}

type ConfigPair = (Arc<ServerConfig>, Arc<ServerConfig>);
type Lookup = futures::future::Shared<
    futures::future::BoxFuture<'static, Result<ConfigPair, tokio::time::Instant>>,
>;

const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(30);
const KEY_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

pub(super) struct ServerConfigs {
    service: Arc<Service>,
    lookup: std::sync::Mutex<Lookup>,
    slow: std::sync::Once,
}

pub(super) fn server_configs(service: &Arc<Service>) -> Arc<ServerConfigs> {
    Arc::new(ServerConfigs {
        service: service.clone(),
        lookup: std::sync::Mutex::new(lookup(service.clone())),
        slow: std::sync::Once::new(),
    })
}

fn lookup(service: Arc<Service>) -> Lookup {
    use futures::FutureExt;
    async move {
        load_configs(&service).await.map_err(|error| {
            tracing::warn!(%error, "remote TLS key unavailable; next connection may retry in 30 seconds");
            tokio::time::Instant::now() + RETRY_DELAY
        })
    }
    .boxed()
    .shared()
}

impl ServerConfigs {
    pub(super) fn ready(&self) -> bool {
        matches!(super::locked(&self.lookup).peek(), Some(Ok(_)))
    }

    pub(super) async fn get(&self) -> anyhow::Result<ConfigPair> {
        let pending = {
            let mut current = super::locked(&self.lookup);
            if let Some(Err(retry)) = current.peek()
                && tokio::time::Instant::now() >= *retry
            {
                *current = lookup(self.service.clone());
            }
            current.clone()
        };
        // Bound this handshake, not the shared operation. Keep the original
        // receiver alive so a late result can satisfy a reconnect. A hung OS
        // call cannot cause a second worker to start, even after the cooldown.
        let result = tokio::time::timeout(KEY_WAIT, pending).await.map_err(|_| {
            self.slow.call_once(|| {
                tracing::warn!(
                    "remote TLS key still pending; subsequent connections will share the lookup"
                );
            });
            anyhow::anyhow!("remote host key lookup timed out")
        })?;
        result.map_err(|_| anyhow::anyhow!("remote TLS unavailable"))
    }
}

async fn load_configs(service: &Arc<Service>) -> anyhow::Result<ConfigPair> {
    let signer = host_key(&service.dir, &service.identity).await?;
    Ok((
        server(service, false, signer.clone())?,
        server(service, true, signer)?,
    ))
}

fn server(
    service: &Arc<Service>,
    pairing: bool,
    signer: Arc<rustls::sign::CertifiedKey>,
) -> anyhow::Result<Arc<ServerConfig>> {
    let provider = ring_provider();
    let algorithms = provider.signature_verification_algorithms;
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(Clients {
            service: Arc::downgrade(service),
            pairing,
            algorithms,
        }))
        .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(signer)));
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.max_early_data_size = 0;
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

pub(super) fn enrollment_name(name: Option<&str>) -> anyhow::Result<bool> {
    match name {
        Some(PAIR) => Ok(true),
        Some(HOST) => Ok(false),
        _ => anyhow::bail!("unknown remote service"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{State, audit, authority, locked, now};

    #[tokio::test(start_paused = true)]
    async fn node_reuses_a_late_client_key_across_dial_timeouts() -> anyhow::Result<()> {
        let (release, blocked) = tokio::sync::oneshot::channel();
        let config = ClientTls::deferred(async move { Ok(blocked.await?) });
        let peer = config.clone();
        let (one, two) = tokio::join!(config.get(), peer.get());
        assert!(one.is_err() && two.is_err());
        let ready = Arc::new(
            ClientConfig::builder_with_provider(Arc::new(ring_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_root_certificates(RootCertStore::empty())
                .with_no_client_auth(),
        );
        release.send(ready.clone()).expect("lookup still alive");
        assert!(Arc::ptr_eq(&ready, &peer.get().await?));
        assert!(Arc::ptr_eq(&ready, &config.get().await?));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn node_does_not_repeat_a_denied_keychain_request() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let config = ClientTls::deferred(async move {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            anyhow::bail!("access denied")
        });
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(config.get().await.is_err());
        tokio::time::advance(RETRY_DELAY * 4).await;
        assert!(config.clone().get().await.is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn late_host_key_survives_handshake_timeout_and_reconnect() -> anyhow::Result<()> {
        use futures::FutureExt;
        let dir = tempfile::tempdir()?;
        let (service, _listener) = Service::for_test(&dir.path().join("remote")).await?;
        let configs = server_configs(&service);
        let (release, blocked) = tokio::sync::oneshot::channel();
        *super::super::locked(&configs.lookup) =
            async move { Ok(blocked.await.expect("release delayed key")) }
                .boxed()
                .shared();

        let (a, b) = tokio::join!(configs.get(), configs.get());
        assert!(a.unwrap_err().to_string().contains("timed out"));
        assert!(b.is_err());
        tokio::time::advance(RETRY_DELAY).await;
        assert!(
            configs.get().await.is_err(),
            "still waiting for the same read"
        );
        let pair = load_configs(&service).await?;
        release
            .send(pair.clone())
            .expect("lookup survives peer timeouts");
        let (ordinary, pairing) = configs.get().await?;
        assert!(Arc::ptr_eq(&ordinary, &pair.0));
        assert!(Arc::ptr_eq(&pairing, &pair.1));
        assert!(configs.ready());
        Ok(())
    }

    #[tokio::test]
    async fn listener_refuses_legacy_tls_missing_and_unenrolled_certificates() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        #[cfg(windows)]
        crate::win::OwnerOnly::current()?.apply(dir.path())?;
        let host = Identity::create(dir.path(), crate::remote::keystore::Kind::File)?;
        let client_identity = Identity::create(dir.path(), crate::remote::keystore::Kind::File)?;
        let policy = authority::Policy {
            revision: 1,
            listener: authority::Listener {
                at: "127.0.0.1:9443".parse()?,
                host_pin: fingerprint(&URL_SAFE_NO_PAD.decode(&host.cert)?.into())?,
            },
        };
        let service = Arc::new(Service {
            dir: dir.path().into(),
            at: policy.listener.at,
            identity: host,
            authority: authority::Store::isolated(dir.path()),
            policy,
            state: std::sync::Mutex::new(State {
                enabled: true,
                ..Default::default()
            }),
            changes: tokio::sync::watch::channel(()).0,
            audit: audit::Audit::open(dir.path())?,
            fixed_authority: true,
            speaks: crate::remote::VERSION.into(),
        });

        let (config, _) = server_configs(&service).get().await?;
        let host_cert: CertificateDer<'static> =
            URL_SAFE_NO_PAD.decode(&service.identity.cert)?.into();
        let mut roots = RootCertStore::empty();
        roots.add(host_cert)?;
        let client = |version, authenticate| -> anyhow::Result<Arc<ClientConfig>> {
            let builder = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
                .with_protocol_versions(&[version])?
                .with_root_certificates(roots.clone());
            let config = if authenticate {
                let (cert, secret) = key(dir.path(), &client_identity)?;
                builder.with_client_auth_cert(cert, secret)?
            } else {
                builder.with_no_client_auth()
            };
            Ok(Arc::new(config))
        };

        async fn accepted(
            server: Arc<ServerConfig>,
            client: Arc<ClientConfig>,
        ) -> anyhow::Result<bool> {
            let (remote, local) = tokio::io::duplex(16 * 1024);
            let name = HOST.try_into()?;
            let (_, connection) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                tokio::join!(
                    tokio_rustls::TlsConnector::from(client).connect(name, remote),
                    tokio_rustls::TlsAcceptor::from(server).accept(local)
                )
            })
            .await?;
            Ok(connection.is_ok())
        }

        assert!(!accepted(config.clone(), client(&rustls::version::TLS13, true)?).await?);
        let id = fingerprint(&URL_SAFE_NO_PAD.decode(&client_identity.cert)?.into())?;
        locked(&service.state).devices.insert(
            id.clone(),
            super::super::Device {
                id,

                name: "dev".into(),
                scopes: super::super::Scopes {
                    watch: false,
                    attach: false,
                    ..Default::default()
                },
                expires: Some(now() + 60),
                deadline: now() + 30,
            },
        );
        assert!(!accepted(config.clone(), client(&rustls::version::TLS12, true)?).await?);
        assert!(!accepted(config.clone(), client(&rustls::version::TLS13, false)?).await?);
        assert!(accepted(config, client(&rustls::version::TLS13, true)?).await?);
        Ok(())
    }

    #[test]
    fn only_the_two_exact_server_names_select_a_role() -> anyhow::Result<()> {
        assert!(enrollment_name(Some(PAIR))?);
        assert!(!enrollment_name(Some(HOST))?);
        assert!(enrollment_name(Some("other.senate.invalid")).is_err());
        assert!(enrollment_name(None).is_err());
        Ok(())
    }
}

// Only used on the pairing SNI. CertificateVerify proves possession here.
// The exporter-bound host proof authenticates this key before it is saved.
#[derive(Debug)]
struct PendingHost;
impl rustls::client::danger::ServerCertVerifier for PendingHost {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, Error> {
        if !chain.is_empty() || end.len() > 2048 {
            return Err(Error::InvalidCertificate(
                rustls::CertificateError::BadEncoding,
            ));
        }
        fingerprint(end)?;
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(
            msg,
            cert,
            sig,
            &ring_provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ECDSA_NISTP256_SHA256]
    }
}

pub(super) fn joining(
    cert: CertificateDer<'static>,
    secret: Vec<u8>,
) -> anyhow::Result<tokio_rustls::TlsConnector> {
    let mut config = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PendingHost))
        .with_client_auth_cert(vec![cert], PrivatePkcs8KeyDer::from(secret).into())?;
    config.resumption = rustls::client::Resumption::disabled();
    Ok(tokio_rustls::TlsConnector::from(Arc::new(config)))
}
