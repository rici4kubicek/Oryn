//! What the window and its host tell each other about a server, and the dialogs
//! that ask the user before a connection goes on.

use std::path::{Path, PathBuf};

use organza::{El, NodeId, Slot, Ui, div, text};
use oryn_words::tr;

use crate::dialog::{self, Bar, field, labelled, title, typed};
use crate::kit::{Kit, SMALL, Tick, Ticked, at};
use crate::location::{Protocol, Server};
use crate::message::Message;
use crate::seal::Secret;

/// A folder on a server to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub server: Server,
    /// Empty for the folder that the user starts in.
    pub path: String,
    /// What the user said to the last [`Question`] about the server.
    pub reply: Option<Reply>,
}

/// What is in a folder on a server.
pub struct FarFolder {
    pub path: String,
    pub files: Vec<FarFile>,
    /// How many files are there besides, with names that nothing can be done with.
    pub left_out: usize,
    /// Why a password that the user wanted remembered is not.
    pub trouble: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FarFile {
    pub name: String,
    /// Whether it is a folder, or a link to one.
    pub folder: bool,
    pub link: bool,
    pub size: u64,
    /// The time of the last change, in seconds since 1970 in UTC, or 0 if the server
    /// does not say.
    pub modified: i64,
}

/// Why a folder on a server is not here yet.
#[derive(Debug, PartialEq, Eq)]
pub enum Hurdle {
    Ask(Question),
    /// It cannot be read, for this reason.
    Failed(String),
}

/// What only the user can say about a server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    /// Nobody has trusted this key yet. The answer is [`Reply::Trust`].
    NewKey { kind: String, fingerprint: String },
    /// The key is not the known one, or must not be used any more. These words say
    /// so, and there is no answer to it.
    BadKey(String),
    /// `wrong` says that the server did not take the last one.
    Password { wrong: bool, keep: Keep },
    /// The passphrase of a key file, with an answer without one to do without the key.
    Passphrase {
        key: PathBuf,
        wrong: bool,
        keep: Keep,
    },
}

impl Question {
    /// The key file whose passphrase it asks for.
    pub(crate) fn key(&self) -> Option<&Path> {
        match self {
            Question::Passphrase { key, .. } => Some(key),
            _ => None,
        }
    }
}

/// Whether what the user answers can be remembered in the keychain of the system.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Keep {
    Offered,
    /// It can, and the one that was remembered is what was not taken.
    Refused,
    /// A password is there. An answer without one sends it. It does not go out by itself
    /// when it would not be encrypted, when the user has just trusted the key of the
    /// server, or when the last login with it broke off.
    Has,
    /// It cannot, for this reason, which is a sentence.
    Cannot(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    /// The key with this fingerprint is the right one.
    Trust(String),
    /// Without a password it is the one that is remembered. See [`Keep::Has`].
    Password {
        password: Option<Secret>,
        remember: bool,
    },
    Passphrase {
        key: PathBuf,
        passphrase: Option<Secret>,
        remember: bool,
    },
}

pub(crate) struct ServerDialog {
    pub node: NodeId,
    /// The listing that waits for the answer.
    pub ticket: u32,
    kit: Kit,
    question: Question,
    plain: bool,
    field: Slot,
    tick: Tick,
    remember: bool,
    wrong: &'static str,
    bar: Bar,
}

impl ServerDialog {
    /// `remembers` says whether the user wanted the last answer remembered.
    pub fn open(
        ui: &mut Ui,
        kit: &Kit,
        ticket: u32,
        server: &Server,
        question: Question,
        remembers: bool,
    ) -> ServerDialog {
        let (slot, tick, bar) = (Slot::default(), Tick::default(), Bar::default());
        let words = |words: &str| text(words).text_color(kit.colors.muted);
        let secret = |label| {
            let field = field(kit, label, "", &slot).password();
            labelled(kit, label, field)
        };
        let fact = |label: &str, fact: &str| {
            let said = format!("{label}: {fact}");
            labelled(kit, label, text(fact).access_label(&said))
        };
        let kept = |label, keep: &Keep| {
            let tick = || tick.el(kit, label, Message::Remember);
            let forgets = tr!("Oryn forgets it when it quits.");
            let notes = match keep {
                Keep::Offered | Keep::Refused => {
                    vec![tr!("Otherwise Oryn forgets it when it quits.")]
                }
                Keep::Has => vec![tr!(
                    "Leave the field empty to send the password that Oryn remembers."
                )],
                Keep::Cannot(why) => vec![why.as_str(), forgets],
            };
            div()
                .flex_col()
                .gap(5.)
                .children((!matches!(keep, Keep::Cannot(_))).then(tick))
                .children(notes.into_iter().map(|words| {
                    let note = text(words).text_size(SMALL);
                    note.text_color(kit.colors.dim)
                }))
        };
        let refused = |keep: &Keep, words| {
            let refused = *keep == Keep::Refused;
            refused.then(|| text(words).text_color(kit.colors.danger))
        };
        // Everybody between here and the server can read it.
        let plain = server.protocol == Protocol::Ftp;
        let (head, parts): (_, Vec<El>) = match &question {
            Question::NewKey { kind, fingerprint } => (
                tr!("Trust this server?").to_string(),
                vec![
                    words(tr!(
                        "Oryn does not know its key yet. Compare it with the one that you got \
                         from whoever runs the server. If they differ, someone may stand between \
                         you and the server."
                    )),
                    fact(tr!("Server"), &server.to_string()),
                    fact(tr!("Kind of key"), kind),
                    fact(tr!("Fingerprint"), fingerprint),
                ],
            ),
            Question::BadKey(why) => (
                tr!("The key of the server is wrong").to_string(),
                vec![
                    fact(tr!("Server"), &server.to_string()),
                    text(why),
                    words(tr!("Oryn did not log in and sent no password.")),
                ],
            ),
            Question::Password { keep, .. } => {
                let mut parts = vec![
                    fact(tr!("Server"), &server.to_string()),
                    secret(tr!("Password")),
                ];
                let words = tr!("The server refused the password that Oryn remembered.");
                parts.extend(refused(keep, words));
                if plain {
                    parts.push(
                        text(tr!(
                            "The password is not encrypted. Others in the network can read it, \
                             and all files too. An address with sftp:// or ftps:// is safe, if \
                             the server has one."
                        ))
                        .text_color(kit.colors.danger),
                    );
                }
                parts.push(kept(tr!("Remember the password in the keychain"), keep));
                (
                    tr!("Password for {user}", user = server.shown_user()),
                    parts,
                )
            }
            Question::Passphrase { key, keep, .. } => {
                let mut parts = vec![
                    fact(tr!("Server"), &server.to_string()),
                    fact(tr!("Key"), &key.to_string_lossy()),
                    secret(tr!("Passphrase")),
                ];
                let words = tr!("The passphrase that Oryn remembered does not open the key.");
                parts.extend(refused(keep, words));
                parts.push(kept(tr!("Remember the passphrase in the keychain"), keep));
                (tr!("Passphrase for your key").to_string(), parts)
            }
        };
        // A small window does not have room for all.
        let content = div()
            .overflow_y_scroll()
            .flex_col()
            .gap(12.)
            .p(22.)
            .child(title(&head).flex_shrink_0())
            .children(parts.into_iter().map(El::flex_shrink_0));
        let wrong = match &question {
            Question::Password { wrong: true, .. } => tr!("Wrong password"),
            Question::Passphrase { wrong: true, .. } => tr!("Wrong passphrase"),
            _ => "",
        };
        let label = match wrong {
            "" => format!("{head} {server}"),
            wrong => format!("{wrong}. {head} {server}"),
        };
        let node = dialog::open(ui, kit, &label, (500., None), content, &bar);
        // One that is from the keychain the user has not ticked now.
        let typed = match &question {
            Question::Password { wrong, keep } | Question::Passphrase { wrong, keep, .. } => {
                *wrong && matches!(keep, Keep::Offered | Keep::Has)
            }
            Question::NewKey { .. } | Question::BadKey(_) => false,
        };
        let dialog = ServerDialog {
            node,
            ticket,
            kit: kit.clone(),
            question,
            plain,
            field: slot,
            tick,
            remember: remembers && typed,
            wrong,
            bar,
        };
        dialog.show(ui);
        match &dialog.question {
            Question::NewKey { .. }
            | Question::Password {
                wrong: false,
                keep: Keep::Has,
            } => dialog.bar.focus_cancel(ui),
            Question::BadKey(_) => {
                dialog.bar.offer_cancel(ui, false);
                dialog.bar.focus(ui);
            }
            _ => {
                ui.focus(at(&dialog.field));
                ui.reveal(at(&dialog.field));
            }
        }
        dialog
    }

    /// Shows that something else is typed now.
    pub fn retype(&mut self, ui: &mut Ui) {
        self.wrong = "";
        self.show(ui);
    }

    /// Shows what the button does with what is typed now.
    fn show(&self, ui: &mut Ui) {
        if self.can_remember() {
            let ticked = if self.remember {
                Ticked::Yes
            } else {
                Ticked::No
            };
            self.tick.show(ui, &self.kit, ticked);
        }
        let empty = self.is_empty(ui);
        let (go, works) = match &self.question {
            Question::NewKey { .. } => (tr!("Connect"), true),
            Question::BadKey(_) => (tr!("Close"), true),
            Question::Password { keep, .. } => {
                let go = if self.plain {
                    tr!("Send unencrypted")
                } else {
                    tr!("Log in")
                };
                (go, !empty || *keep == Keep::Has)
            }
            Question::Passphrase { .. } if empty => (tr!("Go on without it"), true),
            Question::Passphrase { .. } => (tr!("Open the key"), true),
        };
        let bad = !self.wrong.is_empty();
        self.bar.show(ui, &self.kit, go, works, self.wrong, bad);
    }

    /// Whether there is a tick to remember what is typed.
    fn can_remember(&self) -> bool {
        match &self.question {
            Question::Password { keep, .. } | Question::Passphrase { keep, .. } => {
                !matches!(keep, Keep::Cannot(_))
            }
            Question::NewKey { .. } | Question::BadKey(_) => false,
        }
    }

    pub fn turn_remember(&mut self, ui: &mut Ui) {
        self.remember = self.can_remember() && !self.remember;
        self.show(ui);
    }

    fn is_empty(&self, ui: &Ui) -> bool {
        let field = self.field.get();
        field.is_none_or(|field| ui.input_text(field).unwrap_or_default().is_empty())
    }

    /// What the user says, unless something is missing.
    pub fn reply(&self, ui: &Ui) -> Option<Reply> {
        let secret = || (!self.is_empty(ui)).then(|| Secret::new(&typed(ui, &self.field)));
        match &self.question {
            Question::NewKey { fingerprint, .. } => Some(Reply::Trust(fingerprint.clone())),
            Question::BadKey(_) => None,
            Question::Password { keep, .. } => {
                let password = secret();
                let remember = self.remember && password.is_some();
                let complete = password.is_some() || *keep == Keep::Has;
                complete.then_some(Reply::Password { password, remember })
            }
            Question::Passphrase { key, .. } => Some(Reply::Passphrase {
                key: key.clone(),
                passphrase: secret(),
                remember: self.remember,
            }),
        }
    }

    /// The listing, and the key file if it is about one, when the user wants the answer
    /// remembered.
    pub fn remembers(&self) -> Option<(u32, Option<PathBuf>)> {
        let key = self.question.key().map(Path::to_path_buf);
        self.remember.then_some((self.ticket, key))
    }

    /// Whether it only says something.
    pub fn is_warning(&self) -> bool {
        matches!(self.question, Question::BadKey(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_never_printed() {
        let reply = Reply::Password {
            password: Some(Secret::new("hunter2")),
            remember: true,
        };
        assert!(!format!("{reply:?}").contains("hunter2"));
    }
}
