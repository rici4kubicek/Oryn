//! What is remembered for a server, and how passwords leave the file of an old Oryn. All is in one
//! test, as the data folder is the same for the whole process. The keychain is one in memory.

use std::any::Any;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use keyring_core::api::{CredentialApi, CredentialStoreApi};
use keyring_core::{mock, Credential, Entry, Error};
use oryn_core::services::remote::keychain::{Keychain, Secrets};
use oryn_core::services::remote::profile::{load_profiles, Protocol, RemoteProfile};
use serde_json::{json, Value};

fn server(user: &str, protocol: Protocol, port: u16) -> RemoteProfile {
    RemoteProfile {
        username: user.into(),
        host: "box.example".into(),
        protocol,
        port,
        ..RemoteProfile::default()
    }
}

fn password(text: &str) -> Secrets {
    let mut secrets = Secrets::default();
    secrets.password = Some(text.into());
    secrets
}

fn old(id: &str, user: &str, password: &str) -> Value {
    json!({
        "id": id, "name": id, "protocol": "Sftp", "host": "Box.Example", "port": 22,
        "username": user, "auth_type": "Password", "password": password, "colour": "of a newer one"
    })
}

fn written(file: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

/// Has the next use of every item that is there fail.
fn lock_up(store: &mock::Store) {
    for item in store.inner.lock().unwrap().get_mut() {
        item.set_error(Error::NoStorageAccess("locked".into()));
    }
}

/// A keychain that says yes to everything and keeps nothing.
#[derive(Debug)]
struct Sieve;

impl CredentialStoreApi for Sieve {
    fn vendor(&self) -> String {
        String::new()
    }

    fn id(&self) -> String {
        String::new()
    }

    fn build(
        &self,
        _: &str,
        _: &str,
        _: Option<&HashMap<&str, &str>>,
    ) -> keyring_core::Result<Entry> {
        Ok(Entry::new_with_credential(Arc::new(Sieve)))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl CredentialApi for Sieve {
    fn set_secret(&self, _: &[u8]) -> keyring_core::Result<()> {
        Ok(())
    }

    fn get_secret(&self) -> keyring_core::Result<Vec<u8>> {
        Err(Error::NoEntry)
    }

    fn delete_credential(&self) -> keyring_core::Result<()> {
        Ok(())
    }

    fn get_credential(&self) -> keyring_core::Result<Option<Arc<Credential>>> {
        Ok(None)
    }

    fn get_specifiers(&self) -> Option<(String, String)> {
        None
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[test]
fn passwords_are_bound_to_their_server_and_leave_the_old_file_only_for_the_keychain() {
    let data = tempfile::tempdir().unwrap();
    std::env::set_var("ORYN_DATA_DIR", data.path());
    let store = mock::Store::new().unwrap();
    let keychain = Keychain::of_test(store.clone());

    let me = server("me", Protocol::Ftps, 21);
    keychain.add(&me, &password("one")).unwrap();
    let others = [
        server("you", Protocol::Ftps, 21),
        server("me", Protocol::Ftp, 21),
        server("me", Protocol::Ftps, 2121),
        RemoteProfile {
            host: "box.example.org".into(),
            ..me.clone()
        },
    ];
    for other in &others {
        assert!(keychain.read(other).unwrap().is_empty());
        assert_eq!(keychain.forget(other), (None, None));
    }
    let mut passphrase = Secrets::default();
    passphrase
        .passphrases
        .insert("/keys/id_rsa".into(), "sesame".into());
    keychain.add(&me, &passphrase).unwrap();
    let both = keychain.read(&me).unwrap();
    assert_eq!(both.password.as_deref(), Some("one"));
    assert_eq!(both.passphrases, passphrase.passphrases);
    // Only the password that is there goes, and the item with the last secret.
    let nothing = Secrets::default();
    keychain.replace(&me, Some("two"), &nothing).unwrap();
    assert!(keychain.read(&me).unwrap() == both);
    keychain.replace(&me, Some("one"), &nothing).unwrap();
    assert!(keychain.read(&me).unwrap() == passphrase);
    assert_eq!(keychain.forget(&me), (None, None));
    let item = store.build("Oryn", "ftps://me@box.example:21", None);
    let item = item.unwrap();
    keychain.add(&me, &password("one")).unwrap();
    keychain.replace(&me, Some("one"), &nothing).unwrap();
    assert!(matches!(item.get_password(), Err(Error::NoEntry)));

    // What Oryn cannot read stays until the user forgets it.
    for text in [
        "not from Oryn",
        r#"{"password":"one","from":"a newer one"}"#,
    ] {
        item.set_password(text).unwrap();
        let why = "The keychain of the system does not take it.";
        assert_eq!(keychain.add(&me, &password("two")).unwrap_err(), why);
        assert!(keychain.read(&me).is_err_and(|found| found == why));
        assert_eq!(item.get_password().unwrap(), text);
        assert_eq!(keychain.forget(&me), (None, None));
        assert!(keychain.read(&me).unwrap().is_empty());
    }

    // Nothing was written into a file by all that.
    let file = data.path().join("remote_profiles.json");
    assert!(!file.exists());

    let mut with_key = old("key", "key", "");
    with_key["key_path"] = json!("/keys/id_rsa");
    with_key["passphrase"] = json!("sesame");
    let mut newer = old("newer", "me", "other");
    newer["protocol"] = json!("Scp");
    // Nothing says which key this one is for.
    let mut without_key = old("lone", "lone", "");
    without_key["passphrase"] = json!("sesame");
    let all = json!([
        old("a", "a", "hunter2"),
        old("b", "b", "swordfish"),
        with_key,
        newer,
        without_key
    ]);
    std::fs::write(&file, serde_json::to_vec(&all).unwrap()).unwrap();

    // Without a keychain all stays as it is. In a test the one of the system is none.
    assert!(Keychain::of_system().take_over().is_err());
    assert!(Keychain::of_test(Arc::new(Sieve)).take_over().is_err());
    assert_eq!(written(&file), all);

    // One item is locked, and another one was remembered since.
    let b = server("b", Protocol::Sftp, 22);
    keychain.add(&b, &password("newer")).unwrap();
    let a = server("a", Protocol::Sftp, 22);
    assert!(keychain.read(&a).unwrap().is_empty());
    lock_up(&store);
    assert!(keychain.read(&b).is_err());
    assert!(keychain.take_over().is_err());
    let found = written(&file);
    assert_eq!(found[0], all[0], "it did not move");
    assert_eq!(found[1], all[1], "the newer one counts");
    assert_eq!(found[2]["passphrase"], Value::Null);
    assert_eq!(found[3], all[3]);
    assert_eq!(found[4], all[4]);
    let key = keychain.read(&server("key", Protocol::Sftp, 22)).unwrap();
    assert_eq!(key.passphrases[Path::new("/keys/id_rsa")], "sesame");
    assert_eq!(key.password, None);

    // The next time it works.
    keychain.take_over().unwrap();
    let moved = keychain.read(&a).unwrap();
    assert_eq!(moved.password.as_deref(), Some("hunter2"));
    let mut rest = all[0].clone();
    rest.as_object_mut().unwrap().remove("password");
    assert_eq!(written(&file)[0], rest, "only the password is gone");
    let newer = keychain.read(&b).unwrap();
    assert_eq!(newer.password.as_deref(), Some("newer"));

    // A password that has led in takes another one out, and nothing else.
    let mut with_both = old("both", "c", "old");
    with_both["key_path"] = json!("/keys/id_rsa");
    with_both["passphrase"] = json!("sesame");
    let mut elsewhere = [
        old("d", "d", "old"),
        old("e", "c", "old"),
        old("f", "c", "old"),
    ];
    elsewhere[1]["port"] = json!(2222);
    elsewhere[2]["protocol"] = json!("Ftps");
    let [d, e, f] = elsewhere;
    let before = written(&file);
    let listed = json!([d, with_both, e, f, old("same", "c", "right"), all[3]]);
    std::fs::write(&file, serde_json::to_vec(&listed).unwrap()).unwrap();
    let c = server("c", Protocol::Sftp, 22);
    Keychain::of_system().clear_outdated(&c, "right");
    let mut rest = listed.clone();
    rest[1].as_object_mut().unwrap().remove("password");
    assert_eq!(written(&file), rest);
    // Nothing is written when nothing has to go.
    let bytes = std::fs::read(&file).unwrap();
    let compact = serde_json::to_vec(&rest).unwrap();
    std::fs::write(&file, &compact).unwrap();
    assert_ne!(bytes, compact);
    Keychain::of_system().clear_outdated(&c, "right");
    assert_eq!(std::fs::read(&file).unwrap(), compact);
    std::fs::write(&file, serde_json::to_vec(&before).unwrap()).unwrap();

    // To forget a server takes the old password out too, even one that could not move.
    let (why, in_file) = Keychain::of_system().forget(&b);
    assert_eq!(in_file, None);
    assert!(why.is_some_and(|why| why.contains("cannot be used now")));
    assert_eq!(written(&file)[1].get("password"), None);
    assert_eq!(keychain.forget(&b), (None, None));
    assert!(keychain.read(&b).unwrap().is_empty());
    assert_eq!(load_profiles().unwrap().len(), 4);
    assert_eq!(written(&file)[3], all[3]);

    // A damaged file is no reason to lose what is in it.
    std::fs::write(&file, "[{ not whole").unwrap();
    assert!(keychain.take_over().is_err());
    let (left, in_file) = keychain.forget(&b);
    assert!(left.is_none() && in_file.is_some());
    keychain.clear_outdated(&b, "right");
    assert_eq!(std::fs::read(&file).unwrap(), b"[{ not whole");
}
