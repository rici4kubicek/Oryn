use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::process::Command;
use std::sync::mpsc::channel;

use keyring_core::{Error, mock};
use oryn_core::services::remote::ftp::test_support::{self, FtpServer};
use oryn_ui::Secret;

use super::*;

#[cfg(unix)]
#[allow(clippy::print_stderr)]
#[path = "../../oryn-core/tests/common/mod.rs"]
mod common;

fn there(profile: &RemoteProfile) -> Server {
    Server {
        protocol: match profile.protocol {
            profile::Protocol::Sftp => Protocol::Sftp,
            profile::Protocol::Ftps => Protocol::Ftps,
            profile::Protocol::Ftp => Protocol::Ftp,
        },
        user: profile.username.clone(),
        host: profile.host.clone(),
        port: profile.port,
    }
}

fn call(
    visit: &Visit,
    server: &Server,
    path: &str,
    reply: Option<Reply>,
) -> Result<FarFolder, Hurdle> {
    let call = Call {
        server: server.clone(),
        path: path.into(),
        reply,
    };
    visit(&call, &AtomicBool::new(false))
}

fn hurdle(result: Result<FarFolder, Hurdle>) -> Hurdle {
    result.err().expect("something is in the way")
}

fn names(folder: &FarFolder) -> Vec<(&str, bool)> {
    let files = folder.files.iter();
    let mut names: Vec<_> = files.map(|f| (f.name.as_str(), f.folder)).collect();
    names.sort();
    names
}

fn password(text: &str) -> Option<Reply> {
    Some(Reply::Password {
        password: Some(Secret::new(text)),
        remember: false,
    })
}

/// Oryn with an empty keychain.
fn visit(ssh: PathBuf) -> Visit {
    servers(ssh, Keychain::of_test(mock::Store::new().unwrap())).0
}

fn ftp(dir: &Path, tls: bool) -> (FtpServer, Server) {
    let ftp = test_support::start(dir, tls);
    std::fs::create_dir(ftp.served.join("sub")).unwrap();
    std::fs::write(ftp.served.join("a.txt"), "12345").unwrap();
    let server = there(&ftp.profile);
    (ftp, server)
}

/// No file below the folder holds the password.
fn is_nowhere(dir: &Path, secret: &str) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            is_nowhere(&path, secret);
        } else {
            let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).to_string();
            assert!(!text.contains(secret), "{}", path.display());
        }
    }
}

#[test]
fn a_password_is_asked_for_and_kept_until_oryn_quits() {
    for tls in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (ftp, server) = ftp(dir.path(), tls);
        if let Some(cert) = &ftp.cert {
            test_support::trust(cert);
        }
        let ssh = dir.path().join("ssh");
        let visit = visit(ssh.clone());
        let ask = asks_password;
        assert_eq!(hurdle(call(&visit, &server, "", None)), ask(false));
        let wrong = password(&test_support::wrong_password());
        assert_eq!(hurdle(call(&visit, &server, "", wrong)), ask(true));
        // It is not sent a second time.
        assert_eq!(hurdle(call(&visit, &server, "", None)), ask(false));
        let right = password(test_support::password());
        let folder = call(&visit, &server, "", right).unwrap_or_else(|why| panic!("{why:?}"));
        assert_eq!(folder.path, "/");
        assert_eq!(names(&folder), [("a.txt", false), ("sub", true)]);
        let file = folder.files.iter().find(|file| file.name == "a.txt");
        let file = file.unwrap();
        assert!(file.size == 5 && file.modified > 0);
        let sub = call(&visit, &server, "/sub", None).unwrap_or_else(|why| panic!("{why:?}"));
        assert_eq!((sub.path.as_str(), sub.files.len()), ("/sub", 0));

        for (path, words) in [("/gone", "/gone: "), ("/a.txt", "This is a file")] {
            let Hurdle::Failed(why) = hurdle(call(&visit, &server, path, None)) else {
                panic!("{path} is asked about");
            };
            assert!(why.contains(words) && !why.contains("lost"), "{why}");
            assert!(!why.contains("docs.rs") && !why.contains('['), "{why}");
            assert!(!why.contains(test_support::password()), "{why}");
        }
        assert!(!ssh.exists());
        is_nowhere(dir.path(), test_support::password());
    }
}

#[test]
fn another_user_or_server_does_not_get_the_password() {
    let dir = tempfile::tempdir().unwrap();
    let (_ftp, server) = ftp(dir.path(), false);
    let visit = visit(dir.path().join("ssh"));
    assert!(call(&visit, &server, "/", password(test_support::password())).is_ok());
    let other = Server {
        user: "somebody".into(),
        ..server
    };
    let asked = asks_password(false);
    assert_eq!(hurdle(call(&visit, &other, "/", None)), asked);
}

/// A server that says what the test wants: `pass` answers a password, and `list` gives the lines for
/// a folder, or None to hang up. Also returns all that it hears.
fn scripted_ftp(
    pass: impl Fn(&str) -> String + Send + Sync + 'static,
    list: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> (Server, Arc<Mutex<Vec<String>>>) {
    scripted_ftp_that_enters(pass, list, |_| true)
}

/// A [`scripted_ftp`] that refuses to enter the folders that `enters` says no to.
fn scripted_ftp_that_enters(
    pass: impl Fn(&str) -> String + Send + Sync + 'static,
    list: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    enters: impl Fn(&str) -> bool + Send + Sync + 'static,
) -> (Server, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let heard: Arc<Mutex<Vec<String>>> = Arc::default();
    let (log, script) = (heard.clone(), Arc::new((pass, list, enters)));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut out, log, script) = (stream.unwrap(), log.clone(), script.clone());
            std::thread::spawn(move || {
                let data = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = data.local_addr().unwrap().port();
                out.write_all(b"220 ready\r\n").unwrap();
                for line in BufReader::new(out.try_clone().unwrap()).lines() {
                    let Ok(line) = line else { break };
                    log.lock().unwrap().push(line.clone());
                    let (word, rest) = line.split_once(' ').unwrap_or((&line, ""));
                    let reply = match word {
                        "USER" => "331 password please".into(),
                        "PASS" => (script.0)(rest),
                        "CWD" if !(script.2)(rest) => "550 no".into(),
                        "TYPE" | "CWD" => "200 ok".into(),
                        "PWD" => "257 \"/home/me\"".into(),
                        "PASV" => format!("227 (127,0,0,1,{},{})", port >> 8, port & 255),
                        "LIST" => {
                            let Some(lines) = (script.1)(rest) else { break };
                            out.write_all(b"150 here it comes\r\n").unwrap();
                            let (mut sent, _) = data.accept().unwrap();
                            sent.write_all(lines.as_bytes()).unwrap();
                            "226 done".into()
                        }
                        _ => "502 not here".to_string(),
                    };
                    if out.write_all(format!("{reply}\r\n").as_bytes()).is_err() {
                        break;
                    }
                }
            });
        }
    });
    let server = Server {
        protocol: Protocol::Ftp,
        user: "me".into(),
        host: "127.0.0.1".into(),
        port,
    };
    (server, heard)
}

fn right_or_530(password: &str) -> String {
    match password {
        "right" => "230 in".into(),
        _ => "530 no".into(),
    }
}

#[test]
fn a_password_that_never_led_in_is_sent_once() {
    for refusal in ["530 no", "430 wrong name or password", "421 bye", "535 no"] {
        let pass = move |password: &str| match password {
            "" => "530 no".to_string(),
            _ => refusal.into(),
        };
        let (server, heard) = scripted_ftp(pass, |_| Some(String::new()));
        let visit = visit("/no/such/folder".into());
        let asks = asks_password(false);
        let refused = hurdle(call(&visit, &server, "/", password("oops")));
        let wrong = asks_password(true);
        let known = refusal.starts_with("530") || refusal.starts_with("430");
        assert_eq!(refused == wrong, known, "{refusal}: {refused:?}");
        for _ in 0..2 {
            assert_eq!(hurdle(call(&visit, &server, "/", None)), asks, "{refusal}");
        }
        let heard = heard.lock().unwrap();
        let sent = heard.iter().filter(|line| *line == "PASS oops").count();
        assert_eq!(sent, 1, "{refusal}");
    }
}

#[test]
fn a_late_refusal_takes_only_what_was_refused() {
    let failed = || Hurdle::Failed("The connection broke".into());
    let wrong = || asks_password(true);
    let mut known = Known::default();
    known.said.take(&password("old").unwrap());
    let old = known.said.clone();
    known.said.take(&password("new").unwrap());
    for hurdle in [wrong(), failed()] {
        known.drop_failed(&hurdle, &old);
        assert_eq!(known.said.password.as_deref(), Some("new"));
    }
    let new = known.said.clone();
    known.said.proven = true;
    known.drop_failed(&failed(), &new);
    assert!(known.said.password.is_some(), "it has led in before");
    known.drop_failed(&wrong(), &new);
    assert_eq!(known.said.password, None);

    let key = PathBuf::from("id_rsa");
    let left_out = |passphrase: Option<&str>| Reply::Passphrase {
        key: key.clone(),
        passphrase: passphrase.map(Secret::new),
        remember: false,
    };
    known.said.take(&left_out(None));
    let old = known.said.clone();
    known.said.take(&left_out(Some("open sesame")));
    let asks = Hurdle::Ask(Question::Passphrase {
        key: key.clone(),
        wrong: true,
        keep: Keep::Offered,
    });
    for hurdle in [&failed(), &asks] {
        known.drop_failed(hurdle, &old);
        assert!(known.said.passphrases[&key].is_some());
    }
}

#[test]
fn an_answer_to_one_folder_counts_for_another_that_is_on_its_way() {
    let (release, wait) = channel::<()>();
    let (asked, is_asked) = channel();
    let (wait, asked) = (Mutex::new(wait), Mutex::new(asked));
    let pass = move |password: &str| {
        if password.is_empty() {
            asked.lock().unwrap().send(()).unwrap();
            wait.lock().unwrap().recv().unwrap();
        }
        right_or_530(password)
    };
    let (server, _) = scripted_ftp(pass, |_| Some(String::new()));
    let visit = visit("/no/such/folder".into());
    let slow = {
        let (visit, server) = (visit.clone(), server.clone());
        std::thread::spawn(move || call(&visit, &server, "/b", None).is_ok())
    };
    is_asked.recv().unwrap();
    assert!(call(&visit, &server, "/a", password("right")).is_ok());
    release.send(()).unwrap();
    assert!(slow.join().unwrap(), "it is asked for a second time");
}

#[test]
fn a_password_that_is_being_tried_is_not_sent_for_another_folder_too() {
    let asks = asks_password;
    for (typed, right) in [("oops", false), ("right", true)] {
        let (release, wait) = channel::<()>();
        let (asked, is_asked) = channel();
        let (wait, asked) = (Mutex::new(wait), Mutex::new(asked));
        let first = AtomicBool::new(true);
        let pass = move |password: &str| {
            if password == typed && first.swap(false, Ordering::SeqCst) {
                asked.lock().unwrap().send(()).unwrap();
                wait.lock().unwrap().recv().unwrap();
            }
            right_or_530(password)
        };
        let (server, heard) = scripted_ftp(pass, |_| Some(String::new()));
        let visit = visit("/no/such/folder".into());
        let begin = |path: &'static str, reply| {
            let (visit, server) = (visit.clone(), server.clone());
            std::thread::spawn(move || call(&visit, &server, path, reply))
        };
        let slow = begin("/a", password(typed));
        is_asked.recv().unwrap();
        let other = begin("/b", None);
        // Who gives up does not wait for the first one.
        let stop = Arc::new(AtomicBool::new(false));
        let given_up = {
            let (visit, stop) = (visit.clone(), stop.clone());
            let call = Call {
                server: server.clone(),
                path: "/c".into(),
                reply: None,
            };
            std::thread::spawn(move || visit(&call, &stop))
        };
        std::thread::sleep(2 * LOOK);
        assert!(!other.is_finished() && !given_up.is_finished());
        stop.store(true, Ordering::Relaxed);
        assert_eq!(hurdle(given_up.join().unwrap()), nobody_waits());
        assert!(!other.is_finished());
        let count = |line: String| heard.lock().unwrap().iter().filter(|l| **l == line).count();
        assert_eq!(count(format!("PASS {typed}")), 1);

        release.send(()).unwrap();
        let (slow, other) = (slow.join().unwrap(), other.join().unwrap());
        if right {
            assert!(slow.is_ok() && other.is_ok());
        } else {
            assert_eq!((hurdle(slow), hurdle(other)), (asks(true), asks(false)));
            assert_eq!(count(format!("PASS {typed}")), 1);
        }
    }
}

#[test]
fn a_login_that_panics_lets_the_others_go_on() {
    let (server, _) = scripted_ftp(right_or_530, |_| None);
    let servers = Servers::new("/no/such/folder".into(), Keychain::of_system());
    let known = Known {
        said: Said {
            password: Some("right".into()),
            ..Said::default()
        },
        ..Known::default()
    };
    servers.known().insert(server.clone(), known);
    let go = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let login = scope.spawn(|| {
            let (_, _, _, trial) = servers.said(&server, &go).unwrap();
            assert!(trial.is_none(), "it is on trial");
        });
        assert!(login.join().is_err());
    });
    assert!(!servers.known()[&server].on_trial);
    assert!(
        servers
            .said(&server, &go)
            .is_ok_and(|said| said.3.is_some())
    );
}

#[test]
fn an_empty_folder_opens_when_the_one_around_it_does_not_name_it() {
    let list = |path: &str| match path {
        "/srv" => Some("-rw-r--r-- 1 a b 5 Nov 22 2025 file\r\n".into()),
        "/closed" => None,
        _ => Some(String::new()),
    };
    let (server, _) = scripted_ftp(right_or_530, list);
    let visit = visit("/no/such/folder".into());
    let start =
        call(&visit, &server, "", password("right")).unwrap_or_else(|why| panic!("{why:?}"));
    assert_eq!((start.path.as_str(), start.files.len()), ("/home/me", 0));
    let below = call(&visit, &server, "~/a/b", None).unwrap_or_else(|why| panic!("{why:?}"));
    assert_eq!(below.path, "/home/me/a/b");
    let hidden = call(&visit, &server, "/srv/.hidden", None);
    assert!(
        hidden
            .unwrap_or_else(|why| panic!("{why:?}"))
            .files
            .is_empty()
    );
    for (path, words) in [("/srv/file", "This is a file"), ("/closed/a", "was lost")] {
        let Hurdle::Failed(why) = hurdle(call(&visit, &server, path, None)) else {
            panic!("it asks");
        };
        assert!(why.contains(words), "{path}: {why}");
    }
}

#[test]
fn a_file_that_the_server_lists_as_its_own_content_is_no_folder() {
    let line = |name: &str| Some(format!("-rw-r--r-- 1 a b 5 Nov 22 2025 {name}\r\n"));
    let (server, _) = scripted_ftp(right_or_530, move |path| match path {
        "/srv" => Some(
            "-rw-r--r-- 1 a b 5 Nov 22 2025 named\r\n\
             -rw-r--r-- 1 a b 5 Nov 22 2025 whole\r\n\
             drwxr-xr-x 1 a b 5 Nov 22 2025 same\r\n"
                .into(),
        ),
        "/srv/named" => line("named"),
        "/srv/whole" => line("/srv/whole"),
        // A folder with one file of its own name is a folder.
        "/srv/same" => line("same"),
        _ => Some(String::new()),
    });
    let visit = visit("/no/such/folder".into());
    for path in ["/srv/named", "/srv/whole"] {
        let Hurdle::Failed(why) = hurdle(call(&visit, &server, path, password("right"))) else {
            panic!("it asks");
        };
        assert!(why.contains("This is a file"), "{path}: {why}");
    }
    let same = call(&visit, &server, "/srv/same", None).unwrap_or_else(|why| panic!("{why:?}"));
    assert_eq!(names(&same), [("same", false)]);
}

#[test]
fn a_connection_that_the_server_closed_is_made_again_once() {
    let file = || Some("-rw-r--r-- 1 a b 5 Nov 22 2025 file\r\n".into());
    let breaks = AtomicBool::new(true);
    let (server, heard) = scripted_ftp(right_or_530, move |path| match path {
        "/broken" => None,
        "/once" if breaks.swap(false, Ordering::SeqCst) => None,
        _ => file(),
    });
    let visit = visit("/no/such/folder".into());
    let logins = || {
        let heard = heard.lock().unwrap();
        heard.iter().filter(|line| *line == "PASS right").count()
    };
    assert!(call(&visit, &server, "/", password("right")).is_ok());
    assert!(call(&visit, &server, "/once", None).is_ok());
    assert_eq!(logins(), 2);
    for count in [3, 4] {
        // After the first round there is no idle one, and then a new one is not made twice.
        let Hurdle::Failed(why) = hurdle(call(&visit, &server, "/broken", None)) else {
            panic!("it asks");
        };
        assert!(why.contains("was lost") && logins() == count, "{why}");
    }
}

/// Oryn closes a connection when an answer comes too late, as nobody knows what the next one is for.
#[test]
fn a_connection_that_a_timeout_closed_is_made_again_once() {
    test_support::set_timeout(Duration::from_millis(300));
    let looks = AtomicBool::new(false);
    let late = || std::thread::sleep(Duration::from_millis(900));
    let (server, heard) = scripted_ftp(right_or_530, move |path| {
        match path {
            "/slow" => late(),
            // The second time it is about the link.
            "/links" if looks.swap(true, Ordering::SeqCst) => late(),
            _ => {}
        }
        Some("lrwxrwxrwx 1 a b 5 Nov 22 2025 link -> file\r\n".into())
    });
    let visit = visit("/no/such/folder".into());
    let count = |line: &str| {
        let heard = heard.lock().unwrap();
        heard.iter().filter(|heard| *heard == line).count()
    };
    let folder = call(&visit, &server, "/links", password("right")).unwrap();
    assert_eq!(names(&folder), [("link", false)]);
    assert_eq!((count("LIST /links"), count("PASS right")), (2, 1));
    // The idle connection is the closed one, and a new one is as late.
    let Hurdle::Failed(why) = hurdle(call(&visit, &server, "/slow", None)) else {
        panic!("it asks");
    };
    assert!(why.contains("was lost"), "{why}");
    assert_eq!((count("LIST /slow"), count("PASS right")), (1, 2));
    assert!(call(&visit, &server, "/", None).is_ok());
    assert_eq!(count("PASS right"), 3);
}

/// A look at a link goes into it and back. Where it cannot come back, the connection is left in
/// the folder of the link, and the folder that Oryn starts in would be that one.
#[test]
fn a_connection_that_cannot_go_back_from_a_link_is_not_used_again() {
    let list = |_: &str| Some("lrwxrwxrwx 1 a b 5 Nov 22 2025 link -> dir\r\n".into());
    let (server, heard) = scripted_ftp_that_enters(right_or_530, list, |to| to != "/home/me");
    let visit = visit("/no/such/folder".into());
    let folder = call(&visit, &server, "/links", password("right")).unwrap();
    assert_eq!(names(&folder), [("link", false)]);
    assert!(call(&visit, &server, "", None).is_ok());
    let heard = heard.lock().unwrap();
    let logins = heard.iter().filter(|line| *line == "PASS right").count();
    assert_eq!(logins, 2, "{heard:?}");
}

#[test]
fn nothing_is_read_when_the_user_gave_up_during_the_login() {
    let stop = Arc::new(AtomicBool::new(false));
    let told = stop.clone();
    let pass = move |password: &str| {
        told.store(true, Ordering::Relaxed);
        right_or_530(password)
    };
    let (server, heard) = scripted_ftp(pass, |_| Some(String::new()));
    let visit = visit("/no/such/folder".into());
    let request = Call {
        server: server.clone(),
        path: "/a".into(),
        reply: password("right"),
    };
    let Hurdle::Failed(_) = hurdle(visit(&request, &stop)) else {
        panic!("it asks");
    };
    let count = |word: &str| {
        let heard = heard.lock().unwrap();
        heard.iter().filter(|line| line.starts_with(word)).count()
    };
    assert_eq!((count("PASS"), count("LIST")), (1, 0));
    // The connection is there for the next folder.
    assert!(call(&visit, &server, "/a", None).is_ok());
    assert_eq!(count("PASS"), 1);
}

/// The user gives up before the call begins, or while the server is slow to greet.
#[test]
fn a_password_that_was_not_sent_is_kept_when_the_user_gives_up() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Server {
        protocol: Protocol::Ftp,
        user: "me".into(),
        host: "127.0.0.1".into(),
        port: listener.local_addr().unwrap().port(),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let told = stop.clone();
    let heard = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        told.store(true, Ordering::Relaxed);
        stream.write_all(b"220 ready\r\n").unwrap();
        let mut heard = String::new();
        let _ = stream.read_to_string(&mut heard);
        heard
    });
    let servers = Servers::new("/no/such/folder".into(), Keychain::of_system());
    let call = Call {
        server: server.clone(),
        path: "/a".into(),
        reply: password("right"),
    };
    let kept = || servers.known()[&server].said.password.clone();
    for _ in ["during it", "before it"] {
        assert_eq!(hurdle(servers.visit(&call, &stop)), nobody_waits());
        assert_eq!(kept().as_deref(), Some("right"));
        assert!(!servers.known()[&server].on_trial);
    }
    assert_eq!(heard.join().unwrap(), "");
}

#[test]
fn a_server_that_is_not_there_says_so() {
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let visit = visit("/no/such/folder".into());
    for protocol in [Protocol::Sftp, Protocol::Ftps, Protocol::Ftp] {
        let server = Server {
            protocol,
            user: "me".into(),
            host: "127.0.0.1".into(),
            port,
        };
        let Hurdle::Failed(why) = hurdle(call(&visit, &server, "/", None)) else {
            panic!("it asks");
        };
        assert!(why.contains("127.0.0.1"), "{why}");
    }
}

const REASON: &str =
    "The keychain of the system cannot be used now, or Oryn is not allowed to use it.";

fn remembered(text: &str) -> Option<Reply> {
    Some(Reply::Password {
        password: Some(Secret::new(text)),
        remember: true,
    })
}

fn asks_with(wrong: bool, keep: Keep) -> Hurdle {
    Hurdle::Ask(Question::Password { wrong, keep })
}

/// Everything in the keychain: each item with its name.
fn items(store: &mock::Store) -> Vec<(String, String)> {
    let mut store = store.inner.lock().unwrap();
    let found = store.get_mut().iter().filter_map(|item| {
        let secret = item.inner.lock().unwrap().borrow().secret.clone()?;
        Some((
            item.specifiers.1.clone(),
            String::from_utf8(secret).unwrap(),
        ))
    });
    found.collect()
}

/// Has the next use of every item that is there fail.
fn lock_up(store: &mock::Store) {
    for item in store.inner.lock().unwrap().get_mut() {
        item.set_error(Error::NoStorageAccess("locked".into()));
    }
}

/// The keychain with this password for the server.
fn with_password(store: &Arc<mock::Store>, server: &Server, password: &str) -> Keychain {
    let keychain = Keychain::of_test(store.clone());
    let mut kept = Secrets::default();
    kept.password = Some(password.into());
    let server = profile(server, &Said::default());
    keychain.add(&server, &kept).unwrap();
    keychain
}

fn yes() -> Option<Reply> {
    Some(Reply::Password {
        password: None,
        remember: false,
    })
}

fn until(what: &str, is_so: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !is_so() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Stops a call when the test is over, also when it fails, as the call would wait for ever.
struct Stops<'a>(&'a AtomicBool);

impl Drop for Stops<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn count(heard: &Mutex<Vec<String>>, line: &str) -> usize {
    heard.lock().unwrap().iter().filter(|l| *l == line).count()
}

#[test]
fn a_password_is_remembered_after_it_led_in() {
    let dir = tempfile::tempdir().unwrap();
    let (ftp, server) = ftp(dir.path(), true);
    test_support::trust(ftp.cert.as_ref().unwrap());
    let store = mock::Store::new().unwrap();
    let start = || servers(dir.path().join("ssh"), Keychain::of_test(store.clone()));
    let (visit, _) = start();
    assert_eq!(
        hurdle(call(&visit, &server, "/", None)),
        asks_password(false)
    );
    let wrong = test_support::wrong_password();
    let refused = hurdle(call(&visit, &server, "/", remembered(&wrong)));
    assert_eq!(refused, asks_password(true));
    assert_eq!(items(&store), [], "it did not lead in");
    // Without the tick nothing is kept.
    let right = test_support::password();
    assert!(call(&visit, &server, "/", password(right)).is_ok());
    assert_eq!(items(&store), []);

    let (visit, _) = start();
    assert_eq!(
        hurdle(call(&visit, &server, "/", None)),
        asks_password(false)
    );
    let folder = call(&visit, &server, "/", remembered(right));
    assert!(folder.is_ok_and(|folder| folder.trouble.is_none()));
    let [(name, text)] = &items(&store)[..] else {
        panic!("it is not one item");
    };
    let (user, port) = (&server.user, server.port);
    assert_eq!(*name, format!("ftps://{user}@{}:{port}", server.host));
    assert!(text.contains(right));
    is_nowhere(dir.path(), right);

    // After a restart nobody is asked, but another user is.
    let (visit, forget) = start();
    assert!(call(&visit, &server, "/", None).is_ok());
    let other = Server {
        user: "somebody".into(),
        ..server.clone()
    };
    assert_eq!(
        hurdle(call(&visit, &other, "/", None)),
        asks_password(false)
    );

    assert_eq!(forget(&server), Left::default());
    assert_eq!(items(&store), []);
    assert_eq!(
        hurdle(call(&visit, &server, "/", None)),
        asks_password(false)
    );
}

#[test]
fn a_remembered_password_that_is_refused_is_tried_once_and_stays_until_another_leads_in() {
    let dir = tempfile::tempdir().unwrap();
    let (ftp, server) = ftp(dir.path(), true);
    test_support::trust(ftp.cert.as_ref().unwrap());
    let wrong = test_support::wrong_password();
    let typed = password(&format!("{wrong}too"));
    let right = test_support::password();
    for (answer, stays) in [(remembered(right), 1), (password(right), 0)] {
        let store = mock::Store::new().unwrap();
        let keychain = with_password(&store, &server, &wrong);
        let before = items(&store);
        let (visit, _) = servers(dir.path().join("ssh"), keychain);
        let refused = hurdle(call(&visit, &server, "/", None));
        assert_eq!(refused, asks_with(true, Keep::Refused));
        let asked = hurdle(call(&visit, &server, "/", None));
        assert_eq!(asked, asks_password(false));
        let asked = hurdle(call(&visit, &server, "/", typed.clone()));
        assert_eq!(asked, asks_password(true), "this one the user typed");
        assert_eq!(items(&store), before);
        let folder = call(&visit, &server, "/", answer);
        assert!(folder.is_ok_and(|folder| folder.trouble.is_none()));
        let after = items(&store);
        assert_eq!(after.len(), stays);
        assert!(after.iter().all(|(_, text)| text.contains(right)));
    }
}

#[test]
fn only_a_remembered_password_that_failed_goes_when_another_one_leads_in() {
    // Another tab says the new one while the remembered one is tried, or after that.
    let both = || {
        let mut known = Known {
            kept: Some(Ok(Secrets::default())),
            ..Known::default()
        };
        known.recalled.password = Some("old".into());
        known.said.take_password("old".into(), false);
        let old = known.said.clone();
        known.take(&password("new").unwrap());
        let new = known.said.clone();
        (known, old, new)
    };
    let (mut known, old, new) = both();
    known.led_in(&old);
    known.led_in(&new);
    assert!(!known.outdated, "the server takes both");

    for failure in [Hurdle::Failed("It hung up".into()), asks_password(true)] {
        let (mut known, old, new) = both();
        known.drop_failed(&failure, &old);
        assert_eq!(known.said.password.as_deref(), Some("new"));
        known.led_in(&Said::default());
        assert!(!known.outdated, "a key led in");
        known.led_in(&new);
        assert!(known.outdated);
        known.led_in(&old);
        assert!(!known.outdated, "it works again");
    }
}

#[test]
fn a_remembered_password_goes_too_when_the_server_hangs_up_at_it() {
    let hangs_up = |password: &str| match password {
        "old" => "421 bye".into(),
        password => right_or_530(password),
    };
    let (server, heard) = scripted_ftp(hangs_up, |_| Some(String::new()));
    let store = mock::Store::new().unwrap();
    let keychain = with_password(&store, &server, "old");
    let (visit, _) = servers("/no/such/folder".into(), keychain);
    let has = asks_with(false, Keep::Has);
    assert_eq!(hurdle(call(&visit, &server, "/", None)), has);
    let Hurdle::Failed(_) = hurdle(call(&visit, &server, "/", yes())) else {
        panic!("it asks");
    };
    assert_eq!(hurdle(call(&visit, &server, "/", None)), has);
    assert_eq!(items(&store).len(), 1);
    assert!(call(&visit, &server, "/", password("right")).is_ok());
    assert_eq!(items(&store), []);
    assert_eq!(count(&heard, "PASS old"), 1);
}

#[test]
fn a_refused_password_goes_later_when_the_keychain_is_locked() {
    let (server, _) = scripted_ftp(right_or_530, |_| Some(String::new()));
    let store = mock::Store::new().unwrap();
    let servers = Servers::new(
        "/no/such/folder".into(),
        with_password(&store, &server, "old"),
    );
    let visit = |reply| {
        let (server, path) = (server.clone(), "/".into());
        let call = Call {
            server,
            path,
            reply,
        };
        servers.visit(&call, &AtomicBool::new(false))
    };
    assert_eq!(hurdle(visit(None)), asks_with(false, Keep::Has));
    assert_eq!(hurdle(visit(yes())), asks_with(true, Keep::Refused));
    lock_up(&store);
    assert!(visit(password("right")).is_ok_and(|folder| folder.trouble.is_none()));
    // The system may ask the user each time, so this waits for the next login.
    assert!(visit(None).is_ok());
    assert_eq!(items(&store).len(), 1);
    drop(servers.known().get_mut(&server).unwrap().idle.take());
    assert!(visit(None).is_ok());
    assert_eq!(items(&store), []);
}

#[test]
fn a_remembered_password_that_was_used_asks_again_after_a_new_key() {
    let mut kept = Secrets::default();
    kept.password = Some("old".into());
    let mut known = Known {
        kept: Some(Ok(kept)),
        ..Known::default()
    };
    let nothing = Said::default();
    assert_eq!(known.use_kept(&nothing, false, None, false), None);
    let tried = known.said.clone();
    known.led_in(&tried);
    known.take(&Reply::Trust("SHA256:abc".into()));
    assert_eq!(known.said.password, None);
    let asked = known.use_kept(&nothing, false, None, false);
    assert_eq!(asked, Some(Keep::Has));
    // Another way in says nothing about this one.
    known.led_in(&nothing);
    let asked = known.use_kept(&nothing, false, None, false);
    assert_eq!(asked, Some(Keep::Has));
}

#[test]
fn a_remembered_password_that_still_works_stays_without_the_tick() {
    let (server, _) = scripted_ftp(right_or_530, |_| Some(String::new()));
    let store = mock::Store::new().unwrap();
    let keychain = with_password(&store, &server, "right");
    let before = items(&store);
    let (visit, _) = servers("/no/such/folder".into(), keychain);
    let asked = hurdle(call(&visit, &server, "/", None));
    assert_eq!(asked, asks_with(false, Keep::Has));
    assert!(call(&visit, &server, "/", yes()).is_ok());
    assert!(call(&visit, &server, "/b", None).is_ok());
    assert_eq!(items(&store), before);
}

#[test]
fn a_remembered_password_asks_first_after_a_new_key_and_a_login_that_broke_off() {
    let mut kept = Secrets::default();
    kept.password = Some("old".into());
    let mut known = Known {
        kept: Some(Ok(kept)),
        ..Known::default()
    };
    let nothing = Said::default();
    known.take(&Reply::Trust("SHA256:abc".into()));
    // Also when the user does not answer and opens the folder again.
    for _ in 0..2 {
        let asked = known.use_kept(&nothing, false, None, false);
        assert_eq!(asked, Some(Keep::Has));
    }
    known.hesitates = false;
    assert_eq!(known.use_kept(&nothing, false, None, false), None);
    let tried = known.said.clone();
    assert_eq!(tried.password.as_deref(), Some("old"));
    known.drop_failed(&Hurdle::Failed("It broke off".into()), &tried);
    assert_eq!(known.said.password, None);
    let asked = known.use_kept(&nothing, false, None, false);
    assert_eq!(asked, Some(Keep::Has));
    known.take(&yes().unwrap());
    assert_eq!(known.said.password.as_deref(), Some("old"));
}

#[test]
fn a_connection_from_before_the_server_was_forgotten_is_not_kept() {
    let (release, wait) = channel::<()>();
    let (asked, is_asked) = channel();
    let (wait, asked) = (Mutex::new(wait), Mutex::new(asked));
    // The login waits, and later the folder /slow.
    let holds = Arc::new(move || {
        asked.lock().unwrap().send(()).unwrap();
        // The test may have failed.
        let _ = wait.lock().unwrap().recv();
    });
    let listing = holds.clone();
    let pass = move |password: &str| {
        if password == "right" {
            holds();
        }
        right_or_530(password)
    };
    let slow = Arc::new(AtomicBool::new(false));
    let is_slow = slow.clone();
    let list = move |_: &str| {
        if is_slow.load(Ordering::Relaxed) {
            listing();
        }
        Some(String::new())
    };
    let (server, _) = scripted_ftp(pass, list);
    let store = mock::Store::new().unwrap();
    let (visit, forget) = servers("/no/such/folder".into(), Keychain::of_test(store.clone()));
    let visits = |reply| {
        let (visit, server) = (visit.clone(), server.clone());
        std::thread::spawn(move || call(&visit, &server, "/", reply).is_ok())
    };
    let asks = || {
        let asked = hurdle(call(&visit, &server, "/", None));
        assert_eq!(asked, asks_password(false));
    };
    let login = visits(remembered("right"));
    is_asked.recv().unwrap();
    assert_eq!(forget(&server), Left::default());
    release.send(()).unwrap();
    assert!(login.join().unwrap());
    assert_eq!(items(&store), []);
    asks();

    let login = visits(remembered("right"));
    is_asked.recv().unwrap();
    release.send(()).unwrap();
    assert!(login.join().unwrap());
    slow.store(true, Ordering::Relaxed);
    let reading = visits(None);
    is_asked.recv().unwrap();
    assert_eq!(forget(&server), Left::default());
    slow.store(false, Ordering::Relaxed);
    release.send(()).unwrap();
    assert!(reading.join().unwrap());
    asks();
}

#[test]
fn nothing_of_a_server_that_was_forgotten_comes_back() {
    let (server, _) = scripted_ftp(right_or_530, |_| Some(String::new()));
    let store = mock::Store::new().unwrap();
    let servers = Servers::new(
        "/no/such/folder".into(),
        with_password(&store, &server, "right"),
    );
    let stop = AtomicBool::new(false);
    let visit = |reply, stop: &AtomicBool| {
        let (server, path) = (server.clone(), "/".into());
        servers.visit(
            &Call {
                server,
                path,
                reply,
            },
            stop,
        )
    };
    // The one that was read and waits for a yes.
    let asked = hurdle(visit(None, &stop));
    assert_eq!(asked, asks_with(false, Keep::Has));
    let trust = Reply::Trust("SHA256:abc".into());
    servers.known().get_mut(&server).unwrap().take(&trust);
    assert_eq!(servers.forget(&server), Left::default());
    assert!(!servers.known()[&server].hesitates);
    servers.known().get_mut(&server).unwrap().said.trusts = None;
    assert_eq!(hurdle(visit(yes(), &stop)), asks_password(false));

    // The one that led in and waits for the keychain.
    give_up_at_the_keychain(&servers, &server);
    assert_eq!(servers.forget(&server), Left::default());
    assert!(visit(password("right"), &stop).is_ok());
    assert_eq!(items(&store), []);
}

/// Logs in with a password to be remembered, and gives up while the keychain asks the user.
fn give_up_at_the_keychain(servers: &Servers, server: &Server) {
    let call = Call {
        server: server.clone(),
        path: "/".into(),
        reply: remembered("right"),
    };
    let busy = servers.keychain(&AtomicBool::new(false)).ok().unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stops = Stops(&stop);
        let waits = scope.spawn(|| servers.visit(&call, &stop));
        let led_in = || {
            let known = servers.known();
            known.get(server).is_some_and(|known| known.logins > 0)
        };
        until("nobody got in", led_in);
        assert!(!waits.is_finished());
        stop.store(true, Ordering::Relaxed);
        assert_eq!(hurdle(waits.join().unwrap()), nobody_waits());
    });
    drop(busy);
}

#[test]
fn a_password_is_still_remembered_when_the_user_gave_up_while_the_keychain_was_busy() {
    let (server, _) = scripted_ftp(right_or_530, |_| Some(String::new()));
    let store = mock::Store::new().unwrap();
    let keychain = Keychain::of_test(store.clone());
    let servers = Servers::new("/no/such/folder".into(), keychain);
    give_up_at_the_keychain(&servers, &server);
    assert_eq!(items(&store), []);
    let next = Call {
        server,
        path: "/b".into(),
        reply: None,
    };
    assert!(servers.visit(&next, &AtomicBool::new(false)).is_ok());
    assert!(items(&store)[0].1.contains("right"));
}

#[test]
fn an_older_password_is_not_offered_after_a_newer_one_was_saved() {
    let (server, _) = scripted_ftp(right_or_530, |_| Some(String::new()));
    let store = mock::Store::new().unwrap();
    let servers = Servers::new(
        "/no/such/folder".into(),
        with_password(&store, &server, "old"),
    );
    let stop = AtomicBool::new(false);
    let mut call = Call {
        server: server.clone(),
        path: "/".into(),
        reply: None,
    };
    let asked = hurdle(servers.visit(&call, &stop));
    assert_eq!(asked, asks_with(false, Keep::Has));
    call.reply = remembered("right");
    assert!(servers.visit(&call, &stop).is_ok());
    assert!(items(&store)[0].1.contains("right"));
    // The server takes another one from now on.
    let mut known = servers.known();
    let known = known.get_mut(&server).unwrap();
    let tried = known.said.clone();
    known.drop_failed(&asks_password(true), &tried);
    let asked = known.use_kept(&tried, true, None, true);
    assert_eq!(asked, Some(Keep::Refused));
    let asked = known.use_kept(&Said::default(), false, None, true);
    assert_eq!(asked, Some(Keep::Offered));
}

#[test]
fn a_password_that_was_saved_and_is_refused_later_goes_when_another_one_leads_in() {
    let right = Arc::new(Mutex::new("first"));
    let now = right.clone();
    let pass = move |password: &str| match password == *now.lock().unwrap() {
        true => "230 in".into(),
        false => "530 no".into(),
    };
    let (server, heard) = scripted_ftp(pass, |_| Some(String::new()));
    let store = mock::Store::new().unwrap();
    let servers = Servers::new("/no/such/folder".into(), Keychain::of_test(store.clone()));
    let visit = |reply| {
        let (server, path) = (server.clone(), "/".into());
        let call = Call {
            server,
            path,
            reply,
        };
        servers.visit(&call, &AtomicBool::new(false))
    };
    assert_eq!(hurdle(visit(None)), asks_password(false));
    assert!(visit(remembered("first")).is_ok());
    assert!(items(&store)[0].1.contains("first"));

    *right.lock().unwrap() = "second";
    drop(servers.known().get_mut(&server).unwrap().idle.take());
    assert_eq!(hurdle(visit(None)), asks_with(true, Keep::Refused));
    assert_eq!(items(&store).len(), 1, "none has led in yet");
    assert!(visit(password("second")).is_ok());
    assert_eq!(items(&store), []);
    assert_eq!(count(&heard, "PASS first"), 2);
}

#[test]
fn a_keychain_that_another_folder_has_just_asked_is_not_asked_again() {
    let (server, _) = scripted_ftp(right_or_530, |_| Some(String::new()));
    let store = mock::Store::new().unwrap();
    let servers = Servers::new(
        "/no/such/folder".into(),
        with_password(&store, &server, "right"),
    );
    let refused = Known {
        kept: Some(Err(REASON.into())),
        looks: 1,
        ..Known::default()
    };
    servers.known().insert(server.clone(), refused);
    let answer = |looks| {
        let stop = AtomicBool::new(false);
        let asks = asks_password(false);
        servers.answer(&server, asks, &Said::default(), looks, &stop)
    };
    // This one began before the other one asked.
    let keep = Keep::Cannot(REASON.into());
    assert_eq!(answer(0).unwrap_err(), asks_with(false, keep));
    // The next one may ask.
    assert_eq!(answer(1).unwrap_err(), asks_with(false, Keep::Has));
    // Nobody asks it once the user has answered for another folder.
    let answered = password("right").unwrap();
    servers.known().get_mut(&server).unwrap().take(&answered);
    let stop = AtomicBool::new(true);
    let asks = asks_password(false);
    let answer = servers.answer(&server, asks, &Said::default(), 1, &stop);
    assert_eq!(answer, Ok(()));
}

#[test]
fn a_remembered_password_goes_out_unencrypted_only_after_a_yes() {
    let (server, heard) = scripted_ftp(right_or_530, |_| Some(String::new()));
    let store = mock::Store::new().unwrap();
    let start = || servers("/no/such/folder".into(), Keychain::of_test(store.clone())).0;
    assert!(call(&start(), &server, "/", remembered("right")).is_ok());
    assert_eq!(count(&heard, "PASS right"), 1);

    let visit = start();
    for _ in 0..2 {
        let asked = hurdle(call(&visit, &server, "/", None));
        assert_eq!(asked, asks_with(false, Keep::Has));
    }
    let wrong = hurdle(call(&visit, &server, "/", password("oops")));
    assert_eq!(wrong, asks_with(true, Keep::Has));
    assert_eq!(count(&heard, "PASS right"), 1, "nobody said yes");
    assert!(call(&visit, &server, "/", yes()).is_ok());
    assert!(call(&visit, &server, "/b", None).is_ok());
    assert_eq!(count(&heard, "PASS right"), 2);
}

#[test]
fn without_a_keychain_a_password_is_kept_until_oryn_quits() {
    let (server, _) = scripted_ftp(right_or_530, |_| Some(String::new()));
    // In a test that is one that refuses everything.
    let (visit, _) = servers("/no/such/folder".into(), Keychain::of_system());
    let cannot = || Keep::Cannot(REASON.into());
    let asked = hurdle(call(&visit, &server, "/", None));
    assert_eq!(asked, asks_with(false, cannot()));
    let asked = hurdle(call(&visit, &server, "/", password("oops")));
    assert_eq!(asked, asks_with(true, cannot()));
    assert!(call(&visit, &server, "/", password("right")).is_ok());
    assert!(call(&visit, &server, "/b", None).is_ok());
}

#[test]
fn a_keychain_that_is_locked_when_a_password_is_saved_says_so() {
    let (server, _) = scripted_ftp(right_or_530, |_| Some(String::new()));
    let store = mock::Store::new().unwrap();
    let (visit, forget) = servers("/no/such/folder".into(), Keychain::of_test(store.clone()));
    assert_eq!(
        hurdle(call(&visit, &server, "/", None)),
        asks_password(false)
    );
    lock_up(&store);
    let folder = call(&visit, &server, "/", remembered("right"));
    let folder = folder.unwrap_or_else(|why| panic!("{why:?}"));
    assert_eq!(folder.trouble.as_deref(), Some(REASON));
    assert_eq!(items(&store), []);
    // It is said once, and the password still counts.
    let folder = call(&visit, &server, "/b", None);
    assert!(folder.is_ok_and(|folder| folder.trouble.is_none()));

    lock_up(&store);
    let left = Left {
        keychain: Some(REASON.into()),
        file: None,
    };
    assert_eq!(forget(&server), left);
    // Oryn itself has forgotten it, though.
    assert_eq!(
        hurdle(call(&visit, &server, "/", None)),
        asks_password(false)
    );
}

#[test]
fn a_password_that_was_not_saved_is_told_with_the_next_folder_that_opens() {
    // One is a file, and the server hangs up at the other.
    let list = |path: &str| match path {
        "/" => Some("-rw-r--r-- 1 a b 5 Nov 22 2025 file\r\n".into()),
        "/hang" => None,
        _ => Some(String::new()),
    };
    for bad in ["/file", "/hang"] {
        let (server, _) = scripted_ftp(right_or_530, list);
        let store = mock::Store::new().unwrap();
        let (visit, _) = servers("/no/such/folder".into(), Keychain::of_test(store.clone()));
        assert_eq!(
            hurdle(call(&visit, &server, "/", None)),
            asks_password(false)
        );
        lock_up(&store);
        let Hurdle::Failed(_) = hurdle(call(&visit, &server, bad, remembered("right"))) else {
            panic!("{bad} asks");
        };
        assert_eq!(items(&store), []);
        let folder = call(&visit, &server, "/", None);
        let folder = folder.unwrap_or_else(|why| panic!("{why:?}"));
        assert_eq!(folder.trouble.as_deref(), Some(REASON));
        let folder = call(&visit, &server, "/", None);
        assert!(folder.is_ok_and(|folder| folder.trouble.is_none()));
    }
}

#[test]
fn nobody_waits_for_a_keychain_that_asks_the_user() {
    let (server, heard) = scripted_ftp(right_or_530, |_| Some(String::new()));
    let keychain = Keychain::of_test(mock::Store::new().unwrap());
    let servers = Servers::new("/no/such/folder".into(), keychain);
    // The system shows its dialog for another server.
    let busy = servers.keychain(&AtomicBool::new(false)).ok().unwrap();
    let stop = AtomicBool::new(false);
    let asks = Call {
        server: server.clone(),
        path: "/".into(),
        reply: None,
    };
    let other = Server {
        user: "other".into(),
        ..server.clone()
    };
    let answers = Call {
        server: other,
        path: "/".into(),
        reply: password("right"),
    };
    std::thread::scope(|scope| {
        let _stops = Stops(&stop);
        let waits = scope.spawn(|| servers.visit(&asks, &stop));
        until("nothing asks the server", || count(&heard, "PASS ") > 0);
        // What needs no keychain goes on.
        assert!(servers.visit(&answers, &AtomicBool::new(false)).is_ok());
        assert!(!waits.is_finished());
        stop.store(true, Ordering::Relaxed);
        assert_eq!(hurdle(waits.join().unwrap()), nobody_waits());
    });
    drop(busy);
}

#[test]
fn a_question_that_comes_back_goes_to_the_user() {
    let mut known = Known::default();
    known.take(&password("right").unwrap());
    let tried = known.said.clone();
    let asks = |known: &mut Known, tried: &Said| known.use_kept(tried, false, None, false);
    assert_eq!(asks(&mut known, &tried), Some(Keep::Offered));
    // Another folder may have a newer answer.
    assert_eq!(asks(&mut known, &Said::default()), None);
}

#[test]
fn what_the_user_says_meanwhile_is_not_remembered_before_it_led_in() {
    let mut said = Said::default();
    said.take(&remembered("old").unwrap());
    let old = said.clone();
    said.take(&remembered("new").unwrap());
    assert!(said.led_in(&old).is_empty());
    let new = said.clone();
    assert_eq!(said.led_in(&new).password.as_deref(), Some("new"));
    assert!(said.led_in(&new).is_empty(), "it is remembered once");
}

/// The test of a real SSH server runs in a process of its own, as libssh2 finds the agent of the
/// user through the environment.
#[cfg(unix)]
#[test]
fn a_real_ssh_server_is_looked_at() {
    let home = tempfile::tempdir().unwrap();
    let done = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "servers::tests::ssh::alone",
            "--ignored",
            "--nocapture",
        ])
        .env("HOME", home.path())
        .env("ORYN_DATA_DIR", home.path().join("data"))
        .env("SSH_AUTH_SOCK", home.path().join("no-agent"))
        .env(ssh::ALONE, "yes")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&done.stdout) + String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{said}");
    assert!(said.contains("1 passed"), "{said}");
}

#[cfg(unix)]
mod ssh {
    use std::io::Read;
    use std::net::{Shutdown, TcpStream};
    use std::sync::atomic::AtomicU16;

    use super::common::{fingerprint, keygen, serve, serve_with, start_sshd};
    use super::*;

    pub const ALONE: &str = "ORYN_TEST_ALONE";

    const HYBRID: &str = "mlkem768x25519-sha256";

    /// A way to a server that can break, and that can lead to another one.
    struct Way {
        port: u16,
        to: Arc<AtomicU16>,
        open: Arc<Mutex<Vec<TcpStream>>>,
    }

    impl Way {
        fn new(to: u16) -> Way {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let to = Arc::new(AtomicU16::new(to));
            let open: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
            let (target, streams) = (to.clone(), open.clone());
            std::thread::spawn(move || {
                for near in listener.incoming() {
                    let near = near.unwrap();
                    let far = TcpStream::connect(("127.0.0.1", target.load(Ordering::SeqCst)));
                    let far = far.unwrap();
                    for (from, to) in [(&near, &far), (&far, &near)] {
                        let (from, to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                        streams.lock().unwrap().push(from.try_clone().unwrap());
                        std::thread::spawn(move || pass(from, to));
                    }
                }
            });
            Way { port, to, open }
        }

        fn cut(&self) {
            for stream in self.open.lock().unwrap().drain(..) {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
    }

    fn pass(mut from: TcpStream, mut to: TcpStream) {
        let mut buffer = [0; 4096];
        while let Ok(read) = from.read(&mut buffer) {
            if read == 0 || to.write_all(&buffer[..read]).is_err() {
                break;
            }
        }
        let _ = to.shutdown(Shutdown::Both);
    }

    /// Whether the server of this machine takes `line` in its config. The key `host` is in `dir`.
    fn sshd_knows(dir: &Path, line: &str) -> bool {
        let config = dir.join("sshd_config_tried");
        let host = dir.join("host");
        std::fs::write(&config, format!("{line}\nHostKey {}\n", host.display())).unwrap();
        let mut tried = Command::new("/usr/sbin/sshd");
        let tried = tried.arg("-t").arg("-f").arg(&config).output();
        tried.is_ok_and(|out| out.status.success())
    }

    fn lock(key: &Path) {
        let mut change = Command::new("ssh-keygen");
        change.args(["-q", "-p", "-P", "", "-N", "open sesame", "-f"]);
        assert!(change.arg(key).output().unwrap().status.success());
    }

    #[test]
    #[ignore = "a_real_ssh_server_is_looked_at runs it"]
    fn alone() {
        assert!(std::env::var_os(ALONE).is_some(), "not with the real agent");
        old_passwords_move_at_the_start();
        a_password_that_leads_in_takes_another_one_out_of_the_old_file();
        let root = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(root.path()).unwrap();
        let Some((sshd, profile)) = start_sshd(&dir) else {
            return;
        };
        // Where sshd has it, this server takes only the key exchange that is safe from quantum
        // computers, so the question about its key and each new connection have to ask for it.
        // An older sshd takes what it has, as before.
        let only = format!("KexAlgorithms {HYBRID}");
        let mut sshd = Some(sshd);
        if sshd_knows(&dir, &only) {
            // The port has to be free first.
            drop(sshd.take());
            let host = dir.join("host");
            sshd = serve_with(&dir, profile.port, &[&host], &only)
                .or_else(|| serve(&dir, profile.port, &[&host]));
        }
        let Some(_sshd) = sshd else {
            return;
        };
        let way = Way::new(profile.port);
        let server = Server {
            port: way.port,
            ..there(&profile)
        };
        let ssh = dir.join("ssh");
        std::fs::create_dir(&ssh).unwrap();
        let served = dir.join("served");
        std::fs::create_dir_all(served.join("sub")).unwrap();
        std::fs::write(served.join("a.txt"), "12345").unwrap();
        std::os::unix::fs::symlink("sub", served.join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere", served.join("lost")).unwrap();
        let served = served.to_str().unwrap();
        let key = ssh.join("id_ed25519");
        std::fs::copy(dir.join("user"), &key).unwrap();
        lock(&key);

        let visit = visit(ssh.clone());
        let known_hosts = ssh.join("known_hosts");
        let trust = Reply::Trust(profile.expected_fingerprint.clone().unwrap());
        for _ in 0..2 {
            let Hurdle::Ask(Question::NewKey { kind, fingerprint }) =
                hurdle(call(&visit, &server, served, None))
            else {
                panic!("the key is not asked about");
            };
            assert_eq!(kind, "ssh-ed25519");
            assert_eq!(Some(fingerprint), profile.expected_fingerprint);
            assert!(!known_hosts.exists(), "nobody has said yes");
        }
        let ask = |wrong| {
            let key = key.clone();
            let keep = Keep::Offered;
            Hurdle::Ask(Question::Passphrase { key, wrong, keep })
        };
        assert_eq!(
            hurdle(call(&visit, &server, served, Some(trust))),
            ask(false)
        );
        assert!(known_hosts.is_file());
        let passphrase = |text: Option<&str>| {
            let (key, passphrase) = (key.clone(), text.map(Secret::new));
            Some(Reply::Passphrase {
                key,
                passphrase,
                remember: false,
            })
        };
        let wrong = passphrase(Some("sesame"));
        assert_eq!(hurdle(call(&visit, &server, served, wrong)), ask(true));
        // Without the key nothing is left, and then it is asked for again.
        let Hurdle::Failed(_) = hurdle(call(&visit, &server, served, passphrase(None))) else {
            panic!("it asks");
        };
        assert_eq!(hurdle(call(&visit, &server, served, None)), ask(false));
        let right = passphrase(Some("open sesame"));
        let folder = call(&visit, &server, served, right).unwrap_or_else(|why| panic!("{why:?}"));
        let right = [
            ("a.txt", false),
            ("link", true),
            ("lost", false),
            ("sub", true),
        ];
        assert_eq!(names(&folder), right);
        let start = call(&visit, &server, "", None).unwrap_or_else(|why| panic!("{why:?}"));
        assert!(start.path.starts_with('/'));
        for (path, words) in [("a.txt", "This is a file"), ("gone", "gone")] {
            let path = format!("{served}/{path}");
            let Hurdle::Failed(why) = hurdle(call(&visit, &server, &path, None)) else {
                panic!("it asks");
            };
            assert!(why.contains(words) && !why.contains('['), "{why}");
        }

        // One that is remembered opens the key after a restart, and only when the key of the server
        // is trusted.
        let store = mock::Store::new().unwrap();
        let start = || servers(ssh.clone(), Keychain::of_test(store.clone()));
        let keeps = Some(Reply::Passphrase {
            key: key.clone(),
            passphrase: Some(Secret::new("open sesame")),
            remember: true,
        });
        assert!(call(&start().0, &server, served, keeps).is_ok());
        let kept = items(&store);
        assert!(kept.len() == 1 && kept[0].1.contains("open sesame"));
        let (again, forget) = start();
        assert!(call(&again, &server, served, None).is_ok());
        lock_up(&store);
        let hosts = std::fs::read(&known_hosts).unwrap();
        std::fs::remove_file(&known_hosts).unwrap();
        let Hurdle::Ask(Question::NewKey { .. }) = hurdle(call(&start().0, &server, served, None))
        else {
            panic!("the key is not asked about");
        };
        assert!(
            store.inner.lock().unwrap().get_mut()[0]
                .inner
                .lock()
                .unwrap()
                .borrow()
                .error
                .is_some(),
            "the keychain was read before the server was known"
        );
        std::fs::write(&known_hosts, hosts).unwrap();
        let locked = Left {
            keychain: Some(REASON.into()),
            file: None,
        };
        assert_eq!(forget(&server), locked, "it was locked until now");
        assert_eq!(forget(&server), Left::default());
        assert!(items(&store).is_empty());
        assert_eq!(hurdle(call(&again, &server, served, None)), ask(false));

        way.cut();
        // The passphrase is still known, so nothing is asked again.
        assert!(call(&visit, &server, served, None).is_ok());

        // Now another server answers there.
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let other = keygen(&elsewhere, "other", "ed25519");
        let port = free_port();
        std::fs::copy(dir.join("user.pub"), elsewhere.join("user.pub")).unwrap();
        let _other = serve(&elsewhere, port, &[&other]).unwrap();
        way.to.store(port, Ordering::SeqCst);
        way.cut();
        for _ in 0..2 {
            let found = hurdle(call(&visit, &server, served, None));
            let Hurdle::Ask(Question::BadKey(why)) = found else {
                panic!("the changed key is taken: {found:?}");
            };
            assert!(why.contains("line 1 of"), "{why}");
        }
        // The user has made sure of it, and known_hosts says no more what the key was.
        std::fs::remove_file(&known_hosts).unwrap();
        let asks = Hurdle::Ask(Question::NewKey {
            kind: "ssh-ed25519".into(),
            fingerprint: fingerprint(&other),
        });
        assert_eq!(hurdle(call(&visit, &server, served, None)), asks);
        let trust = Some(Reply::Trust(fingerprint(&other)));
        assert!(call(&visit, &server, served, trust).is_ok());

        // This one hangs up at the first wrong password.
        let strict = dir.join("strict");
        std::fs::create_dir(&strict).unwrap();
        let host = keygen(&strict, "host", "ed25519");
        let port = free_port();
        let config = "MaxAuthTries 1\nPasswordAuthentication yes\nLogLevel VERBOSE";
        let _strict = serve_with(&strict, port, &[&host], config).unwrap();
        // Nobody on this machine, so that no real account sees a wrong password.
        let server = Server {
            user: "oryn-test-nobody".into(),
            port,
            ..server
        };
        std::fs::remove_file(&key).unwrap();
        let trust = Some(Reply::Trust(fingerprint(&host)));
        let asks = asks_password(false);
        let sent = || {
            let log = std::fs::read_to_string(strict.join("sshd.log")).unwrap();
            log.matches("Failed password").count()
        };
        assert_eq!(hurdle(call(&visit, &server, "", trust.clone())), asks);
        hurdle(call(&visit, &server, "", password("oops")));
        for _ in 0..2 {
            assert_eq!(hurdle(call(&visit, &server, "", None)), asks);
        }
        assert_eq!(sent(), 1);

        // A remembered one does not go to a server whose key is new by itself. After the server
        // hung up it waits for a yes too.
        let hosts = std::fs::read(&known_hosts).unwrap();
        std::fs::remove_file(&known_hosts).unwrap();
        let store = mock::Store::new().unwrap();
        let (again, _) = servers(ssh.clone(), with_password(&store, &server, "oops"));
        let has = asks_with(false, Keep::Has);
        assert_eq!(hurdle(call(&again, &server, "", trust)), has);
        assert_eq!(hurdle(call(&again, &server, "", None)), has);
        assert_eq!(sent(), 1);
        let Hurdle::Failed(_) = hurdle(call(&again, &server, "", yes())) else {
            panic!("it does not hang up");
        };
        assert_eq!(hurdle(call(&again, &server, "", None)), has);
        assert_eq!(sent(), 2);
        // By now the key is known.
        let (again, _) = servers(ssh.clone(), Keychain::of_test(store.clone()));
        let Hurdle::Failed(_) = hurdle(call(&again, &server, "", None)) else {
            panic!("it asks");
        };
        assert_eq!(sent(), 3);
        std::fs::write(&known_hosts, hosts).unwrap();

        // This one takes a password only as the answer to a question.
        let asking = dir.join("asking");
        std::fs::create_dir(&asking).unwrap();
        let port = free_port();
        let config = "KbdInteractiveAuthentication yes\nUsePAM yes\nLogLevel VERBOSE";
        let _asking = serve_with(&asking, port, &[&host], config).unwrap();
        let server = Server { port, ..server };
        let trust = Some(Reply::Trust(fingerprint(&host)));
        assert_eq!(hurdle(call(&visit, &server, "", trust)), asks);
        let wrong = asks_password(true);
        let refused = hurdle(call(&visit, &server, "", password("oops")));
        let log = std::fs::read_to_string(asking.join("sshd.log")).unwrap();
        assert_eq!(refused, wrong, "{log}");
        assert!(log.contains("Failed keyboard-interactive"), "{log}");
        assert_eq!(hurdle(call(&visit, &server, "", None)), asks);
    }

    fn old_passwords_move_at_the_start() {
        let data = PathBuf::from(std::env::var_os("ORYN_DATA_DIR").unwrap());
        std::fs::create_dir_all(&data).unwrap();
        let old = r#"[{"id": "1", "name": "box", "protocol": "Sftp", "host": "box.example",
            "port": 22, "username": "me", "auth_type": "Password", "password": "hunter2"}]"#;
        let file = data.join("remote_profiles.json");
        std::fs::write(&file, old).unwrap();
        let store = mock::Store::new().unwrap();
        let _servers = servers("/no/such/folder".into(), Keychain::of_test(store.clone()));
        until("it does not move", || {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            text.contains("box.example") && !text.contains("hunter2")
        });
        assert!(items(&store)[0].1.contains("hunter2"));
    }

    fn a_password_that_leads_in_takes_another_one_out_of_the_old_file() {
        let data = PathBuf::from(std::env::var_os("ORYN_DATA_DIR").unwrap());
        let file = data.join("remote_profiles.json");
        let in_file = || std::fs::read_to_string(&file).unwrap();
        let (server, _) = scripted_ftp(right_or_530, |_| Some(String::new()));
        let old = |password: &str| {
            format!(
                r#"[{{"id": "1", "name": "box", "protocol": "Ftp", "host": "127.0.0.1",
                "port": {}, "username": "me", "auth_type": "Password", "password": "{password}",
                "key_path": "/a/key", "passphrase": "sesame"}}]"#,
                server.port
            )
        };
        let has_gone = || {
            let text = in_file();
            text.contains("sesame") && !text.contains("hunter2") && !text.contains("\"password\"")
        };
        let start = |keychain| Servers::new("/no/such/folder".into(), keychain);
        let visit = |servers: &Servers, reply| {
            let (server, path) = (server.clone(), "/".into());
            let call = Call {
                server,
                path,
                reply,
            };
            servers.visit(&call, &AtomicBool::new(false))
        };
        let log_in_again = |servers: &Servers| {
            drop(servers.known().get_mut(&server).unwrap().idle.take());
            assert!(visit(servers, None).is_ok());
        };

        for reply in [remembered("right"), password("right")] {
            let store = mock::Store::new().unwrap();
            for keychain in [Keychain::of_test(store), Keychain::of_system()] {
                std::fs::write(&file, old("hunter2")).unwrap();
                let servers = start(keychain);
                let _ = hurdle(visit(&servers, None));
                assert_eq!(hurdle(visit(&servers, password("oops"))), {
                    let keep = servers.known()[&server].kept.clone().unwrap().err();
                    asks_with(true, keep.map_or(Keep::Offered, Keep::Cannot))
                });
                assert_eq!(in_file(), old("hunter2"), "none has led in");
                assert!(visit(&servers, reply.clone()).is_ok());
                assert!(has_gone(), "{}", in_file());
            }
        }

        // The one in the keychain has led in.
        std::fs::write(&file, old("hunter2")).unwrap();
        let store = mock::Store::new().unwrap();
        let servers = start(with_password(&store, &server, "right"));
        assert_eq!(hurdle(visit(&servers, None)), asks_with(false, Keep::Has));
        assert_eq!(in_file(), old("hunter2"));
        assert!(visit(&servers, yes()).is_ok());
        assert!(has_gone());

        // The same one waits for its move, as the keychain does not have it.
        std::fs::write(&file, old("right")).unwrap();
        let servers = start(Keychain::of_system());
        assert!(visit(&servers, remembered("right")).is_ok());
        assert_eq!(in_file(), old("right"));

        // A damaged file stays, and the next login tries again.
        std::fs::write(&file, "[{ hunter2").unwrap();
        log_in_again(&servers);
        assert_eq!(in_file(), "[{ hunter2");
        std::fs::write(&file, old("hunter2")).unwrap();
        log_in_again(&servers);
        assert!(has_gone());

        // The folder opens while the keychain is busy, and the next one sees to the file.
        std::fs::write(&file, old("hunter2")).unwrap();
        let busy = servers.keychain(&AtomicBool::new(false)).ok().unwrap();
        log_in_again(&servers);
        assert_eq!(in_file(), old("hunter2"));
        drop(busy);
        assert!(visit(&servers, None).is_ok());
        assert!(has_gone());
        std::fs::remove_file(&file).unwrap();
    }

    fn free_port() -> u16 {
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap().port()
    }
}
