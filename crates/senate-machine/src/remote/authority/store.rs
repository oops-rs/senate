//! Private listener policy, device grants and legacy profile reader.
use super::super::audit;
use super::super::join::{Binding, Key, Kind};
use senate_core::Locale;
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};

pub const SYSTEM_DIR: &str = "/etc/senate/remote";
const VERSION: u8 = 3;
pub const MAX_VALID_SECS: u64 = 30 * 86400;

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

pub fn unsafe_display(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Canonical device names use the same ASCII slug grammar as Senate names.
pub fn canonical_name(name: &str) -> anyhow::Result<&str> {
    let bytes = name.as_bytes();
    ensure!(
        !bytes.is_empty()
            && bytes.len() <= 63
            && bytes[0].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-'),
        "invalid device name"
    );
    Ok(name)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scopes {
    pub watch: bool,
    pub attach: bool,
    /// The Senate app's reads (state, threads, timelines) over protocol v5.
    /// Absent in grants made before it, and left out when false so an older
    /// reader still parses this grant.
    #[serde(default, skip_serializing_if = "is_false")]
    pub app_read: bool,
    /// The person's routine writes from the app: replies, notes, session
    /// lifecycle.
    #[serde(default, skip_serializing_if = "is_false")]
    pub app_control: bool,
    /// Speaker-level acts (desk decisions, execution authorizations,
    /// approvals). Each call also needs the device's own user verification.
    #[serde(default, skip_serializing_if = "is_false")]
    pub app_speaker: bool,
    /// A compute node (protocol v7): the device may hold the persistent
    /// node tunnel to this machine and open the reverse streams it asks
    /// for. Left out when false, so every grant without it reads, writes
    /// and hashes exactly as before.
    #[serde(default, skip_serializing_if = "is_false")]
    pub node: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Scopes {
    /// One bit per scope; the pre-v5 grants keep their old value.
    pub fn bits(&self) -> u8 {
        u8::from(self.watch)
            | (u8::from(self.attach) << 1)
            | (u8::from(self.app_read) << 2)
            | (u8::from(self.app_control) << 3)
            | (u8::from(self.app_speaker) << 4)
            | (u8::from(self.node) << 5)
    }

    /// `list, watch=.., attach=..`, and the app scopes when any is granted.
    pub fn describe(&self) -> String {
        let mut text = format!("list, watch={}, attach={}", self.watch, self.attach);
        if self.app_read || self.app_control || self.app_speaker {
            text.push_str(&format!(
                ", app_read={}, app_control={}, app_speaker={}",
                self.app_read, self.app_control, self.app_speaker
            ));
        }
        if self.node {
            text.push_str(", node=true");
        }
        text
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub scopes: Scopes,
    /// When the grant ends, Unix seconds. `None` (left out on the wire and
    /// in the store) is a permanent grant: it lasts until it is revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    pub deadline: i64,
}

impl Device {
    /// Past its end at `wall`. A permanent grant never is.
    pub fn expired(&self, wall: i64) -> bool {
        self.expires.is_some_and(|expires| expires <= wall)
    }

    /// In force at `wall`: a permanent grant, or an expiring one before
    /// its end and no further out than the longest validity.
    pub fn live(&self, wall: i64) -> bool {
        self.expires
            .is_none_or(|expires| expires > wall && expires <= wall + MAX_VALID_SECS as i64)
    }

    /// Seconds left at `wall`; `None` for a permanent grant.
    pub fn remaining(&self, wall: i64) -> Option<u64> {
        self.expires
            .map(|expires| u64::try_from(expires.saturating_sub(wall)).unwrap_or_default())
    }

    /// The end of the grant for people: a UTC time, or `never`.
    pub fn expiry_text(&self) -> String {
        match self.expires {
            None => "never (permanent until revoked)".into(),
            Some(expires) => chrono::DateTime::from_timestamp(expires, 0)
                .map_or_else(|| expires.to_string(), |at| at.to_string()),
        }
    }
}

const STORE_LIMIT: u64 = 128 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    pub at: SocketAddr,
    pub host_pin: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub revision: u64,
    pub listener: Listener,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    pub generation: u64,
    pub at: i64,
    pub action: String,
    pub subject: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    version: u8,
    pub generation: u64,
    pub policy: Option<Policy>,
    pub devices: BTreeMap<String, Device>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    join_key: Option<Key>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    kinds: BTreeMap<String, Kind>,

    #[serde(default, rename = "failures", skip_serializing)]
    _legacy_failures: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    pub history: Vec<History>,
    #[serde(default, rename = "approved", skip_serializing)]
    _legacy_approved: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    revoked: BTreeMap<String, i64>,
    /// The person chose (`key-store file`) to keep this user's new remote
    /// TLS keys in private files instead of the macOS Keychain. Written
    /// only when true, so a profile without that choice keeps its earlier
    /// form for every reader.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keys_in_files: bool,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            version: VERSION,
            generation: 0,
            policy: None,
            devices: BTreeMap::new(),
            join_key: None,
            kinds: BTreeMap::new(),
            _legacy_failures: None,
            _legacy_approved: None,
            history: Vec::new(),
            revoked: BTreeMap::new(),
            keys_in_files: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StoreKind {
    System,
    UserOwned,
    Isolated,
}

#[derive(Clone)]
pub struct Store {
    audit_dir: Option<PathBuf>,
    dir: PathBuf,
    uid: u32,
    owner: u32,
    kind: StoreKind,
}

#[derive(Debug, thiserror::Error)]
#[error("Remote access is off because Senate could not read {}.", .0.display())]
pub struct UnreadableLegacy(pub PathBuf);

impl Store {
    #[cfg(all(unix, not(test)))]
    pub(crate) fn system(uid: u32) -> Self {
        Self {
            dir: SYSTEM_DIR.into(),
            uid,
            owner: 0,
            audit_dir: None,
            kind: StoreKind::System,
        }
    }

    pub fn user_owned(dir: &Path) -> Self {
        let uid = os::current_uid();
        Self {
            dir: dir.to_path_buf(),
            uid,
            owner: uid,
            audit_dir: None,
            kind: StoreKind::UserOwned,
        }
    }

    #[doc(hidden)]
    pub fn isolated(root: &Path) -> Self {
        let uid = os::current_uid();
        Self {
            dir: root.join("authorization"),
            uid,
            owner: uid,
            audit_dir: None,
            kind: StoreKind::Isolated,
        }
    }

    pub fn is_user_owned(&self) -> bool {
        self.kind == StoreKind::UserOwned
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn is_isolated(&self) -> bool {
        self.kind == StoreKind::Isolated
    }

    fn directory(&self, create: bool) -> anyhow::Result<PathBuf> {
        if self.kind != StoreKind::System {
            if create {
                create_dir(&self.dir, 0o700)?;
            }
            verify_node(
                &fs::symlink_metadata(&self.dir)?,
                &self.dir,
                self.owner,
                true,
            )?;
            #[cfg(unix)]
            ensure!(
                os::mode(&fs::symlink_metadata(&self.dir)?) & 0o077 == 0,
                "Remote profile directory must be private"
            );
            return Ok(self.dir.clone());
        }
        let etc = Path::new("/etc").canonicalize()?;
        verify_system_chain(&etc, true)?;
        let mut path = etc;
        for part in ["senate", "remote"] {
            path.push(part);
            if create {
                create_dir(&path, 0o755)?;
            }
            verify_node(&fs::symlink_metadata(&path)?, &path, 0, true)?;
        }
        Ok(path)
    }

    fn profile_path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.v3.json", self.uid))
    }

    pub fn read(&self) -> anyhow::Result<Profile> {
        let dir = match self.directory(false) {
            Ok(dir) => dir,
            Err(error) if missing(&error) => return Ok(Profile::default()),
            Err(error) => return Err(error),
        };
        self.read_at(&dir)
    }

    fn read_at(&self, dir: &Path) -> anyhow::Result<Profile> {
        let profile_path = self.profile_path(dir);
        let file = match OpenOptions::new()
            .read(true)
            .no_follow()
            .open(&profile_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Profile::default()),
            Err(error) => return Err(error.into()),
        };
        let meta = file.metadata()?;
        verify_node(&meta, &profile_path, self.owner, false)?;
        #[cfg(unix)]
        ensure!(
            self.kind == StoreKind::System || os::mode(&meta) & 0o077 == 0,
            "Remote profile must be private"
        );
        ensure!(
            meta.len() <= STORE_LIMIT,
            "oversized remote authority store"
        );
        let value: Profile = serde_json::from_reader(file)?;
        value.validate(self.is_isolated())?;
        Ok(value)
    }

    #[cfg(unix)]
    pub(crate) fn matching_profile(&self, pin: &str) -> anyhow::Result<Option<Profile>> {
        let profile = self.read().map_err(|error| {
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
            {
                anyhow::Error::new(UnreadableLegacy(self.profile_path(&self.dir)))
            } else {
                error
            }
        })?;
        Ok(profile
            .policy
            .as_ref()
            .is_some_and(|p| p.listener.host_pin == pin)
            .then_some(profile))
    }

    fn lock_profile(&self) -> anyhow::Result<(PathBuf, File)> {
        ensure!(
            self.kind != StoreKind::System,
            "Legacy profiles are read only"
        );
        let dir = self.directory(true)?;
        let lock_path = dir.join(format!("{}.lock", self.uid));
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .private()
            .no_follow()
            .open(&lock_path)?;
        verify_node(&lock.metadata()?, &lock_path, self.owner, false)?;
        lock.lock()?;
        Ok((dir, lock))
    }

    fn persist(&self, dir: &Path, updated: &Profile) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec(&updated)?;
        ensure!(
            bytes.len() as u64 <= STORE_LIMIT,
            "remote grant store is full"
        );
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        os::set_mode(file.as_file(), file.path(), 0o600)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(self.profile_path(dir))?;
        os::sync_dir(dir)?;
        Ok(())
    }

    // Keep this receipt outside the replaceable profile directory. A profile
    // without a receipt is a completed write interrupted before the last sync.
    pub(crate) fn initialize(
        &self,
        legacy: impl FnOnce() -> anyhow::Result<Option<Profile>>,
    ) -> anyhow::Result<()> {
        let home = self.dir.parent().context("missing profile parent")?;
        let marker = home.join("remote-authority-initialized");
        if marker.try_exists()? {
            return Ok(());
        }
        let (dir, _lock) = self.lock_profile()?;
        if marker.try_exists()? {
            return Ok(());
        }
        if !self.profile_path(&dir).try_exists()? {
            let mut profile = legacy()?.unwrap_or_default();
            let wall = now();
            profile.revoked.retain(|_, expiry| *expiry > wall);
            self.persist(&dir, &profile)?;
        } else {
            self.read_at(&dir)?;
            os::sync_dir(&dir)?;
        }
        let receipt = tempfile::NamedTempFile::new_in(home)?;
        receipt.as_file().sync_all()?;
        receipt.persist(&marker)?;
        os::sync_dir(home)?;
        Ok(())
    }

    pub(crate) fn with_audit(mut self, dir: PathBuf) -> Self {
        self.audit_dir = Some(dir);
        self
    }

    fn describe(&self, p: &Profile, devices: &[&Device], locale: Locale) -> Vec<String> {
        let seen = self
            .audit_dir
            .as_ref()
            .map(|dir| audit::last_connections(dir))
            .unwrap_or_default();
        let header = locale.pick("名称  类型  ID  最后连接", "Name  Kind  ID  Last connected");
        std::iter::once(header.to_owned())
            .chain(devices.iter().map(|d| {
                let line = p.describe(d);
                match seen.get(&d.id) {
                    Some(at) => format!("{line}  {at}"),
                    None => format!("{line}  {}", locale.pick("从未", "never")),
                }
            }))
            .collect()
    }

    pub fn devices(&self, locale: Locale) -> anyhow::Result<Vec<String>> {
        let profile = self.read()?;
        Ok(self.describe(
            &profile,
            &profile.devices.values().collect::<Vec<_>>(),
            locale,
        ))
    }

    fn update<T>(
        &self,
        change: impl FnOnce(&mut Profile) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let (dir, _lock) = self.lock_profile()?;
        let mut profile = self.read_at(&dir)?;
        let previous = profile.devices.clone();
        let output = change(&mut profile)?;
        let wall = now();
        profile.revoked.retain(|_, expiry| *expiry > wall);
        profile.validate(self.is_isolated())?;
        self.persist(&dir, &profile)?;
        if let Some(dir) = &self.audit_dir {
            let mut count = 0;
            for d in previous
                .values()
                .filter(|d| !profile.devices.contains_key(&d.id))
            {
                audit::device_change(dir, d, "revoke", 0);
                count += 1;
            }
            for d in profile
                .devices
                .values()
                .filter(|d| !previous.contains_key(&d.id))
            {
                audit::device_change(dir, d, "join", count);
            }
        }
        Ok(output)
    }

    pub fn enable(
        &self,
        listener: Listener,
        issue_password: bool,
    ) -> anyhow::Result<Option<String>> {
        self.update(|p| {
            ensure!(
                p.policy
                    .as_ref()
                    .is_none_or(|policy| policy.listener.host_pin == listener.host_pin),
                "Host key changed / 主机密钥已更改"
            );
            if p.policy
                .as_ref()
                .is_none_or(|current| current.listener != listener)
            {
                p.event("enable", listener.at.to_string())?;
                p.policy = Some(Policy {
                    revision: p.generation,
                    listener,
                });
            }
            if p.join_key.is_some() || !issue_password {
                return Ok(None);
            }
            let (key, password) = Key::generate()?;
            p.event("password", String::new())?;
            p.join_key = Some(key);
            Ok(Some(password))
        })
    }
    pub fn rotate_password(&self) -> anyhow::Result<String> {
        let (key, password) = Key::generate()?;
        self.update(|p| {
            ensure!(
                p.policy.is_some(),
                "Run senate setup remote enable / 请运行 senate setup remote enable"
            );
            p.event("password", String::new())?;
            p.join_key = Some(key);
            Ok(password)
        })
    }
    pub fn disable(&self) -> anyhow::Result<()> {
        self.update(|p| {
            for id in p.devices.keys().cloned().collect::<Vec<_>>() {
                p.remove(&id)?;
            }
            p.policy = None;
            p.join_key = None;
            p.event("disable", String::new())
        })
    }
    pub fn set_files(&self, files: bool) -> anyhow::Result<()> {
        self.update(|p| {
            p.keys_in_files = files;
            p.event("key_store", if files { "file" } else { "keychain" }.into())
        })
    }
    pub fn revoke(&self, selector: &str) -> anyhow::Result<()> {
        self.revoke_localized(selector, Locale::default())
    }
    pub fn revoke_localized(&self, selector: &str, locale: Locale) -> anyhow::Result<()> {
        self.update(|p| {
            let matches: Vec<_> = p
                .devices
                .values()
                .filter(|d| {
                    d.name == selector || (selector.len() >= 8 && d.id.starts_with(selector))
                })
                .collect();
            match matches.as_slice() {
                [] => bail!("{}", locale.pick("未找到设备", "Unknown device")),
                [device] => p.remove(&device.id.clone()),
                _ => bail!(
                    "{}\n{}",
                    locale.pick("请指定设备 ID", "Use a device ID"),
                    self.describe(p, &matches, locale).join("\n")
                ),
            }
        })
    }

    pub(crate) fn join(
        &self,
        policy: &Policy,
        binding: &Binding<'_>,
        proof: &[u8; 32],
    ) -> anyhow::Result<(Device, u64, [u8; 32])> {
        self.update(|p| {
            ensure!(
                p.policy.as_ref() == Some(policy) && policy.listener.host_pin == binding.pin,
                "Listener changed"
            );
            let key = p.join_key.clone().context("Join disabled")?;
            binding.verify(&key, None, proof)?;
            ensure!(
                !p.revoked.contains_key(binding.id) && !p.devices.contains_key(binding.id),
                "Device key unavailable"
            );
            let previous: Vec<_> = p
                .devices
                .values()
                .filter(|d| d.name == binding.name && p.kind(d) == binding.kind)
                .map(|d| d.id.clone())
                .collect();
            let count = previous.len() as u64;
            for id in previous {
                p.remove(&id)?;
            }
            let device = Device {
                id: binding.id.into(),
                name: binding.name.into(),
                scopes: binding.kind.scopes(),
                expires: None,
                deadline: now(),
            };
            p.kinds.insert(device.id.clone(), binding.kind);
            p.devices.insert(device.id.clone(), device.clone());
            p.event(
                "join",
                format!(
                    "{} {} {} {count}",
                    device.name,
                    binding.kind.label(),
                    device.id
                ),
            )?;
            Ok((device, count, binding.proof(&key, Some(count))))
        })
    }

    pub(in crate::remote) fn fixture_grant(&self, device: Device) -> anyhow::Result<()> {
        ensure!(
            cfg!(debug_assertions) && self.is_isolated(),
            "isolated fixture required"
        );
        self.update(|profile| {
            profile.event("enroll", device.id.clone())?;
            profile.devices.insert(device.id.clone(), device);
            Ok(())
        })
    }
}

fn missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn create_dir(path: &Path, mode: u32) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    os::dir_mode(&mut builder, mode);
    match builder.create(path) {
        Ok(()) => os::set_path_mode(path, mode),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn verify_node(meta: &fs::Metadata, path: &Path, uid: u32, directory: bool) -> anyhow::Result<()> {
    ensure!(
        os::SUPPORTED,
        "private profiles unavailable on this platform"
    );
    ensure!(
        if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        },
        "remote authority requires trusted ownership and no group or other write access"
    );
    os::verify_private(meta, path, uid)
}

pub(crate) fn verify_system_chain(path: &Path, directory: bool) -> anyhow::Result<()> {
    ensure!(path.is_absolute(), "remote authority path must be absolute");
    verify_node(&fs::symlink_metadata(path)?, path, 0, directory)?;
    for parent in path.ancestors().skip(1) {
        verify_node(&fs::symlink_metadata(parent)?, parent, 0, true)?;
    }
    Ok(())
}

pub fn pin(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn listener_ok(listener: &Listener, isolated: bool) -> bool {
    let ip = listener.at.ip().to_canonical();
    !ip.is_unspecified()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(ip) if ip.is_broadcast())
        && pin(&listener.host_pin)
        && if isolated {
            ip.is_loopback()
        } else {
            listener.at.port() > 0
        }
}

impl Profile {
    pub fn joining(&self) -> bool {
        self.join_key.is_some()
    }
    pub fn kind(&self, d: &Device) -> Kind {
        self.kinds.get(&d.id).copied().unwrap_or(if d.scopes.node {
            Kind::Node
        } else if d.scopes.app_read || d.scopes.app_control || d.scopes.app_speaker {
            Kind::App
        } else {
            Kind::Cli
        })
    }
    pub fn describe(&self, d: &Device) -> String {
        format!("{}  {}  {}", d.name, self.kind(d).label(), &d.id[..16])
    }
    fn event(&mut self, action: &str, subject: String) -> anyhow::Result<()> {
        self.generation = self
            .generation
            .checked_add(1)
            .context("Profile generation exhausted")?;
        self.record_history(now(), action, subject);
        Ok(())
    }
    fn remove(&mut self, id: &str) -> anyhow::Result<()> {
        let device = self.devices.remove(id).context("Unknown device")?;
        self.kinds.remove(id);
        self.revoked
            .insert(id.into(), device.expires.unwrap_or(i64::MAX));
        self.event("revoke", format!("{} {id}", device.name))
    }

    fn validate(&self, isolated: bool) -> anyhow::Result<()> {
        ensure!(
            self.version == VERSION,
            "unsupported remote authority version"
        );
        if let Some(policy) = &self.policy {
            ensure!(
                policy.revision > 0
                    && policy.revision <= self.generation
                    && listener_ok(&policy.listener, isolated),
                "invalid protected listener policy"
            );
        } else {
            ensure!(
                self.devices.is_empty(),
                "device grants without a protected listener policy"
            );
        }
        ensure!(
            self.devices.iter().all(|(id, entry)| id == &entry.id
                && pin(id)
                && canonical_name(&entry.name).is_ok()),
            "invalid protected device grant"
        );
        Ok(())
    }

    fn record_history(&mut self, at: i64, action: &str, subject: String) {
        if self.history.len() >= 128 {
            self.history.remove(0);
        }
        self.history.push(History {
            generation: self.generation,
            at,
            action: action.into(),
            subject,
        });
    }

    pub fn live_devices(self, wall: i64) -> BTreeMap<String, Device> {
        self.devices
            .into_iter()
            .filter(|(_, d)| d.live(wall))
            .collect()
    }
}

/// Opening the store's files: never through a link, never blocking on a
/// FIFO planted in their place; created owner-only.
trait OpenExt {
    fn no_follow(&mut self) -> &mut Self;
    fn private(&mut self) -> &mut Self;
}

impl OpenExt for OpenOptions {
    fn no_follow(&mut self) -> &mut Self {
        os::no_follow(self);
        self
    }

    fn private(&mut self) -> &mut Self {
        os::private(self);
        self
    }
}

/// Verify Unix ownership and permissions.
#[cfg(unix)]
mod os {
    use std::fs::{self, DirBuilder, File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    use anyhow::ensure;

    pub(super) const SUPPORTED: bool = true;

    pub(super) fn no_follow(options: &mut OpenOptions) {
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }

    pub(super) fn private(options: &mut OpenOptions) {
        options.mode(0o600);
    }

    pub(super) fn dir_mode(builder: &mut DirBuilder, mode: u32) {
        builder.mode(mode);
    }

    pub(super) fn set_path_mode(path: &Path, mode: u32) -> io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    pub(super) fn set_mode(file: &File, _path: &Path, mode: u32) -> io::Result<()> {
        file.set_permissions(fs::Permissions::from_mode(mode))
    }

    pub(super) fn owner(meta: &fs::Metadata) -> Option<u32> {
        Some(meta.uid())
    }

    pub(super) fn mode(meta: &fs::Metadata) -> u32 {
        meta.mode()
    }

    pub(super) fn verify_private(
        meta: &fs::Metadata,
        _path: &Path,
        uid: u32,
    ) -> anyhow::Result<()> {
        ensure!(
            owner(meta) == Some(uid) && mode(meta) & 0o022 == 0,
            "remote authority requires trusted ownership and no group or other write access"
        );
        Ok(())
    }

    pub(super) fn sync_dir(dir: &Path) -> io::Result<()> {
        File::open(dir)?.sync_all()
    }

    #[allow(unsafe_code)]
    pub(super) fn current_uid() -> u32 {
        // SAFETY: getuid has no arguments and touches no caller memory.
        unsafe { libc::getuid() }
    }
}

/// User-owned remote authority store on Windows protected by an OwnerOnly SID DACL.
#[cfg(windows)]
#[allow(unsafe_code)]
mod os {
    use std::fs::{self, DirBuilder, File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::Path;

    use anyhow::ensure;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
        GetLengthSid, GetSecurityDescriptorDacl, GetTokenInformation, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, TOKEN_INFORMATION_CLASS,
        TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    pub(super) const SUPPORTED: bool = true;

    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: `self.0` was opened by OpenProcessToken and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    fn check(ok: i32) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn wide_str(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    #[derive(Clone)]
    struct Sid(Vec<u8>);

    impl Sid {
        fn ptr(&self) -> *mut core::ffi::c_void {
            self.0.as_ptr().cast_mut().cast()
        }

        fn string(&self) -> io::Result<String> {
            let mut text: *mut u16 = std::ptr::null_mut();
            // SAFETY: `self.ptr()` is a valid SID copied from GetTokenInformation.
            check(unsafe { ConvertSidToStringSidW(self.ptr(), &mut text) })?;
            let mut len = 0;
            // SAFETY: OS wrote a NUL-terminated UTF-16 string.
            while unsafe { *text.add(len) } != 0 {
                len += 1;
            }
            // SAFETY: `len` code units precede the NUL terminator.
            let value = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
            // SAFETY: allocated by ConvertSidToStringSidW.
            unsafe { LocalFree(text.cast()) };
            Ok(value)
        }
    }

    impl PartialEq for Sid {
        fn eq(&self, other: &Self) -> bool {
            // SAFETY: both are valid SIDs copied from tokens or security descriptors.
            unsafe { EqualSid(self.ptr(), other.ptr()) != 0 }
        }
    }

    fn token_sid(class: TOKEN_INFORMATION_CLASS) -> io::Result<Sid> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: pseudo-handle of the current process requires no closing.
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        let token = Owned(token);
        let mut needed = 0u32;
        // SAFETY: size query with null buffer.
        let ok =
            unsafe { GetTokenInformation(token.0, class, std::ptr::null_mut(), 0, &mut needed) };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                return Err(error);
            }
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: `buffer` holds `needed` bytes.
        check(unsafe {
            GetTokenInformation(
                token.0,
                class,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        })?;
        // SAFETY: `TOKEN_USER.User.Sid` / `TOKEN_OWNER.Owner` points into `buffer`.
        let sid = if class == TokenOwner {
            unsafe { (*buffer.as_ptr().cast::<TOKEN_OWNER>()).Owner }
        } else {
            unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }
        .cast::<u8>();
        // SAFETY: byte 1 counts sub-authorities.
        let len = 8 + 4 * usize::from(unsafe { *sid.add(1) });
        // SAFETY: `len` bytes of the SID lie inside `buffer`.
        Ok(Sid(unsafe { std::slice::from_raw_parts(sid, len) }.to_vec()))
    }

    fn current_user() -> io::Result<Sid> {
        token_sid(TokenUser)
    }

    /// The owner a process gives what it creates: its user, or for an
    /// elevated administrator the Administrators group.
    fn current_default_owner() -> io::Result<Sid> {
        token_sid(TokenOwner)
    }

    pub(super) struct OwnerOnly {
        descriptor: PSECURITY_DESCRIPTOR,
        owner: Option<Sid>,
    }

    impl OwnerOnly {
        pub(super) fn from_sddl(sddl: &str) -> io::Result<Self> {
            let sddl = wide_str(sddl);
            let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: NUL-terminated SDDL string; descriptor freed on drop.
            check(unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    std::ptr::null_mut(),
                )
            })?;
            Ok(Self {
                descriptor,
                owner: None,
            })
        }

        pub(super) fn current() -> io::Result<Self> {
            let user = current_user()?;
            let mut security = Self::from_sddl(&format!("D:P(A;OICI;GA;;;{})", user.string()?))?;
            security.owner = Some(user);
            Ok(security)
        }

        fn dacl(&self) -> io::Result<*mut ACL> {
            let (mut present, mut defaulted) = (0, 0);
            let mut dacl: *mut ACL = std::ptr::null_mut();
            // SAFETY: `self.descriptor` is a valid security descriptor.
            check(unsafe {
                GetSecurityDescriptorDacl(self.descriptor, &mut present, &mut dacl, &mut defaulted)
            })?;
            if present == 0 || dacl.is_null() {
                return Err(io::Error::other("owner-only descriptor has no DACL"));
            }
            Ok(dacl)
        }

        pub(super) fn apply(&self, path: &Path) -> io::Result<()> {
            let dacl = self.dacl()?;
            let path = wide_path(path);
            let mut info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
            let owner = match &self.owner {
                Some(owner) => {
                    info |= OWNER_SECURITY_INFORMATION;
                    owner.ptr()
                }
                None => std::ptr::null_mut(),
            };
            // SAFETY: `path` is NUL-terminated and `dacl`/`owner` live inside `self`.
            let status = unsafe {
                SetNamedSecurityInfoW(
                    path.as_ptr(),
                    SE_FILE_OBJECT,
                    info,
                    owner,
                    std::ptr::null_mut(),
                    dacl,
                    std::ptr::null(),
                )
            };
            if status == 0 {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(status as i32))
            }
        }
    }

    impl Drop for OwnerOnly {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe { LocalFree(self.descriptor) };
        }
    }

    fn file_owner(path: &Path) -> io::Result<Sid> {
        let wide = wide_path(path);
        let mut owner: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated; descriptor freed below.
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // SAFETY: `owner` points to a valid SID inside `descriptor`.
        let len = unsafe { GetLengthSid(owner) } as usize;
        // SAFETY: `len` bytes of the SID are readable.
        let sid = Sid(unsafe { std::slice::from_raw_parts(owner.cast::<u8>(), len) }.to_vec());
        // SAFETY: allocated by GetNamedSecurityInfoW.
        unsafe { LocalFree(descriptor) };
        Ok(sid)
    }

    pub(super) fn admits_only_me(path: &Path) -> io::Result<bool> {
        const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
        let me = current_user()?;
        let wide = wide_path(path);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated; descriptor freed below.
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let mut only_me = !dacl.is_null();
        if only_me {
            // SAFETY: `dacl` points inside `descriptor`.
            let count = unsafe { (*dacl).AceCount };
            for index in 0..u32::from(count) {
                let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
                // SAFETY: `index` is below `count`.
                if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
                    only_me = false;
                    break;
                }
                // SAFETY: every ACE begins with `ACE_HEADER`.
                let header = unsafe { &*ace.cast::<ACE_HEADER>() };
                if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
                    if header.AceType == 1 {
                        continue;
                    }
                    only_me = false;
                    break;
                }
                // SAFETY: `ACCESS_ALLOWED_ACE.SidStart` begins the SID.
                let sid = unsafe {
                    (&raw const (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast::<u8>()
                };
                // SAFETY: byte 1 of a SID counts sub-authorities.
                let len = 8 + 4 * usize::from(unsafe { *sid.add(1) });
                // SAFETY: the SID lies inside `ace`.
                let sid = Sid(unsafe { std::slice::from_raw_parts(sid, len) }.to_vec());
                if sid != me {
                    only_me = false;
                    break;
                }
            }
        }
        // SAFETY: allocated by GetNamedSecurityInfoW.
        unsafe { LocalFree(descriptor) };
        Ok(only_me)
    }

    pub(super) fn no_follow(options: &mut OpenOptions) {
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    pub(super) fn private(_options: &mut OpenOptions) {}

    pub(super) fn dir_mode(_builder: &mut DirBuilder, _mode: u32) {}

    pub(super) fn set_path_mode(path: &Path, _mode: u32) -> io::Result<()> {
        OwnerOnly::current()?.apply(path)
    }

    pub(super) fn set_mode(_file: &File, path: &Path, _mode: u32) -> io::Result<()> {
        OwnerOnly::current()?.apply(path)
    }

    pub(super) fn verify_private(
        _meta: &fs::Metadata,
        path: &Path,
        _uid: u32,
    ) -> anyhow::Result<()> {
        let owner = file_owner(path)?;
        ensure!(
            (owner == current_user()? || owner == current_default_owner()?)
                && admits_only_me(path)?,
            "remote authority requires an OwnerOnly SID DACL with no other user access"
        );
        Ok(())
    }

    pub(super) fn sync_dir(_dir: &Path) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn current_uid() -> u32 {
        0
    }
}

/// Without ownership checks every check fails closed, so no remote
/// device is ever authorized and setup refuses to run.
#[cfg(all(not(unix), not(windows)))]
mod os {
    use std::fs::{self, DirBuilder, File, OpenOptions};
    use std::io;
    use std::path::Path;

    const UNSUPPORTED: &str = "remote authority is not supported on this platform";

    pub(super) const SUPPORTED: bool = false;

    pub(super) fn no_follow(_: &mut OpenOptions) {}

    pub(super) fn private(_: &mut OpenOptions) {}

    pub(super) fn dir_mode(_: &mut DirBuilder, _: u32) {}

    pub(super) fn set_path_mode(_: &Path, _: u32) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED))
    }

    pub(super) fn set_mode(_: &File, _: &Path, _: u32) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED))
    }

    pub(super) fn mode(_: &fs::Metadata) -> u32 {
        0o7777
    }

    pub(super) fn verify_private(_: &fs::Metadata, _: &Path, _: u32) -> anyhow::Result<()> {
        anyhow::bail!(UNSUPPORTED)
    }

    pub(super) fn sync_dir(_: &Path) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED))
    }

    pub(super) fn current_uid() -> u32 {
        u32::MAX
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn check_user_store(dir: &Path) -> anyhow::Result<()> {
        let store = Store::user_owned(dir);
        store.read_at(&store.directory(false)?)?;
        Ok(())
    }

    #[test]
    fn app_scopes_are_optional_on_the_wire() -> anyhow::Result<()> {
        // A grant written before the app scopes still parses, and one
        // without them is written the old way.
        let old: Scopes = serde_json::from_str(r#"{"watch":true,"attach":false}"#)?;
        assert_eq!(old.bits(), 1);
        assert_eq!(
            serde_json::to_string(&old)?,
            r#"{"watch":true,"attach":false}"#
        );
        assert!(
            serde_json::from_str::<Scopes>(r#"{"watch":true,"attach":false,"admin":true}"#)
                .is_err()
        );
        let app = Scopes {
            app_read: true,
            app_speaker: true,
            ..old
        };
        assert_eq!(app.bits(), 0b10101);
        assert!(app.describe().contains("app_speaker=true"));
        assert!(!old.describe().contains("app_"));
        Ok(())
    }
    #[test]
    fn the_node_scope_leaves_older_grants_unchanged() -> anyhow::Result<()> {
        // Without the node scope a grant reads and writes as it
        // did before the scope existed.
        let old: Scopes = serde_json::from_str(r#"{"watch":true,"attach":true,"app_read":true}"#)?;
        assert!(!old.node);
        assert_eq!(old.bits(), 0b00111);
        assert_eq!(
            serde_json::to_string(&old)?,
            r#"{"watch":true,"attach":true,"app_read":true}"#
        );
        assert!(!old.describe().contains("node"));
        let node = Scopes { node: true, ..old };
        assert_eq!(node.bits(), 0b100111);
        assert!(serde_json::to_string(&node)?.contains(r#""node":true"#));
        assert!(node.describe().ends_with(", node=true"));
        let parsed: Scopes = serde_json::from_str(&serde_json::to_string(&node)?)?;
        assert_eq!(parsed, node);
        Ok(())
    }
    #[cfg(all(not(unix), not(windows)))]
    #[test]
    fn remote_authority_fails_closed_without_unix_or_windows_ownership() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store::isolated(root.path());
        assert!(store.directory(true).is_err());
        assert!(store.read().is_err());

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_authority_directory_and_profile_are_refused() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let store = Store::isolated(root.path());
        symlink(other.path(), &store.dir)?;
        assert!(store.read().is_err());
        fs::remove_file(&store.dir)?;
        let dir = store.directory(true)?;
        let victim = other.path().join("victim");
        fs::write(&victim, serde_json::to_vec(&Profile::default())?)?;
        symlink(&victim, store.profile_path(&dir))?;
        assert!(store.read().is_err());
        Ok(())
    }

    #[test]
    fn a_profile_without_the_key_store_choice_keeps_its_form() -> anyhow::Result<()> {
        // As every earlier helper wrote it, and as this one still writes it
        // unless the person chose files: no `keys_in_files` field.
        let old = serde_json::json!({
            "version": VERSION, "generation": 3, "policy": null, "devices": {},
        "approved":{"old":1},"failures":{"old":{}},
            "history": [{"generation": 3, "at": 1, "action": "disable", "subject": ""}],
        });
        let profile: Profile = serde_json::from_value(old)?;
        assert!(!profile.keys_in_files);
        let written = serde_json::to_value(&profile)?;
        assert!(written.get("approved").is_none() && written.get("failures").is_none());
        assert!(written.get("keys_in_files").is_none(), "{written}");
        let chosen = serde_json::to_value(Profile {
            keys_in_files: true,
            ..profile
        })?;
        assert_eq!(chosen["keys_in_files"], true);
        Ok(())
    }

    fn listener() -> anyhow::Result<Listener> {
        Ok(Listener {
            at: "127.0.0.1:9443".parse()?,
            host_pin: "a".repeat(64),
        })
    }

    #[cfg(unix)]
    #[test]
    fn denied_import_leaves_no_receipt_until_explicit_enable() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let old = Store::isolated(root.path());
        old.enable(listener()?, false)?;
        let path = old.profile_path(old.dir());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;
        let store = Store::user_owned(&root.path().join("store"));
        let marker = root.path().join("remote-authority-initialized");
        let result = store.initialize(|| old.matching_profile(&listener()?.host_pin));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        // Privileged test runners can still read a file with no mode bits.
        if os::current_uid() != 0 {
            let error = result.unwrap_err();
            assert_eq!(error.downcast_ref::<UnreadableLegacy>().unwrap().0, path);
            assert!(!marker.exists());
            assert!(!store.profile_path(store.dir()).exists());
            store.initialize(|| Ok(None))?;
            store.enable(listener()?, true)?;
            assert!(marker.exists());
            assert!(store.read()?.devices.is_empty());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn import_is_bound_to_the_host_and_survives_interruption_and_deletion() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let old = Store::isolated(root.path());
        old.enable(listener()?, false)?;
        let mut profile = old.read()?;
        let mut device = grant(Some(now() + 60), now() + 10);
        device.scopes.attach = false;
        profile.devices.insert(device.id.clone(), device);
        profile.revoked.insert("c".repeat(64), i64::MAX);
        profile.keys_in_files = true;
        old.persist(&old.directory(true)?, &profile)?;
        assert!(old.matching_profile("different")?.is_none());
        let store = Store::user_owned(&root.path().join("store"));
        let marker = root.path().join("remote-authority-initialized");
        store.initialize(|| old.matching_profile(&listener()?.host_pin))?;
        assert_eq!(
            serde_json::to_value(store.read()?)?,
            serde_json::to_value(profile)?
        );
        for (path, mode) in [
            (store.dir.clone(), 0o700),
            (store.profile_path(&store.dir), 0o600),
        ] {
            assert_eq!(path.metadata()?.permissions().mode() & 0o777, mode);
        }
        fs::remove_file(&marker)?;
        store.initialize(|| panic!("existing profile must win"))?;
        assert!(marker.exists());
        fs::remove_dir_all(&store.dir)?;
        store.initialize(|| panic!("receipt must prevent import"))?;
        assert!(store.read()?.devices.is_empty());
        assert!(store.read()?.policy.is_none());
        Ok(())
    }

    #[test]
    fn join_retires_three_legacy_nodes_in_one_write_and_audits_each_change() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        // Audit files must be private. On Windows they inherit that from the directory.
        let audit_dir = dir.path().join("remote");
        crate::remote::create_private_dir(&audit_dir)?;
        let store = Store::isolated(dir.path()).with_audit(audit_dir.clone());
        let password = store.enable(listener()?, true)?.unwrap();
        let mut profile = store.read()?;
        let key = profile.join_key.clone().unwrap();
        let old = profile.policy.clone().unwrap();
        for c in ['a', 'b', 'c'] {
            let mut d = grant(None, now());
            d.id = c.to_string().repeat(64);
            d.name = "fixture".into();
            d.scopes.node = true;
            profile.devices.insert(d.id.clone(), d);
        }
        store.persist(store.dir(), &profile)?;
        let id = "d".repeat(64);
        let binding = Binding {
            pin: &old.listener.host_pin,
            id: &id,
            name: "fixture",
            kind: Kind::Node,
            exporter: [0; 32],
        };
        let failed = store.join(&old, &binding, &[0; 32]);
        assert!(failed.is_err());
        assert_eq!(store.read()?.devices.len(), 3);
        let (_, count, _) = store.join(&old, &binding, &binding.proof(&key, None))?;
        assert_eq!(count, 3);
        let current = store.read()?;
        assert_eq!(current.devices.len(), 1);
        assert_eq!(current.revoked.len(), 3);
        assert!(current.devices.contains_key(&id));
        let audit = fs::read_to_string(audit_dir.join("audit-important.jsonl"))?;
        assert_eq!(audit.lines().count(), 4);
        let encoded = serde_json::to_string(&key)?;
        for output in [
            audit,
            format!("{current:?}"),
            serde_json::to_string(&current.history)?,
        ] {
            assert!(!output.contains(&password));
            assert!(!output.contains(&encoded));
        }
        store.disable()?;
        let disabled = store.read()?;
        assert!(disabled.devices.is_empty() && !disabled.joining() && disabled.policy.is_none());
        assert!(
            store
                .join(&old, &binding, &binding.proof(&key, None))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn user_owned_store_supports_lan_listener_crud_and_history() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let store_dir = root.path().join("remote-authority");
        let store = Store::user_owned(&store_dir);
        assert!(store.is_user_owned());
        assert!(check_user_store(&store_dir).is_err());

        let lan = Listener {
            at: "192.168.1.42:9443".parse()?,
            host_pin: "a".repeat(64),
        };
        store.enable(lan.clone(), false)?;
        check_user_store(&store_dir)?;
        let profile = store.read()?;
        assert_eq!(
            profile.policy.as_ref().map(|p| p.listener.clone()),
            Some(lan)
        );

        let device = Device {
            id: "b".repeat(64),
            name: "mac-laptop".into(),
            scopes: Scopes {
                watch: true,
                attach: true,
                ..Default::default()
            },
            expires: Some(now() + 120),
            deadline: now() + 60,
        };
        store.update(|p| {
            p.devices.insert(device.id.clone(), device.clone());
            p.event("enroll", device.id.clone())
        })?;
        assert_eq!(store.read()?.devices.get(&device.id), Some(&device));

        store.revoke(&device.id)?;
        assert!(store.read()?.devices.is_empty());

        store.disable()?;
        let final_profile = store.read()?;
        assert!(final_profile.policy.is_none());
        let actions: Vec<&str> = final_profile
            .history
            .iter()
            .map(|h| h.action.as_str())
            .collect();
        assert_eq!(actions, ["enable", "enroll", "revoke", "disable"]);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_user_owned_store_enforces_owner_only_sid_dacl() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let store_dir = root.path().join("remote-authority");
        let store = Store::user_owned(&store_dir);
        let lan = Listener {
            at: "10.0.0.8:9443".parse()?,
            host_pin: "a".repeat(64),
        };
        store.enable(lan.clone(), false)?;
        assert!(os::admits_only_me(&store_dir)?);
        let profile_path = store.profile_path(&store_dir);
        assert!(os::admits_only_me(&profile_path)?);
        check_user_store(&store_dir)?;

        // Granting Everyone (WD) access must cause DACL verification to fail closed.
        os::OwnerOnly::from_sddl("D:(A;;GA;;;WD)")?.apply(&profile_path)?;
        assert!(!os::admits_only_me(&profile_path)?);
        assert!(store.read().is_err());
        assert!(check_user_store(&store_dir).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn authority_rejects_untrusted_modes() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir()?;
        let store = Store::isolated(root.path());
        let dir = store.directory(true)?;
        let path = store.profile_path(&dir);
        fs::write(&path, serde_json::to_vec(&Profile::default())?)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
        assert!(store.read().is_err());
        assert!(
            verify_node(
                &fs::metadata(&path)?,
                &path,
                store.owner.wrapping_add(1),
                false
            )
            .is_err()
        );

        Ok(())
    }

    fn grant(expires: Option<i64>, deadline: i64) -> Device {
        Device {
            id: "b".repeat(64),
            name: "mac-studio".into(),
            scopes: Scopes {
                watch: true,
                attach: true,
                app_read: true,
                app_control: true,
                app_speaker: true,
                node: false,
            },
            expires,
            deadline,
        }
    }

    #[test]
    fn permanent_grants_are_left_out_on_the_wire_and_expiring_ones_unchanged() -> anyhow::Result<()>
    {
        let expiring = grant(Some(1_750_000_000), 1_749_999_990);
        let json = serde_json::to_string(&expiring)?;
        assert!(json.contains(r#""expires":1750000000"#));
        assert_eq!(serde_json::from_str::<Device>(&json)?, expiring);
        let permanent = grant(None, 1_749_999_990);
        let json = serde_json::to_string(&permanent)?;
        assert!(!json.contains("expires"));
        assert_eq!(serde_json::from_str::<Device>(&json)?, permanent);
        assert!(permanent.live(i64::MAX - 1));
        assert!(!permanent.expired(i64::MAX));
        assert_eq!(permanent.remaining(0), None);
        assert!(permanent.expiry_text().starts_with("never"));
        assert!(!expiring.live(1_750_000_000));
        assert!(expiring.expired(1_750_000_000));
        assert!(expiring.live(1_749_999_999));
        // An expiring grant further out than the longest validity is refused.
        assert!(!expiring.live(1_750_000_000 - MAX_VALID_SECS as i64 - 1));
        Ok(())
    }

    #[test]
    fn device_rows_share_the_local_clock_and_show_missing_connections() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store::isolated(root.path()).with_audit(root.path().into());
        store.enable(listener()?, false)?;
        let a = grant(None, now());
        let mut b = a.clone();
        b.id = "c".repeat(64);
        store.fixture_grant(a.clone())?;
        store.fixture_grant(b)?;
        let time = chrono::Local::now();
        let row = serde_json::json!({"action":"connect","at":time,"device":a.id});
        fs::write(root.path().join("audit.jsonl"), serde_json::to_vec(&row)?)?;
        let lines = store.devices(Locale::En)?;
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("Last connected"));
        assert!(
            lines
                .iter()
                .any(|line| line.ends_with(&time.format("%Y-%m-%d %H:%M").to_string()))
        );
        assert!(lines.iter().any(|line| line.ends_with("never")));
        let error = store
            .revoke_localized(&a.name, Locale::Zh)
            .unwrap_err()
            .to_string();
        assert!(error.contains("最后连接") && error.contains("从未"));
        Ok(())
    }

    #[test]
    fn writes_prune_only_expired_revocations() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store::isolated(root.path());
        let mut p = Profile::default();
        p.revoked.insert("a".repeat(64), now() - 1);
        p.revoked.insert("b".repeat(64), i64::MAX);
        store.persist(&store.directory(true)?, &p)?;
        store.set_files(true)?;
        assert_eq!(
            store.read()?.revoked,
            BTreeMap::from([("b".repeat(64), i64::MAX)])
        );
        Ok(())
    }
}
