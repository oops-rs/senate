//! A build with the `fake-keychain` feature whose process never called
//! `keychain::use_fake()`: what `senate` and `senated` are when `cargo test
//! --workspace` unifies the feature into them. Each Keychain call must
//! fail: never reach the login Keychain, never succeed in memory.

use senate_keystore::{Store, create, delete, migrate, read, read_to_move};

#[test]
fn without_use_fake_every_keychain_call_is_refused() -> anyhow::Result<()> {
    let id = uuid::Uuid::new_v4().to_string();
    let refused = |result: anyhow::Result<()>| -> anyhow::Result<()> {
        let error = format!("{:#}", result.expect_err("a Keychain call succeeded"));
        assert!(error.contains("fake-keychain"), "{error}");
        Ok(())
    };
    refused(create(Store::Keychain, &id, b"secret"))?;
    refused(read(Store::Keychain, &id).map(drop))?;
    refused(read_to_move(Store::Keychain, &id).map(drop))?;
    refused(delete(Store::Keychain, &id).map(drop))?;

    // A move into the Keychain stops before its commit: the file and the
    // reference stay as they were.
    let dir = tempfile::tempdir()?;
    #[cfg(windows)]
    agentamer::win::OwnerOnly::current()?.apply(dir.path())?;
    let file = Store::File(dir.path());
    create(file, &id, b"secret")?;
    let mut committed = false;
    refused(
        migrate(file, Store::Keychain, &id, b"secret", || {
            committed = true;
            Ok(())
        })
        .map(drop),
    )?;
    assert!(!committed);
    assert_eq!(read(file, &id)?, b"secret");
    assert!(!senate_keystore::keychain::holds(&id));
    Ok(())
}
