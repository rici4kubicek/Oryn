//! Passwords and passphrases that the user has Oryn remember. They are in the keychain of the
//! system: the login keychain of macOS, the Credential Manager of Windows, or what answers as the
//! Secret Service on Linux. Without one nothing is remembered, and nothing goes into a file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use keyring_core::{CredentialStore, Entry, Error};
use oryn_words::tr;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use super::profile::{self, RemoteProfile};

/// The name of Oryn in the keychain. A build to try things out can have another one, set while it
/// is built, so that it does not touch what is remembered for the real one.
const OTHER_NAME: Option<&str> = option_env!("ORYN_KEYCHAIN_NAME");

/// Tests never reach what the user has in the keychain of the system or in the file of an old Oryn.
const IN_TEST: bool = cfg!(any(test, feature = "test-support"));

/// What is remembered for one server and the user there. It is one item in the keychain, so that the
/// system asks only once, and so that nothing stays behind when the server is forgotten. An item
/// with anything else in it, such as from a newer Oryn, is not read, as writing it would lose that.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Secrets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// The passphrase of each key file.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub passphrases: BTreeMap<PathBuf, String>,
}

impl Secrets {
    pub fn is_empty(&self) -> bool {
        self.password.is_none() && self.passphrases.is_empty()
    }

    /// Takes over what `newer` has.
    pub fn add(&mut self, newer: &Secrets) {
        if newer.password.is_some() {
            self.password.zeroize();
            self.password.clone_from(&newer.password);
        }
        for (key, passphrase) in &newer.passphrases {
            let old = self.passphrases.insert(key.clone(), passphrase.clone());
            drop(old.map(Zeroizing::new));
        }
    }
}

impl Drop for Secrets {
    fn drop(&mut self) {
        self.password.zeroize();
        self.passphrases.values_mut().for_each(Zeroize::zeroize);
    }
}

type Open = Box<dyn Fn() -> keyring_core::Result<Arc<CredentialStore>> + Send + Sync>;

/// The keychain. The system may ask the user before it answers, so each call can take long.
pub struct Keychain {
    /// Opens it, which is done each time. On Linux that is a talk with another program, which may
    /// not be there, or may be there later.
    open: Open,
}

impl Keychain {
    /// The one of the system. Tests get one that refuses everything.
    pub fn of_system() -> Keychain {
        Keychain {
            open: if IN_TEST {
                Box::new(|| Err(Error::NoDefaultStore))
            } else {
                Box::new(open)
            },
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn of_test(store: Arc<CredentialStore>) -> Keychain {
        Keychain {
            open: Box::new(move || Ok(store.clone())),
        }
    }

    /// What is remembered for the protocol, user, host and port of `server`, and for no other.
    pub fn read(&self, server: &RemoteProfile) -> Result<Secrets, String> {
        read(&self.item(server)?)
    }

    /// Remembers these secrets besides the ones that are there, and reads them back.
    pub fn add(&self, server: &RemoteProfile, newer: &Secrets) -> Result<(), String> {
        self.replace(server, None, newer)
    }

    /// Takes out the password `old`, if that is the one that is there, and then adds `newer`.
    pub fn replace(
        &self,
        server: &RemoteProfile,
        old: Option<&str>,
        newer: &Secrets,
    ) -> Result<(), String> {
        let item = self.item(server)?;
        let mut all = read(&item)?;
        if old.is_some() && all.password.as_deref() == old {
            all.password.zeroize();
            all.password = None;
        }
        all.add(newer);
        if all.is_empty() {
            return delete(&item);
        }
        // A key file may have a name that is no text.
        let text = serde_json::to_string(&all).map_err(|_| unfit())?;
        let text = Zeroizing::new(text);
        item.set_password(&text).map_err(|error| why(&error))?;
        if read(&item)? == all {
            Ok(())
        } else {
            Err(unfit())
        }
    }

    /// Takes all out that is remembered for the server, also what an old Oryn wrote into its file.
    /// Says why the keychain may still have it, and why that file may.
    pub fn forget(&self, server: &RemoteProfile) -> (Option<String>, Option<String>) {
        let deleted = self.item(server).and_then(|item| delete(&item));
        let account = account(server);
        let cleared = old_secrets().and_then(|old| {
            let mut same = old.into_iter().filter(|old| self::account(old) == account);
            same.try_for_each(clear)
        });
        (
            deleted.err(),
            cleared.err().map(|error| format!("{error:#}")),
        )
    }

    /// Takes the password that an old Oryn wrote for the server out of its file, if another one,
    /// `password`, has led in since. The same one stays there until [`Keychain::take_over`] has moved
    /// it. What fails is tried again after the next login. The keychain itself is not asked.
    pub fn clear_outdated(&self, server: &RemoteProfile, password: &str) {
        let account = account(server);
        let cleared = old_secrets().and_then(|old| {
            let is_outdated = |old: &RemoteProfile| {
                let text = old.password.as_deref().unwrap_or_default();
                !text.is_empty() && text != password && self::account(old) == account
            };
            old.into_iter().filter(is_outdated).try_for_each(|mut old| {
                old.password.zeroize();
                old.password = None;
                profile::save_profile(old).map(drop)
            })
        });
        // The error may quote the file.
        if cleared.is_err() {
            tracing::warn!("an outdated password of an old Oryn may still be in its file");
        }
    }

    /// Moves the passwords and passphrases that Oryn up to 0.0.22 wrote as plain text into the
    /// keychain. One is taken out of the file only when it can be read from the keychain.
    pub fn take_over(&self) -> Result<(), String> {
        let mut result = Ok(());
        for old in old_secrets().map_err(|error| format!("{error:#}"))? {
            if let Err(why) = self.take_over_one(old) {
                tracing::warn!("a password of an old Oryn stays in its file for now");
                result = Err(why);
            }
        }
        result
    }

    fn take_over_one(&self, mut old: RemoteProfile) -> Result<(), String> {
        let kept = self.read(&old)?;
        // What the user had Oryn remember since is newer, so the old one stays where it is.
        let fits = |old: &str, kept: Option<&String>| {
            !old.is_empty() && kept.is_none_or(|kept| kept == old)
        };
        let mut moves = Secrets::default();
        if (old.password.as_ref()).is_some_and(|old| fits(old, kept.password.as_ref())) {
            moves.password = old.password.take();
        }
        if let Some(key) = old.key_path.as_deref().map(whole) {
            let fits = |old: &String| fits(old, kept.passphrases.get(&key));
            if let Some(passphrase) = old.passphrase.take_if(|old| fits(old)) {
                moves.passphrases.insert(key, passphrase);
            }
        } else if old.passphrase.as_ref().is_some_and(|old| !old.is_empty()) {
            tracing::warn!("a passphrase of an old Oryn stays in its file, as it has no key file");
        }
        if moves.is_empty() {
            return Ok(());
        }
        self.add(&old, &moves)?;
        profile::save_profile(old).map_err(|error| format!("{error:#}"))?;
        Ok(())
    }

    fn item(&self, server: &RemoteProfile) -> Result<Entry, String> {
        let name = OTHER_NAME.unwrap_or("Oryn");
        let store = (self.open)().map_err(|error| why(&error))?;
        // On Windows it would follow the user to other computers of a company.
        #[cfg(windows)]
        let here = std::collections::HashMap::from([("persistence", "Local")]);
        #[cfg(windows)]
        let here = (!IN_TEST).then_some(&here);
        #[cfg(not(windows))]
        let here = None;
        (store.build(name, &account(server), here)).map_err(|error| why(&error))
    }
}

#[cfg(target_os = "macos")]
fn open() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(apple_native_keyring_store::keychain::Store::new()?)
}

#[cfg(windows)]
fn open() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(windows_native_keyring_store::Store::new()?)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn open() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(zbus_secret_service_keyring_store::Store::new()?)
}

fn read(item: &Entry) -> Result<Secrets, String> {
    match item.get_password().map(Zeroizing::new) {
        // What is wrong with the text is not said, as that may quote it.
        Ok(text) => serde_json::from_str(&text).map_err(|_| unfit()),
        Err(Error::NoEntry) => Ok(Secrets::default()),
        Err(error) => Err(why(&error)),
    }
}

fn delete(item: &Entry) -> Result<(), String> {
    match item.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(error) => Err(why(&error)),
    }
}

/// The server and the user as the name of an item. No two servers have the same one.
fn account(server: &RemoteProfile) -> String {
    let scheme = server.protocol.label().to_lowercase();
    let mut host = server.host.to_lowercase();
    if host.contains(':') {
        host = format!("[{host}]");
    }
    let user = if cfg!(windows) {
        without_case(&server.username)
    } else {
        server.username.clone()
    };
    format!("{scheme}://{user}@{host}:{}", server.port)
}

/// The user with every letter encoded that may have a capital or a small one beside it, except for
/// `a` to `z`. Windows takes two names of items for the same when only their case differs, but
/// `Me` and `me` can be two users.
fn without_case(user: &str) -> String {
    let mut name = String::new();
    for c in user.chars() {
        if c.is_ascii_uppercase() || !c.is_ascii() || c == '%' {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                name += &format!("%{byte:02X}");
            }
        } else {
            name.push(c);
        }
    }
    name
}

/// Why nothing is remembered. What the library says is not shown or logged, as some of its errors
/// hold the secret.
fn why(error: &Error) -> String {
    match error {
        Error::TooLong(..) | Error::BadEncoding(_) | Error::BadDataFormat(..) => unfit(),
        _ => {
            tr!("The keychain of the system cannot be used now, or Oryn is not allowed to use it.")
                .into()
        }
    }
}

fn unfit() -> String {
    tr!("The keychain of the system does not take it.").into()
}

/// The servers in the file of an old Oryn that have a secret there. Tests and a build to try things
/// out look only into a folder of their own.
fn old_secrets() -> Result<Vec<RemoteProfile>> {
    if (IN_TEST || OTHER_NAME.is_some()) && std::env::var_os("ORYN_DATA_DIR").is_none() {
        return Ok(Vec::new());
    }
    let mut servers = profile::load_profiles()?;
    let has = |secret: &Option<String>| secret.as_ref().is_some_and(|secret| !secret.is_empty());
    servers.retain(|server| has(&server.password) || has(&server.passphrase));
    Ok(servers)
}

/// Takes the secrets of a server out of that file.
fn clear(mut server: RemoteProfile) -> Result<()> {
    server.password.zeroize();
    server.passphrase.zeroize();
    (server.password, server.passphrase) = (None, None);
    profile::save_profile(server).map(drop)
}

/// The path of a key file, which the old window took with `~/` too.
fn whole(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(below), Some(home)) => home.join(below),
        _ => Path::new(path).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_two_users_have_the_same_item_when_case_does_not_count() {
        assert_eq!(without_case("me-2@work"), "me-2@work");
        assert_eq!(without_case("Me"), "%4De");
        let users = ["me", "Me", "ME", "%4De", "%4de", "é", "É"];
        let named = |name: fn(&str) -> String| {
            let names = users.iter().map(|user| name(user).to_lowercase());
            names.collect::<std::collections::HashSet<_>>().len()
        };
        assert_eq!(named(without_case), users.len());
        if cfg!(windows) {
            let item = |user: &str| {
                account(&RemoteProfile {
                    username: user.into(),
                    ..RemoteProfile::default()
                })
            };
            assert_eq!(named(item), users.len());
        }
    }
}
