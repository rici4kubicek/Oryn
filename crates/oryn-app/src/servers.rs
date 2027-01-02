//! Folders on servers for the window, only to look at. What the user says about a server is kept in
//! memory until Oryn quits. A password or a passphrase goes into the keychain of the system when the
//! user wants it remembered, and never into a file. A key that the user trusts goes into
//! known_hosts, as with ssh.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use oryn_core::plain_error::plain_error;
use oryn_core::services::remote::keychain::{Keychain, Secrets};
use oryn_core::services::remote::ops::{RemoteEntry, list_entries};
use oryn_core::services::remote::profile::{self, RemoteProfile};
use oryn_core::services::remote::session::{Passphrases, RemoteSession, is_known, is_lost};
use oryn_core::services::remote::{ConnectError, LoginFailure, words};
use oryn_ui::host::{ForgetServer, Left, Visit};
use oryn_ui::{Call, FarFile, FarFolder, Hurdle, Keep, Protocol, Question, Reply, Server};
use oryn_words::tr;

/// How long the links of a folder are looked at, to tell those that lead to a folder. Each takes a
/// round trip. The others are shown as files.
const LINKS: Duration = Duration::from_secs(2);

/// How often a call that waits for another one looks whether somebody still waits for it.
const LOOK: Duration = Duration::from_millis(100);

/// Reads folders on servers, and forgets the password for one. The keys of the user and known_hosts
/// are in the folder `ssh`. Passwords that an old Oryn left in a file move to the keychain now.
pub fn servers(ssh: PathBuf, keychain: Keychain) -> (Visit, ForgetServer) {
    let servers = Arc::new(Servers::new(ssh, keychain));
    let moving = servers.clone();
    std::thread::spawn(move || {
        // What cannot move stays where it is until the next start.
        let keychain = &moving.keychain;
        let keychain = keychain.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = keychain.take_over();
    });
    let forgetting = servers.clone();
    (
        Arc::new(move |call, stop| servers.visit(call, stop)),
        Arc::new(move |server| forgetting.forget(server)),
    )
}

struct Servers {
    ssh: PathBuf,
    /// Taken before `known`, and never while that is held: the system may ask the user for leave.
    keychain: Mutex<Keychain>,
    known: Mutex<HashMap<Server, Known>>,
    /// Tells that a [`Trial`] is over.
    tried: Condvar,
}

/// A login with a password that has not led in yet. The others at that server wait until this is
/// dropped, so that a wrong one is sent only once: servers lock those out who are wrong too often.
struct Trial<'a> {
    servers: &'a Servers,
    server: &'a Server,
}

impl Drop for Trial<'_> {
    fn drop(&mut self) {
        if let Some(known) = self.servers.known().get_mut(self.server) {
            known.on_trial = false;
        }
        self.servers.tried.notify_all();
    }
}

/// What Oryn knows of a server and the user there.
#[derive(Default)]
struct Known {
    said: Said,
    /// How often someone got in.
    logins: u32,
    /// Whether there is a [`Trial`].
    on_trial: bool,
    /// A connection that nobody uses at this moment.
    idle: Option<RemoteSession>,
    /// What the keychain has for it and was not tried yet, or why it cannot be asked.
    kept: Option<Result<Secrets, String>>,
    /// What was tried of that.
    recalled: Secrets,
    /// Whether the user has trusted a key of the server since the password in the keychain led in.
    /// It goes out only after a yes of the user then.
    hesitates: bool,
    /// Whether the password in the keychain was tried and did not lead in. It goes out once more
    /// only after a yes of the user too.
    failed: bool,
    /// Whether another one has led in after that, so that the one in the keychain goes.
    outdated: bool,
    /// How often the keychain was asked.
    looks: u32,
    /// What led in and goes into the keychain.
    unsaved: Secrets,
    /// Why that did not go there, until a folder opens that says it.
    trouble: Option<String>,
    /// The password that led in last, until another one is taken out of the file of an old Oryn.
    right: Option<String>,
}

/// What the user has said.
#[derive(Clone, Default)]
struct Said {
    /// The fingerprint of the key to trust.
    trusts: Option<String>,
    password: Option<String>,
    /// Whether the password has led in.
    proven: bool,
    passphrases: Passphrases,
    /// Whether the user wants the password remembered.
    remembers: bool,
    /// The keys whose passphrase the user wants remembered.
    remembered_keys: HashSet<PathBuf>,
    /// How often the user had Oryn forget the server before. A connection from before that is not
    /// kept.
    forgotten: u32,
}

impl Servers {
    fn new(ssh: PathBuf, keychain: Keychain) -> Servers {
        Servers {
            ssh,
            keychain: Mutex::new(keychain),
            known: Mutex::default(),
            tried: Condvar::new(),
        }
    }

    fn visit(&self, call: &Call, stop: &AtomicBool) -> Result<FarFolder, Hurdle> {
        if let Some(reply) = &call.reply {
            let mut known = self.known();
            known.entry(call.server.clone()).or_default().take(reply);
        }
        let idle = self
            .known()
            .get_mut(&call.server)
            .and_then(|known| Some((known.idle.take()?, known.said.forgotten)));
        let mut was_idle = idle.is_some();
        let (mut session, mut forgotten) = match idle {
            Some(idle) => idle,
            None => self.session(&call.server, stop)?,
        };
        self.remember(&call.server, stop);
        self.clear_outdated(&call.server);
        let folder = loop {
            if stop.load(Ordering::Relaxed) {
                self.keep(&call.server, session, forgotten);
                return Err(nobody_waits());
            }
            let folder = read(&session, &call.path, stop);
            let lost = folder.as_ref().is_err_and(is_lost);
            if !(was_idle && lost) {
                break folder;
            }
            // Servers hang up when nothing is asked of them for a while.
            was_idle = false;
            (session, forgotten) = self.session(&call.server, stop)?;
        };
        if let Err(error) = &folder
            && is_lost(error)
        {
            return Err(Hurdle::Failed(tr!(
                "The connection to {server} was lost. Open the folder again to connect again. {why}",
                server = call.server.host,
                why = plain_error(&words(error)),
            )));
        }
        self.keep(&call.server, session, forgotten);
        match folder {
            Ok(folder) => {
                let mut all = self.known();
                let trouble = all.get_mut(&call.server).and_then(|it| it.trouble.take());
                Ok(FarFolder { trouble, ..folder })
            }
            Err(error) => Err(Hurdle::Failed(plain_error(&words(&error)))),
        }
    }

    /// A new connection, and how often the server had been forgotten when it began.
    fn session(&self, server: &Server, stop: &AtomicBool) -> Result<(RemoteSession, u32), Hurdle> {
        let mut again = true;
        loop {
            // Dropped after the lock below, which it takes too.
            let (said, looks, logins, _trial) = self.said(server, stop)?;
            let profile = profile(server, &said);
            let session =
                RemoteSession::connect_as_usual(&profile, &self.ssh, &said.passphrases, stop);
            let is_known = said.trusts.is_some() && is_known(&profile, &self.ssh);
            let mut all = self.known();
            let known = all.entry(server.clone()).or_default();
            if is_known && known.said.trusts == said.trusts {
                known.said.trusts = None;
            }
            let hurdle = match session {
                Ok(session) => {
                    known.led_in(&said);
                    return Ok((session, said.forgotten));
                }
                // What was said has not been tried, so it stays.
                Err(error) if error.is_given_up() => return Err(nobody_waits()),
                Err(error) => hurdle(&error),
            };
            known.drop_failed(&hurdle, &said);
            // Another folder of this server got in meanwhile, so the answer may be known by now.
            let answered = matches!(hurdle, Hurdle::Ask(_)) && known.logins != logins;
            if again && answered {
                again = false;
                continue;
            }
            drop(all);
            self.answer(server, hurdle, &said, looks, stop)?;
        }
    }

    /// Answers a question about the server with what the keychain has. That is tried once, and then
    /// the user is asked. The server has shown its key by now.
    fn answer(
        &self,
        server: &Server,
        hurdle: Hurdle,
        tried: &Said,
        looks: u32,
        stop: &AtomicBool,
    ) -> Result<(), Hurdle> {
        let (wrong, key) = match &hurdle {
            Hurdle::Ask(Question::Password { wrong, .. }) => (*wrong, None),
            Hurdle::Ask(Question::Passphrase { wrong, key, .. }) => (*wrong, Some(key.clone())),
            _ => return Err(hurdle),
        };
        // Nothing is asked when the user has said it for another folder meanwhile.
        let newer = (self.known().get(server))
            .is_some_and(|known| !wrong && known.has_newer(tried, key.as_deref()));
        if newer {
            return Ok(());
        }
        if !wrong {
            let keychain = self.keychain(stop)?;
            // Another folder of this server may have asked it meanwhile.
            let asks = self
                .known()
                .get(server)
                .is_none_or(|known| known.looks == looks && !matches!(known.kept, Some(Ok(_))));
            if asks {
                let found = keychain.read(&profile(server, &Said::default()));
                let mut all = self.known();
                let known = all.entry(server.clone()).or_default();
                known.looks += 1;
                known.kept = Some(found);
            }
        }
        let mut all = self.known();
        let known = all.entry(server.clone()).or_default();
        let plain = server.protocol == Protocol::Ftp;
        match known.use_kept(tried, wrong, key.as_deref(), plain) {
            None => Ok(()),
            Some(keep) => Err(Hurdle::Ask(match key {
                None => Question::Password { wrong, keep },
                Some(key) => Question::Passphrase { key, wrong, keep },
            })),
        }
    }

    /// Puts into the keychain what has led in and is to be remembered, or keeps why it cannot. A
    /// password there that did not lead in goes as soon as another one has. When that fails, it is
    /// tried again after the next login.
    fn remember(&self, server: &Server, stop: &AtomicBool) {
        let waits = |known: &Known| !known.unsaved.is_empty() || known.outdated;
        if !self.known().get(server).is_some_and(waits) {
            return;
        }
        // It waits for the next folder when the user gives up.
        let Ok(keychain) = self.keychain(stop) else {
            return;
        };
        let (new, old) = {
            let mut all = self.known();
            let Some(known) = all.get_mut(server) else {
                return;
            };
            let mut old = Secrets::default();
            if std::mem::take(&mut known.outdated) {
                old.password.clone_from(&known.recalled.password);
            }
            (std::mem::take(&mut known.unsaved), old)
        };
        if new.is_empty() && old.is_empty() {
            return;
        }
        let item = profile(server, &Said::default());
        let saved = keychain.replace(&item, old.password.as_deref(), &new);
        let has_gone = new.password.is_some() || old.password.is_some();
        let mut all = self.known();
        let Some(known) = all.get_mut(server) else {
            return;
        };
        if saved.is_ok() && has_gone {
            // The one in the keychain is in use now, or there is none.
            known.recalled.password.clone_from(&new.password);
            known.failed = false;
            if let Some(Ok(kept)) = &mut known.kept {
                kept.password = None;
            }
        }
        // Nobody asked for the old one to go, so nobody need know that it did not.
        if !new.is_empty() {
            known.trouble = saved.err();
        }
    }

    /// Takes an older password than the one that has led in out of the file of an old Oryn. The lock
    /// of the keychain keeps the move of that file away. Nobody waits for it here: the next folder
    /// tries again.
    fn clear_outdated(&self, server: &Server) {
        let keychain = match self.keychain.try_lock() {
            Ok(keychain) => keychain,
            Err(TryLockError::Poisoned(keychain)) => keychain.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        let right = (self.known().get_mut(server)).and_then(|known| known.right.take());
        if let Some(right) = right {
            keychain.clear_outdated(&profile(server, &Said::default()), &right);
        }
    }

    /// Forgets what the user said about the server, here and in the keychain.
    fn forget(&self, server: &Server) -> Left {
        let keychain = self.keychain.lock();
        let keychain = keychain.unwrap_or_else(PoisonError::into_inner);
        let idle = self.known().get_mut(server).and_then(|known| {
            known.said = Said {
                forgotten: known.said.forgotten + 1,
                ..Said::default()
            };
            known.unsaved = Secrets::default();
            known.trouble = None;
            known.right = None;
            known.recalled = Secrets::default();
            known.kept = None;
            (known.hesitates, known.failed, known.outdated) = (false, false, false);
            known.idle.take()
        });
        // To close one may take a while.
        drop(idle);
        let (keychain, file) = keychain.forget(&profile(server, &Said::default()));
        Left { keychain, file }
    }

    /// The keychain, once nobody else waits for an answer of it.
    fn keychain(&self, stop: &AtomicBool) -> Result<MutexGuard<'_, Keychain>, Hurdle> {
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(nobody_waits());
            }
            match self.keychain.try_lock() {
                Ok(keychain) => return Ok(keychain),
                Err(TryLockError::Poisoned(keychain)) => return Ok(keychain.into_inner()),
                Err(TryLockError::WouldBlock) => std::thread::sleep(LOOK),
            }
        }
    }

    /// What the user has said about the server, how often the keychain was asked about it and how
    /// often someone got in there, once nobody else tries a password.
    fn said<'a>(
        &'a self,
        server: &'a Server,
        stop: &AtomicBool,
    ) -> Result<(Said, u32, u32, Option<Trial<'a>>), Hurdle> {
        let mut all = self.known();
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(nobody_waits());
            }
            let known = all.entry(server.clone()).or_default();
            if !known.on_trial {
                known.on_trial = known.said.password.is_some() && !known.said.proven;
                let trial = known.on_trial.then(|| Trial {
                    servers: self,
                    server,
                });
                return Ok((known.said.clone(), known.looks, known.logins, trial));
            }
            let woken = self.tried.wait_timeout(all, LOOK);
            all = woken.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    fn known(&self) -> MutexGuard<'_, HashMap<Server, Known>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps the connection for the next folder, unless the user had Oryn forget the server since.
    fn keep(&self, server: &Server, session: RemoteSession, forgotten: u32) {
        let mut all = self.known();
        let known = all.entry(server.clone()).or_default();
        let old = if known.said.forgotten == forgotten {
            known.idle.replace(session)
        } else {
            Some(session)
        };
        drop(all);
        // To close one may take a while.
        drop(old);
    }
}

/// What the window asks or says about it.
fn hurdle(error: &ConnectError) -> Hurdle {
    match error {
        ConnectError::UnknownHost(key) => Hurdle::Ask(Question::NewKey {
            kind: key.kind.clone(),
            fingerprint: key.fingerprint.clone(),
        }),
        ConnectError::ChangedKey { .. } | ConnectError::RevokedKey { .. } => {
            Hurdle::Ask(Question::BadKey(error.to_string()))
        }
        ConnectError::Login {
            why,
            key,
            takes_password,
            ..
        } => match (why, key) {
            (LoginFailure::PasswordNeeded, _) if *takes_password => asks_password(false),
            (LoginFailure::PasswordRefused, _) if *takes_password => asks_password(true),
            (LoginFailure::PassphraseNeeded, Some(key)) => Hurdle::Ask(Question::Passphrase {
                key: key.clone(),
                wrong: false,
                keep: Keep::Offered,
            }),
            (LoginFailure::PassphraseWrong, Some(key)) => Hurdle::Ask(Question::Passphrase {
                key: key.clone(),
                wrong: true,
                keep: Keep::Offered,
            }),
            _ => failed(error),
        },
        ConnectError::UntrustedServer(_) | ConnectError::Other(_) => failed(error),
    }
}

/// [`Servers::answer`] finds out whether it can be remembered.
fn asks_password(wrong: bool) -> Hurdle {
    let keep = Keep::Offered;
    Hurdle::Ask(Question::Password { wrong, keep })
}

fn profile(server: &Server, said: &Said) -> RemoteProfile {
    RemoteProfile {
        protocol: match server.protocol {
            Protocol::Sftp => profile::Protocol::Sftp,
            Protocol::Ftps => profile::Protocol::Ftps,
            Protocol::Ftp => profile::Protocol::Ftp,
        },
        host: server.host.clone(),
        port: server.port,
        username: server.user.clone(),
        password: said.password.clone(),
        expected_fingerprint: said.trusts.clone(),
        ..RemoteProfile::default()
    }
}

fn nobody_waits() -> Hurdle {
    Hurdle::Failed(tr!("Nobody waits for the connection any more").into())
}

fn failed(error: &ConnectError) -> Hurdle {
    Hurdle::Failed(plain_error(&error.to_string()))
}

impl Known {
    fn take(&mut self, reply: &Reply) {
        match reply {
            Reply::Password { password: None, .. } => {
                self.recall_password();
            }
            reply => {
                if matches!(reply, Reply::Trust(_)) {
                    self.hesitates = true;
                    if self.is_recalled(&self.said.password) {
                        self.said.password = None;
                        self.put_back();
                    }
                }
                self.said.take(reply);
            }
        }
    }

    /// Takes the password that the keychain had, and says whether there was one.
    fn recall_password(&mut self) -> bool {
        let Some(Ok(kept)) = &mut self.kept else {
            return false;
        };
        let Some(password) = kept.password.take() else {
            return false;
        };
        self.recalled.password = Some(password.clone());
        self.said.take_password(password, false);
        true
    }

    /// Whether `password` is the one of the keychain.
    fn is_recalled(&self, password: &Option<String>) -> bool {
        password.is_some() && *password == self.recalled.password
    }

    /// Lets the password of the keychain that was tried be offered once more.
    fn put_back(&mut self) {
        if let Some(Ok(kept)) = &mut self.kept {
            kept.password.clone_from(&self.recalled.password);
        }
    }

    /// Learns from `tried`, which has led in.
    fn led_in(&mut self, tried: &Said) {
        self.logins += 1;
        if self.is_recalled(&tried.password) {
            (self.hesitates, self.failed) = (false, false);
        }
        self.outdated = self.failed && tried.password.is_some();
        // With an empty one the keys were tried.
        let right = tried.password.as_ref().filter(|text| !text.is_empty());
        if right.is_some() {
            self.right = right.cloned();
        }
        self.said.proven |= self.said.password == tried.password;
        let new = self.said.led_in(tried);
        self.unsaved.add(&new);
    }

    /// Forgets what did not work of `tried`, so that it is not sent again. The user may have said
    /// something newer meanwhile, which stays. A password that never led in goes at any failure, as
    /// some servers hang up at a wrong one.
    fn drop_failed(&mut self, hurdle: &Hurdle, tried: &Said) {
        let same = self.said.password == tried.password;
        let proven = tried.proven || (same && self.said.proven);
        let broke_off = matches!(hurdle, Hurdle::Failed(_)) && !proven;
        let refused = matches!(hurdle, Hurdle::Ask(Question::Password { wrong: true, .. }));
        if refused || broke_off {
            if same {
                self.said.password = None;
            }
            if self.is_recalled(&tried.password) {
                self.failed = true;
                if broke_off {
                    self.put_back();
                }
            }
        }
        self.said.drop_failed_passphrases(hurdle, tried);
    }

    /// Whether the user has said a password, or a passphrase of `key`, for another folder since
    /// `tried`.
    fn has_newer(&self, tried: &Said, key: Option<&Path>) -> bool {
        let said = &self.said;
        match key {
            None => said.password.is_some() && said.password != tried.password,
            Some(key) => {
                let passphrase = said.passphrases.get(key);
                passphrase.is_some() && passphrase != tried.passphrases.get(key)
            }
        }
    }

    /// Takes the password, or the passphrase of `key`, from what the keychain had. Says whether the
    /// answer of the user can be remembered if there is none. A password that goes out unencrypted,
    /// `plain`, needs a yes of the user first, and so does one that [`Known::hesitates`] or has
    /// [`Known::failed`].
    fn use_kept(
        &mut self,
        tried: &Said,
        wrong: bool,
        key: Option<&Path>,
        plain: bool,
    ) -> Option<Keep> {
        // The user may have said it while the keychain was asked.
        if !wrong && self.has_newer(tried, key) {
            return None;
        }
        let recalled = match key {
            None => self.is_recalled(&tried.password),
            Some(key) => {
                let recalled = self.recalled.passphrases.get(key);
                recalled.is_some()
                    && recalled == tried.passphrases.get(key).and_then(Option::as_ref)
            }
        };
        let kept = match &mut self.kept {
            None => return Some(Keep::Offered),
            Some(Err(why)) => return Some(Keep::Cannot(why.clone())),
            Some(Ok(kept)) => kept,
        };
        let asks_first = plain || self.hesitates || self.failed;
        let found = match key {
            _ if wrong && recalled => return Some(Keep::Refused),
            None if asks_first && kept.password.is_some() => return Some(Keep::Has),
            _ if wrong => false,
            None => self.recall_password(),
            Some(key) => match kept.passphrases.remove(key) {
                Some(passphrase) => {
                    let recalled = &mut self.recalled.passphrases;
                    recalled.insert(key.into(), passphrase.clone());
                    let passphrases = &mut self.said.passphrases;
                    passphrases.insert(key.into(), Some(passphrase));
                    true
                }
                None => false,
            },
        };
        (!found).then_some(Keep::Offered)
    }
}

impl Said {
    fn take(&mut self, reply: &Reply) {
        match reply {
            Reply::Trust(fingerprint) => self.trusts = Some(fingerprint.clone()),
            Reply::Password { password, remember } => {
                if let Some(password) = password {
                    self.take_password(password.text().into(), *remember);
                }
            }
            Reply::Passphrase {
                key,
                passphrase,
                remember,
            } => {
                if *remember && passphrase.is_some() {
                    self.remembered_keys.insert(key.clone());
                } else {
                    self.remembered_keys.remove(key);
                }
                let passphrase = passphrase.as_ref().map(|secret| secret.text().into());
                self.passphrases.insert(key.clone(), passphrase);
            }
        }
    }

    fn take_password(&mut self, password: String, remember: bool) {
        self.password = Some(password);
        self.proven = false;
        self.remembers = remember;
    }

    /// What is to be remembered of `tried`, which has led in. The user may have said something newer
    /// meanwhile, which has not.
    fn led_in(&mut self, tried: &Said) -> Secrets {
        let mut new = Secrets::default();
        if self.remembers && self.password == tried.password {
            self.remembers = false;
            new.password.clone_from(&self.password);
        }
        self.remembered_keys.retain(|key| {
            let passphrase = self.passphrases.get(key);
            let same = passphrase == tried.passphrases.get(key);
            if let Some(Some(passphrase)) = passphrase.filter(|_| same) {
                new.passphrases.insert(key.clone(), passphrase.clone());
            }
            !same
        });
        new
    }

    /// A key that was left out comes back when no other way led in.
    fn drop_failed_passphrases(&mut self, hurdle: &Hurdle, tried: &Said) {
        self.passphrases.retain(|key, passphrase| {
            let failed = match hurdle {
                Hurdle::Ask(Question::Passphrase { key: asked, .. }) => key == asked,
                Hurdle::Ask(_) => false,
                Hurdle::Failed(_) => passphrase.is_none(),
            };
            !failed || tried.passphrases.get(key) != Some(passphrase)
        });
    }
}

/// Reads the folder at `path`. The one that the user starts in is an empty path, and `~/` is below
/// it.
fn read(session: &RemoteSession, path: &str, stop: &AtomicBool) -> anyhow::Result<FarFolder> {
    let path = match path.strip_prefix("~/") {
        None if !path.is_empty() => path.to_string(),
        below => {
            let start = session.start_folder()?.to_string_lossy().into_owned();
            match below {
                Some(below) => format!("{}/{below}", start.trim_end_matches('/')),
                None => start,
            }
        }
    };
    // An FTP server says it only through the folder around it, which it may not list, or without the
    // names that are hidden.
    let is_file = || match session.stat(Path::new(&path)) {
        Ok(stat) => Ok(!stat.is_dir),
        Err(error) if is_lost(&error) => Err(error),
        Err(_) => Ok(false),
    };
    let found = match list_entries(session, &path) {
        Err(error) if !is_lost(&error) && is_file()? => {
            anyhow::bail!(tr!("This is a file, not a folder."))
        }
        found => found?,
    };
    // Some FTP servers list nothing for a file, and others the file itself, by its name or by its
    // whole path.
    let itself = match (&found.entries[..], &found.left_out[..]) {
        ([], []) => true,
        ([one], []) => Path::new(&path).file_name() == one.path.file_name(),
        ([], [one]) => *one == path,
        _ => false,
    };
    if itself && path != "/" && is_file()? {
        anyhow::bail!(tr!("This is a file, not a folder."));
    }
    let until = Instant::now() + LINKS;
    let leads_to_folder = |entry: &RemoteEntry| {
        let looks = !stop.load(Ordering::Relaxed) && Instant::now() < until;
        // A link may lead nowhere.
        looks && session.stat(&entry.path).is_ok_and(|stat| stat.is_dir)
    };
    let files = found.entries.into_iter().map(|entry| FarFile {
        folder: entry.item.is_dir || (entry.link && leads_to_folder(&entry)),
        link: entry.link,
        size: entry.item.size.unwrap_or(0),
        modified: entry.modified.unwrap_or(0) as i64,
        name: entry.item.base,
    });
    Ok(FarFolder {
        files: files.collect(),
        path,
        left_out: found.left_out.len(),
        trouble: None,
    })
}

#[cfg(test)]
#[path = "servers_tests.rs"]
mod tests;
