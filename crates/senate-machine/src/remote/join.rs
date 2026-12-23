use super::*;
use ring::hmac;
use senate_core::Locale;

const ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
pub(super) const LABEL: &[u8] = b"EXPORTER-Senate-join-v15";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Node,
    App,
    Cli,
}
impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::App => "app",
            Self::Cli => "cli",
        }
    }
    pub(crate) fn scopes(self) -> Scopes {
        Scopes {
            watch: true,
            attach: true,
            app_read: true,
            app_control: true,
            app_speaker: true,
            node: self == Self::Node,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Key([u8; 32]);
impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}
impl Key {
    pub(crate) fn generate() -> anyhow::Result<(Self, String)> {
        let mut bytes = [0; 24];
        getrandom::fill(&mut bytes)
            .map_err(|_| anyhow!("Random source unavailable / 无法生成密码"))?;
        let password = bytes
            .chunks(4)
            .map(|chunk| {
                chunk
                    .iter()
                    .map(|b| ALPHABET[(b & 31) as usize] as char)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("-");
        Ok((Self::derive(&password)?, password))
    }
    fn derive(password: &str) -> anyhow::Result<Self> {
        let normalized: Vec<_> = password
            .bytes()
            .filter(|b| !matches!(b, b'-' | b' '))
            .map(|b| b.to_ascii_uppercase())
            .collect();
        ensure!(
            normalized.len() == 24 && normalized.iter().all(|b| ALPHABET.contains(b)),
            "Invalid Senate password / Senate 密码无效"
        );
        Ok(Self(
            Sha256::new()
                .chain_update(b"Senate join key v15\0")
                .chain_update(normalized)
                .finalize()
                .into(),
        ))
    }
}

pub(crate) struct Binding<'a> {
    pub exporter: [u8; 32],
    pub pin: &'a str,
    pub id: &'a str,
    pub name: &'a str,
    pub kind: Kind,
}
impl Binding<'_> {
    // Only the host response includes the committed replacement count.
    pub fn proof(&self, key: &Key, replaced: Option<u64>) -> [u8; 32] {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &key.0);
        let mut mac = hmac::Context::with_key(&key);
        mac.update(b"Senate join v15\0");
        match replaced {
            Some(n) => {
                mac.update(b"host\0");
                mac.update(&n.to_be_bytes())
            }
            None => mac.update(b"client\0"),
        }
        mac.update(&self.exporter);
        for field in [self.pin, self.id, self.name, self.kind.label()] {
            mac.update(&(field.len() as u64).to_be_bytes());
            mac.update(field.as_bytes());
        }
        mac.sign().as_ref().try_into().expect("SHA256 output")
    }
    pub fn verify(&self, key: &Key, replaced: Option<u64>, proof: &[u8; 32]) -> anyhow::Result<()> {
        ensure!(
            bool::from(self.proof(key, replaced).ct_eq(proof)),
            "Join refused / 加入失败"
        );
        Ok(())
    }
}

/// Only locally constructed errors cross the app boundary. Never copy a peer's
/// reply, a credential or raw parsing diagnostics into an error message.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum JoinError {
    #[error("Invalid Senate password")]
    InvalidPassword,
    #[error("Join refused")]
    Refused,
    #[error("Update Senate on the control plane first")]
    HostTooOld,
    #[error("Could not reach {address}")]
    Unreachable { address: String },
    #[error("Invalid device name")]
    InvalidDeviceName,
    #[error("{message}")]
    Failed { message: String },
}

impl JoinError {
    pub fn localized(&self, locale: Locale) -> String {
        match self {
            Self::InvalidPassword=>locale.pick("密码格式有误，未发送加入请求。","Invalid password format. No join request was sent.").into(),
            Self::Refused=>locale.pick(
                "加入失败，密码可能有误或已更换。请在控制面运行 senate setup remote password --new。",
                "Join refused. The password may be wrong or replaced. Run senate setup remote password --new on the control plane.",
            ).into(),
            Self::HostTooOld=>locale.pick("请先在控制面更新 Senate。","Update Senate on the control plane first.").into(),
            Self::Unreachable {address}=>locale.pick(format!("无法连接 {address}。"),format!("Could not reach {address}.")),
            Self::InvalidDeviceName=>locale.pick("设备名称无效。","Invalid device name.").into(),
            Self::Failed {message}=>locale.pick("无法完成安全连接。".into(),message.clone()),
        }
    }
}

pub async fn join(
    address: &str,
    password: &str,
    name: Name,
    kind: Kind,
) -> Result<(Device, Credentials, u64), JoinError> {
    let key = Key::derive(password).map_err(|_| JoinError::InvalidPassword)?;
    let address = endpoint(address);
    let unreachable = || JoinError::Unreachable {
        address: address.clone(),
    };
    let result: anyhow::Result<_> = tokio::time::timeout(HANDSHAKE, async {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![tls::HOST.into(), tls::PAIR.into()])?;
        let secret = signing_key.serialize_der();
        let id = fingerprint(cert.der())?;
        let connector = tls::joining(cert.der().clone(), secret.clone())?;
        let socket = TcpStream::connect(&address)
            .await
            .map_err(|_| unreachable())?;
        let at = socket.peer_addr()?;
        let transport = connector.connect(tls::PAIR.try_into()?, socket).await?;
        let connection = transport.get_ref().1;
        let host = connection
            .peer_certificates()
            .and_then(|c| c.first())
            .context("Missing certificate")?
            .clone();
        let pin = fingerprint(&host)?;
        let binding = Binding {
            exporter: connection.export_keying_material([0; 32], LABEL, None)?,
            pin: &pin,
            id: &id,
            name: name.as_str(),
            kind,
        };
        let mut wire = Pipe::new(transport);
        send(
            &mut wire,
            &Envelope {
                version: VERSION,
                call: Call::Join {
                    name: name.clone(),
                    kind,
                    proof: binding.proof(&key, None),
                },
            },
        )
        .await?;
        let Reply::Joined {
            device,
            proof,
            replaced,
        } = read_message(&mut wire, MAX_REQUEST)
            .await
            .map_err(|error| {
                if error.is::<Closed>()
                    || error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                        )
                    })
                {
                    anyhow!(JoinError::HostTooOld)
                } else {
                    error
                }
            })?
        else {
            bail!(JoinError::Refused)
        };
        binding
            .verify(&key, Some(replaced), &proof)
            .map_err(|_| anyhow!(JoinError::Refused))?;
        ensure!(
            device.id == id
                && device.name == name.as_str()
                && device.scopes == kind.scopes()
                && device.expires.is_none(),
            "Unexpected device permissions"
        );
        let credentials = Credentials {
            at,
            host: URL_SAFE_NO_PAD.encode(host),
            cert: URL_SAFE_NO_PAD.encode(cert.der()),
            key: URL_SAFE_NO_PAD.encode(secret),
        };
        Ok((device, credentials, replaced))
    })
    .await
    .map_err(|_| unreachable())?;
    result.map_err(|error| {
        error
            .downcast::<JoinError>()
            .unwrap_or_else(|_| JoinError::Failed {
                message: "Could not complete a secure join.".into(),
            })
    })
}

impl Client {
    pub async fn join(
        paths: &Paths,
        machine: &Name,
        name: Name,
        address: &str,
        password: &str,
        kind: Kind,
    ) -> anyhow::Result<(Device, u64)> {
        let isolated = test_root(paths)?.is_some();
        ensure!(
            !isolated
                || address
                    .parse::<SocketAddr>()
                    .is_ok_and(|a| a.ip().is_loopback()),
            "Test join requires loopback"
        );
        paths.ensure_home()?;
        let dir = state_dir(paths);
        create_private_dir(&dir)?;
        create_private_dir(&dir.join("machines"))?;
        let path = dir.join("machines").join(format!("{machine}.json"));
        let _lock = lock_state(&dir)?;
        let old: Option<Machine> = path.try_exists()?.then(|| read(&path)).transpose()?;
        let locale = crate::BridgeConfig::locale_at(&paths.config());
        let (device, credentials, replaced) = join(address, password, name, kind)
            .await
            .map_err(|error| anyhow!(error.localized(locale)))?;
        save_join(paths, isolated, &dir, &path, credentials).context(locale.pick(
            "控制面已接受，但本机保存失败。请重新加入。",
            "The control plane accepted this device, but saving it locally failed. Join again to fix it.",
        ))?;
        if let Some(previous) = old {
            previous.identity.remove(&dir);
        }
        Ok((device, replaced))
    }
}
fn save_join(
    paths: &Paths,
    isolated: bool,
    dir: &Path,
    path: &Path,
    credentials: Credentials,
) -> anyhow::Result<()> {
    let store = new_key_kind(paths, isolated);
    let identity = Identity {
        cert: credentials.cert,
        key: uuid::Uuid::new_v4().to_string(),
        keychain: store == keystore::Kind::Keychain,
    };
    keystore::create(
        store.store(dir),
        &identity.key,
        &URL_SAFE_NO_PAD.decode(credentials.key)?,
    )?;
    let value = Machine {
        at: credentials.at,
        host: credentials.host,
        identity,
    };
    if let Err(error) = durable(path, &value).and_then(|temp| Ok(temp.persist(path)?)) {
        value.identity.remove(dir);
        return Err(error);
    }
    Ok(())
}

pub fn read_password(locale: Locale) -> anyhow::Result<String> {
    let prompt = locale.pick("Senate 密码：", "Senate password: ");
    use std::io::{self, BufRead, IsTerminal, Read};
    let stdin = io::stdin();
    let terminal = stdin.is_terminal();
    let mut password = String::new();
    let mut read = || stdin.lock().take(256).read_line(&mut password);
    if terminal {
        #[cfg(unix)]
        {
            use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
            let old = tcgetattr(&stdin)?;
            let mut hidden = old.clone();
            hidden.local_modes.remove(LocalModes::ECHO);
            tcsetattr(&stdin, OptionalActions::Now, &hidden)?;
            eprint!("{prompt}");
            let result = read();
            tcsetattr(&stdin, OptionalActions::Now, &old)?;
            eprintln!();
            result?;
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Console::*;
            // SAFETY: use the process console input handle and a live mode word.
            #[allow(unsafe_code)]
            unsafe {
                let handle = GetStdHandle(STD_INPUT_HANDLE);
                let mut old = 0;
                ensure!(
                    GetConsoleMode(handle, &mut old) != 0
                        && SetConsoleMode(handle, old & !ENABLE_ECHO_INPUT) != 0,
                    "{}",
                    locale.pick("无法隐藏输入", "Cannot hide input")
                );
                eprint!("{prompt}");
                let result = read();
                ensure!(
                    SetConsoleMode(handle, old) != 0,
                    "{}",
                    locale.pick("无法恢复终端", "Cannot restore console")
                );
                eprintln!();
                result?;
            }
        }
        #[cfg(not(any(unix, windows)))]
        bail!("{}", locale.pick("请使用标准输入", "Use standard input"));
    } else {
        read()?;
    }
    ensure!(
        password.len() < 256,
        "{}",
        locale.pick("密码无效", "Invalid password")
    );
    Ok(password.trim_end_matches(['\r', '\n']).into())
}

fn endpoint(address: &str) -> String {
    if let Ok(ip) = address.parse::<std::net::IpAddr>() {
        SocketAddr::new(ip, 7443).to_string()
    } else if address.contains(':') {
        address.into()
    } else {
        format!("{address}:7443")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unreachable_addresses_and_bad_passwords_have_local_guidance() -> anyhow::Result<()> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let at = listener.local_addr()?.to_string();
        drop(listener);
        let (_, password) = Key::generate()?;
        let error = join(&at, &password, Name::new("fixture")?, Kind::App)
            .await
            .err()
            .unwrap();
        assert_eq!(
            error,
            JoinError::Unreachable {
                address: at.clone()
            }
        );
        assert!(matches!(
            join(&at, "invalid", Name::new("fixture")?, Kind::App).await,
            Err(JoinError::InvalidPassword)
        ));
        for locale in [Locale::En, Locale::Zh] {
            assert!(error.localized(locale).contains(&at));
            assert!(!error.localized(locale).contains(&password));
            assert!(
                JoinError::Refused
                    .localized(locale)
                    .contains("senate setup remote password --new")
            );
        }
        Ok(())
    }

    #[test]
    fn automatic_address_selection() {
        use std::net::Ipv4Addr;
        let a = SocketAddr::from(([10, 0, 0, 1], 7443));
        let b = SocketAddr::from(([192, 168, 0, 1], 7443));
        let interfaces = vec![a, b]
            .into_iter()
            .map(|at| (String::new(), at.ip(), true))
            .collect::<Vec<_>>();
        assert_eq!(choices(Some(a), Some(b), interfaces.clone())[0].1, a);
        assert_eq!(choices(None, Some(b), interfaces.clone())[0].1, b);
        assert_eq!(choices(None, None, interfaces.clone()).len(), 2);
        assert_eq!(choices(None, None, interfaces[..1].to_vec())[0].1, a);
        assert!(choices(None, None, Vec::new()).is_empty());
        let mut ignored = [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(100, 64, 0, 1),
            Ipv4Addr::new(203, 0, 113, 1),
            Ipv4Addr::new(169, 254, 0, 1),
        ]
        .into_iter()
        .map(|ip| (String::new(), ip.into(), true))
        .collect::<Vec<_>>();
        ignored.push((String::new(), a.ip(), false));
        assert!(choices(None, None, ignored).is_empty());
    }

    #[tokio::test]
    async fn proofs_require_the_same_tls_connection_kind_and_role() -> anyhow::Result<()> {
        senate_keystore::keychain::use_fake();
        let dir = tempfile::tempdir()?;
        let (mut service, listener) = Service::for_test(&dir.path().join("remote")).await?;
        let (store, password) = service.enable_for_test()?;
        let key = Key::derive(&password)?;
        let profile = store.read()?;
        let saved = serde_json::to_string(&profile)?;
        let debug = format!("{profile:?}");
        assert!(!saved.contains(&password) && !debug.contains(&password));
        assert!(!debug.contains(&serde_json::to_string(&key)?));
        let (_, config) = tls::server_configs(&service).get().await?;
        let acceptor = tokio_rustls::TlsAcceptor::from(config);
        let at = listener.local_addr()?;
        let cert = rcgen::generate_simple_self_signed(vec![tls::PAIR.into()])?;
        let id = fingerprint(cert.cert.der())?;
        let connector = tls::joining(cert.cert.der().clone(), cert.signing_key.serialize_der())?;
        let connect = || async {
            let (client, server) = tokio::join!(
                async {
                    let socket = TcpStream::connect(at).await?;
                    connector
                        .connect(tls::PAIR.try_into().unwrap(), socket)
                        .await
                },
                async { acceptor.accept(listener.accept().await?.0).await }
            );
            let client = client?;
            let server = server?;
            let exporter = client
                .get_ref()
                .1
                .export_keying_material([0; 32], LABEL, None)?;
            assert_eq!(
                exporter,
                server
                    .get_ref()
                    .1
                    .export_keying_material([0; 32], LABEL, None)?
            );
            Ok::<_, anyhow::Error>(exporter)
        };
        let mut binding = Binding {
            pin: &service.policy.listener.host_pin,
            id: &id,
            name: "fixture",
            kind: Kind::Node,
            exporter: connect().await?,
        };
        let proof = binding.proof(&key, None);
        binding.kind = Kind::App;
        assert!(store.join(&service.policy, &binding, &proof).is_err());
        binding.kind = Kind::Node;
        binding.exporter = connect().await?;
        assert!(store.join(&service.policy, &binding, &proof).is_err());
        assert!(store.read()?.devices.is_empty());

        // A peer presenting a real TLS key merely reflects the client's proof.
        let fake = async {
            let stream = acceptor.accept(listener.accept().await?.0).await?;
            let id = fingerprint(&stream.get_ref().1.peer_certificates().unwrap()[0])?;
            let mut wire = Pipe::new(stream);
            let request: Envelope = read_message(&mut wire, MAX_REQUEST).await?;
            let Call::Join { name, kind, proof } = request.call else {
                unreachable!()
            };
            let device = Device {
                id,
                name: name.to_string(),
                scopes: kind.scopes(),
                deadline: now(),
                expires: None,
            };
            send(
                &mut wire,
                &Reply::Joined {
                    device,
                    proof,
                    replaced: 0,
                },
            )
            .await
        };
        let address = at.to_string();
        let (result, server) = tokio::join!(
            join(&address, &password, Name::new("fixture")?, Kind::Cli),
            fake
        );
        server?;
        assert!(result.err().unwrap().to_string().contains("Join refused"));
        Ok(())
    }
}
