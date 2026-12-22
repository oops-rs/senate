//! Where a remote identity's private key lives: the macOS Keychain (service
//! [`SERVICE`], the key id as the account) or `key-<id>.json` in the
//! private remote state directory. Plain synchronous calls, no logging and
//! no network.
//!
//! The `fake-keychain` feature (tests only) compiles an in-memory Keychain
//! in place of the real one. A build that unifies it into a binary (`cargo
//! test --workspace` builds `senate` and `senated` with it) must not lose
//! keys: until a test calls [`keychain::use_fake`], every Keychain call
//! fails, so such a binary neither reaches the login Keychain nor keeps a
//! key in memory that vanishes on exit.

pub mod private;

#[cfg(all(target_os = "macos", any(test, feature = "fake-keychain")))]
use security_framework as _;

use std::path::Path;

use anyhow::{Context, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

/// The Keychain service: part of the persisted credential lookup,
/// independent of the GUI bundle identifier and the signed daemon's.
pub const SERVICE: &str = "dev.senate.remote";

/// What adding a Keychain item found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Added {
    // Only a Keychain, real or fake, adds an item.
    #[cfg_attr(
        not(any(target_os = "macos", test, feature = "fake-keychain")),
        expect(dead_code)
    )]
    New,
    /// An item for this account was already there; it is unchanged.
    Exists,
}

/// Where one key is.
#[derive(Clone, Copy, Debug)]
pub enum Store<'a> {
    /// The login Keychain (macOS only).
    Keychain,
    /// `key-<id>.json` in this private directory.
    File(&'a Path),
}

/// Which kind of store: for a person's choice of where new keys go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Keychain,
    File,
}

impl Kind {
    /// Keychain on macOS, file elsewhere.
    pub fn platform_default() -> Self {
        if keychain_available() {
            Self::Keychain
        } else {
            Self::File
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keychain => "keychain",
            Self::File => "file",
        }
    }

    pub fn store(self, dir: &Path) -> Store<'_> {
        match self {
            Self::Keychain => Store::Keychain,
            Self::File => Store::File(dir),
        }
    }
}

/// Whether this platform has a Keychain to hold keys.
pub fn keychain_available() -> bool {
    cfg!(target_os = "macos")
}

/// The file that holds key `id` in directory `dir`.
pub fn key_path(dir: &Path, id: &str) -> std::path::PathBuf {
    dir.join(format!("key-{id}.json"))
}

fn valid(id: &str) -> anyhow::Result<()> {
    ensure!(uuid::Uuid::parse_str(id).is_ok(), "invalid key reference");
    Ok(())
}

/// Store a new key. Never replaces one: a key file and a Keychain item are
/// both created only where none is.
pub fn create(store: Store<'_>, id: &str, secret: &[u8]) -> anyhow::Result<()> {
    valid(id)?;
    match store {
        Store::Keychain => match keychain::add(id, secret)? {
            Added::New => Ok(()),
            Added::Exists => bail!("a Keychain item for remote key {id} already exists"),
        },
        Store::File(dir) => private::save_new(&key_path(dir, id), &URL_SAFE_NO_PAD.encode(secret)),
    }
}

/// Read a key without any user interaction: a Keychain item that would
/// need a prompt is an error, as is a key file that is not private.
pub fn read(store: Store<'_>, id: &str) -> anyhow::Result<Vec<u8>> {
    valid(id)?;
    match store {
        Store::Keychain => keychain::read(id),
        Store::File(dir) => read_file(dir, id),
    }
}

fn read_file(dir: &Path, id: &str) -> anyhow::Result<Vec<u8>> {
    let encoded: String = private::read(&key_path(dir, id))?;
    Ok(URL_SAFE_NO_PAD.decode(encoded)?)
}

/// Remove a key; whether it was there.
pub fn delete(store: Store<'_>, id: &str) -> anyhow::Result<bool> {
    valid(id)?;
    match store {
        Store::Keychain => keychain::delete(id),
        Store::File(dir) => match std::fs::remove_file(key_path(dir, id)) {
            Ok(()) => {
                sync_dir(dir)?;
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        },
    }
}

/// Read a key to move it: the one read that may show the Keychain's
/// password prompt. A locked Keychain (an SSH login) or a denied prompt is
/// an error.
pub fn read_to_move(store: Store<'_>, id: &str) -> anyhow::Result<Vec<u8>> {
    valid(id)?;
    match store {
        Store::Keychain => keychain::read_allowing_prompt(id),
        Store::File(dir) => read_file(dir, id),
    }
}

/// Move key `id`, whose bytes the caller has read (and checked) already,
/// from `from` to `to` without changing it:
///
/// 1. write it to `to`, or find the same bytes there from an earlier,
///    interrupted run, and read it back;
/// 2. `commit`: the caller points its reference at `to`;
/// 3. delete it from `from`.
///
/// An interruption before 2 leaves the reference on `from`, which still
/// holds the key; after 2, the reference names `to`, which does. A
/// different key already at `to` is an error and nothing changes. Returns
/// whether 3 removed the old copy; an error there leaves the moved key in
/// use and the old copy behind. A Keychain item is added, never updated:
/// one already there must hold the same bytes, so neither its data nor its
/// access list changes.
pub fn migrate(
    from: Store<'_>,
    to: Store<'_>,
    id: &str,
    secret: &[u8],
    commit: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<anyhow::Result<bool>> {
    valid(id)?;
    match to {
        Store::File(dir) => {
            match read_file(dir, id) {
                Ok(existing) => {
                    ensure!(
                        existing == secret,
                        "{} holds a different key; move it aside and run again",
                        key_path(dir, id).display()
                    );
                }
                Err(_) if !key_path(dir, id).exists() => {
                    create(to, id, secret)?;
                }
                Err(error) => return Err(error),
            }
            sync_dir(dir)?;
        }
        Store::Keychain => {
            if keychain::add(id, secret)? == Added::Exists {
                // Left by an interrupted run, or anything else: only the
                // same bytes count, and an item is never overwritten.
                let existing = keychain::read(id).with_context(|| {
                    format!(
                        "a Keychain item for remote key {id} already exists and cannot be read; remove it in Keychain Access (service {SERVICE}) and run again"
                    )
                })?;
                ensure!(
                    existing == secret,
                    "the Keychain already holds a different key for remote key {id}; remove it in Keychain Access (service {SERVICE}) and run again"
                );
            }
        }
    }
    ensure!(
        read(to, id).context("read the moved key back")? == secret,
        "the moved key did not read back unchanged"
    );
    commit()?;
    Ok(delete(from, id))
}

/// Make the directory entry of a file just created or removed durable.
fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(all(target_os = "macos", not(any(test, feature = "fake-keychain"))))]
mod keychain {
    use super::{Added, SERVICE};
    use anyhow::{Context, bail};
    use security_framework::passwords;

    const NOT_FOUND: i32 = -25300;
    const DUPLICATE: i32 = -25299;

    // An existing credential may be inaccessible after an ad-hoc signature
    // changes. Do not prompt, export it to disk, or silently generate a
    // different identity.
    pub(super) fn read(account: &str) -> anyhow::Result<Vec<u8>> {
        use security_framework::item::{ItemClass, ItemSearchOptions, SearchResult};
        let mut results = ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(SERVICE)
            .account(account)
            .skip_authenticated_items(true)
            .load_data(true)
            .search()
            .context("remote key unavailable without Keychain interaction")?;
        match results.pop() {
            Some(SearchResult::Data(bytes)) => Ok(bytes),
            _ => bail!("remote key unavailable without Keychain interaction"),
        }
    }

    pub(super) fn read_allowing_prompt(account: &str) -> anyhow::Result<Vec<u8>> {
        passwords::get_generic_password(SERVICE, account).map_err(|error| {
            anyhow::anyhow!(
                "the Keychain did not release remote key {account} ({error}); run this in the Mac's own login session (not over SSH) and allow access, or forget the pairing and pair again"
            )
        })
    }

    // Never `set_generic_password`: on a duplicate it updates the item in
    // place, keeping whatever access list it had.
    pub(super) fn add(account: &str, secret: &[u8]) -> anyhow::Result<Added> {
        use security_framework::item::{ItemAddOptions, ItemAddValue, ItemClass};
        let added = ItemAddOptions::new(ItemAddValue::Data {
            class: ItemClass::generic_password(),
            data: core_foundation::data::CFData::from_buffer(secret),
        })
        .set_service(SERVICE)
        .set_account_name(account)
        .add();
        match added {
            Ok(()) => Ok(Added::New),
            Err(error) if error.code() == DUPLICATE => Ok(Added::Exists),
            Err(error) => Err(error).context("store remote private key in macOS Keychain"),
        }
    }

    pub(super) fn delete(account: &str) -> anyhow::Result<bool> {
        match passwords::delete_generic_password(SERVICE, account) {
            Ok(()) => Ok(true),
            Err(error) if error.code() == NOT_FOUND => Ok(false),
            Err(error) => Err(error).context("delete remote key from macOS Keychain"),
        }
    }
}

#[cfg(all(not(target_os = "macos"), not(any(test, feature = "fake-keychain"))))]
mod keychain {
    use super::Added;
    use anyhow::bail;

    pub(super) fn read(_: &str) -> anyhow::Result<Vec<u8>> {
        bail!("this key is in a macOS Keychain")
    }

    pub(super) fn read_allowing_prompt(_: &str) -> anyhow::Result<Vec<u8>> {
        bail!("this key is in a macOS Keychain")
    }

    pub(super) fn add(_: &str, _: &[u8]) -> anyhow::Result<Added> {
        bail!("there is no macOS Keychain here")
    }

    pub(super) fn delete(_: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
}

/// The Keychain tests see: an in-memory map that counts every call per
/// account, and can refuse an account as a locked or denied Keychain
/// would. Until [`use_fake`] is called in this process, every call fails:
/// a binary built with the feature neither reaches the login Keychain nor
/// keeps a key in memory only.
#[cfg(any(test, feature = "fake-keychain"))]
pub mod keychain {
    use super::{Added, SERVICE};
    use anyhow::{bail, ensure};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct Item {
        secret: Option<Vec<u8>>,
        denied: bool,
        calls: usize,
    }

    static READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Logical reads in this process, including prompt-capable calls.
    pub fn read_count() -> usize {
        READS.load(Ordering::Relaxed)
    }

    static ITEMS: Mutex<BTreeMap<String, Item>> = Mutex::new(BTreeMap::new());
    static ON: AtomicBool = AtomicBool::new(false);

    /// Let this process's Keychain calls reach the in-memory Keychain.
    /// Only tests call it.
    pub fn use_fake() {
        ON.store(true, Ordering::SeqCst);
    }

    fn with<T>(
        account: &str,
        count: bool,
        f: impl FnOnce(&mut Item) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        ensure!(
            ON.load(Ordering::SeqCst),
            "this build has the test Keychain (senate-keystore feature fake-keychain) and refuses Keychain access; use a build without it (cargo build -p senated, not a test build)"
        );
        let mut items = ITEMS.lock().unwrap_or_else(|error| error.into_inner());
        let item = items.entry(account.to_owned()).or_default();
        if count {
            item.calls += 1;
        }
        f(item)
    }

    pub(super) fn read(account: &str) -> anyhow::Result<Vec<u8>> {
        READS.fetch_add(1, Ordering::Relaxed);
        with(account, true, |item| {
            ensure!(
                !item.denied,
                "remote key unavailable without Keychain interaction"
            );
            item.secret.clone().ok_or_else(|| {
                anyhow::anyhow!("remote key unavailable without Keychain interaction")
            })
        })
    }

    pub(super) fn read_allowing_prompt(account: &str) -> anyhow::Result<Vec<u8>> {
        READS.fetch_add(1, Ordering::Relaxed);
        with(account, true, |item| match (&item.secret, item.denied) {
            (Some(secret), false) => Ok(secret.clone()),
            _ => bail!(
                "the Keychain did not release remote key {account}; run this in the Mac's own login session (not over SSH) and allow access, or forget the pairing and pair again"
            ),
        })
    }

    pub(super) fn add(account: &str, secret: &[u8]) -> anyhow::Result<Added> {
        let _ = SERVICE;
        with(account, true, |item| {
            ensure!(!item.denied, "Keychain write refused");
            if item.secret.is_some() {
                return Ok(Added::Exists);
            }
            item.secret = Some(secret.to_vec());
            Ok(Added::New)
        })
    }

    pub(super) fn delete(account: &str) -> anyhow::Result<bool> {
        with(account, true, |item| {
            ensure!(!item.denied, "Keychain delete refused");
            Ok(item.secret.take().is_some())
        })
    }

    /// Put an item, as an earlier version would have, without counting.
    pub fn put(account: &str, secret: &[u8]) {
        let _ = with(account, false, |item| {
            item.secret = Some(secret.to_vec());
            Ok(())
        });
    }

    /// Refuse every later call for `account`.
    pub fn deny(account: &str) {
        let _ = with(account, false, |item| {
            item.denied = true;
            Ok(())
        });
    }

    pub fn holds(account: &str) -> bool {
        with(account, false, |item| Ok(item.secret.is_some())).unwrap_or(false)
    }

    /// How many calls reached the Keychain for `account`.
    pub fn calls(account: &str) -> usize {
        with(account, false, |item| Ok(item.calls)).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn private_dir() -> anyhow::Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        #[cfg(windows)]
        agentamer::win::OwnerOnly::current()?.apply(dir.path())?;
        Ok(dir)
    }

    #[test]
    fn migrate_resumes_after_each_step_without_changing_the_key() -> anyhow::Result<()> {
        keychain::use_fake();
        let dir = private_dir()?;
        let to = Store::File(dir.path());
        let id = new_id();
        keychain::put(&id, b"secret");

        // Interrupted after the file was written: the next run finds it.
        let crash = migrate(Store::Keychain, to, &id, b"secret", || {
            anyhow::bail!("crash")
        });
        assert!(crash.is_err());
        assert!(keychain::holds(&id), "the source stays until the commit");
        assert_eq!(read(to, &id)?, b"secret");
        let mut committed = false;
        let removed = migrate(Store::Keychain, to, &id, b"secret", || {
            committed = true;
            Ok(())
        })??;
        assert!(committed && removed && !keychain::holds(&id));
        assert_eq!(read(to, &id)?, b"secret");

        // A different key already at the destination is never replaced.
        let other = new_id();
        keychain::put(&other, b"one");
        create(to, &other, b"two")?;
        let refused = migrate(Store::Keychain, to, &other, b"one", || Ok(()));
        assert!(refused.is_err());
        assert!(keychain::holds(&other));
        assert_eq!(read(to, &other)?, b"two");
        Ok(())
    }

    #[test]
    fn a_denied_keychain_read_is_an_error_and_counts_as_a_call() {
        keychain::use_fake();
        let id = new_id();
        keychain::put(&id, b"secret");
        keychain::deny(&id);
        assert!(read(Store::Keychain, &id).is_err());
        assert!(read_to_move(Store::Keychain, &id).is_err());
        assert_eq!(keychain::calls(&id), 2);
    }

    #[test]
    fn a_move_into_the_keychain_never_overwrites_an_item() -> anyhow::Result<()> {
        keychain::use_fake();
        let dir = private_dir()?;
        let from = Store::File(dir.path());

        let id = new_id();
        create(from, &id, b"mine")?;
        keychain::put(&id, b"theirs");
        let refused = migrate(from, Store::Keychain, &id, b"mine", || Ok(()));
        assert!(format!("{:#}", refused.unwrap_err()).contains("different key"));
        assert_eq!(read(Store::Keychain, &id)?, b"theirs");
        assert_eq!(read(from, &id)?, b"mine");

        // The same bytes from an interrupted run are the key itself.
        let resumed = new_id();
        create(from, &resumed, b"same")?;
        keychain::put(&resumed, b"same");
        assert!(migrate(from, Store::Keychain, &resumed, b"same", || Ok(
            ()
        ))??);
        assert!(!key_path(dir.path(), &resumed).exists());
        assert!(create(Store::Keychain, &resumed, b"other").is_err());
        assert_eq!(read(Store::Keychain, &resumed)?, b"same");
        Ok(())
    }
}
