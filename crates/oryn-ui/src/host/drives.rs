use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use oryn_words::translated;

use super::browser::{Answer, Outbox};
use super::work::BROKEN;
use crate::{Disk, Ejects};

const REST: Duration = Duration::from_secs(10);
/// How long the shell of the terminal and the programs behind a preview have to leave a disk.
const PARTING: Duration = Duration::from_millis(500);

pub trait Drives: Send + Sync {
    fn list(&self) -> Vec<(String, PathBuf)>;

    fn room(&self, drive: &Path) -> Option<Disk>;

    /// The drives that can be taken out.
    fn ejectable(&self) -> Vec<Stick>;

    /// Ejects the drive, if it is still the same one. It forces nothing, and may take a
    /// while.
    fn eject(&self, stick: &Stick) -> Parted;
}

/// A drive that can be taken out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stick {
    pub path: PathBuf,
    /// All drives of the same disk that go with it, and itself.
    pub parts: Vec<PathBuf>,
    /// Another drive at the same path has another one.
    pub id: String,
}

/// How an eject ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parted {
    /// The parts that are not there any more. After an error some can be gone too.
    pub gone: Vec<PathBuf>,
    pub done: Result<(), String>,
}

pub fn drives() -> Vec<(String, PathBuf)> {
    let disks = organza_files::disks().into_iter();
    disks.map(|disk| (disk.name, disk.path)).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Drive {
    pub name: String,
    pub path: PathBuf,
    pub room: Option<Disk>,
    stick: Option<Stick>,
}

pub(super) struct Board {
    source: Option<Arc<dyn Drives>>,
    pub known: Vec<Drive>,
    asked: BTreeSet<PathBuf>,
    listing: bool,
    looked: Option<Instant>,
    stale: bool,
    /// Whether to ask anew which drives can be taken out.
    asks_sticks: bool,
    /// The drives that are being ejected, with their names.
    leaving: Vec<(String, Stick)>,
}

impl Board {
    pub fn new(name: String, path: PathBuf) -> Board {
        let drive = Drive {
            name,
            path,
            room: None,
            stick: None,
        };
        Board {
            source: None,
            known: vec![drive],
            asked: BTreeSet::new(),
            listing: false,
            looked: None,
            stale: false,
            asks_sticks: true,
            leaving: Vec::new(),
        }
    }

    pub fn begin(&mut self, source: Option<Arc<dyn Drives>>) {
        self.source = source;
    }

    pub fn expire(&mut self) {
        self.stale = true;
    }

    pub fn look_at_once(&mut self) {
        self.looked = None;
    }

    pub fn look(&mut self, outbox: &Outbox, now: Instant) -> Option<Instant> {
        let source = self.source.clone()?;
        let next = self.looked.map(|looked| looked + REST);
        if let Some(next) = next.filter(|next| now < *next) {
            return self.stale.then_some(next);
        }
        self.looked = Some(now);
        self.stale = false;
        for drive in 0..self.known.len() {
            self.ask(outbox, drive);
        }
        if !self.listing {
            self.listing = true;
            outbox.start(move |_| Answer::Drives(source.list()));
        }
        None
    }

    fn ask(&mut self, outbox: &Outbox, drive: usize) {
        let path = &self.known[drive].path;
        if let Some(source) = self.source.clone()
            && self.asked.insert(path.clone())
        {
            let path = path.clone();
            outbox.start(move |_| {
                let room = source.room(&path);
                Answer::Room(path, room)
            });
        }
    }

    pub fn listed(&mut self, outbox: &Outbox, drives: Vec<(String, PathBuf)>) -> bool {
        self.listing = false;
        let old = std::mem::take(&mut self.known);
        let known = drives.into_iter().map(|(name, path)| {
            let mut same = old.iter().filter(|old| old.name == name);
            let same = same.find(|old| old.path == path);
            Drive {
                room: same.and_then(|old| old.room),
                stick: same.and_then(|old| old.stick.clone()),
                name,
                path,
            }
        });
        self.known = known.collect();
        for drive in 0..self.known.len() {
            let Drive { name, path, .. } = &self.known[drive];
            if !old.iter().any(|old| old.path == *path && old.name == *name) {
                self.ask(outbox, drive);
            }
        }
        let paths =
            |drives: &[Drive]| -> Vec<_> { drives.iter().map(|d| d.path.clone()).collect() };
        self.asks_sticks |= paths(&old) != paths(&self.known);
        if let Some(source) = self.source.clone()
            && std::mem::take(&mut self.asks_sticks)
        {
            // Apart from the list, which does not wait for it.
            outbox.start(move |_| Answer::Ejectable(source.ejectable()));
        }
        self.known != old
    }

    pub fn can_eject(&mut self, sticks: &[Stick]) {
        for drive in &mut self.known {
            let mut sticks = sticks.iter();
            drive.stick = sticks.find(|stick| stick.path == drive.path).cloned();
        }
    }

    pub fn ejects(&self, drive: &Drive) -> Ejects {
        let mut leaving = self.leaving.iter();
        match &drive.stick {
            _ if leaving.any(|(_, stick)| stick.parts.contains(&drive.path)) => Ejects::Now,
            Some(_) => Ejects::Can,
            None => Ejects::Never,
        }
    }

    /// The drive with its name, if it can be ejected and is not being ejected yet.
    pub fn to_eject(&self, path: &Path) -> Option<(String, Stick)> {
        let mut drives = self.known.iter();
        let drive = drives.find(|drive| drive.path == path && self.ejects(drive) == Ejects::Can)?;
        Some((drive.name.clone(), drive.stick.clone()?))
    }

    pub fn eject(&mut self, outbox: &Outbox, name: String, stick: Stick) {
        let Some(source) = self.source.clone() else {
            return;
        };
        self.leaving.push((name.clone(), stick.clone()));
        outbox.start(move |_| {
            thread::sleep(PARTING);
            let parted = catch_unwind(AssertUnwindSafe(|| source.eject(&stick)));
            let parted = parted.unwrap_or_else(|_| Parted {
                gone: Vec::new(),
                done: Err(translated(BROKEN).into()),
            });
            Answer::Ejected(name, stick, parted)
        });
    }

    pub fn ejected(&mut self, stick: &Stick, gone: &[PathBuf]) {
        self.leaving.retain(|(_, leaving)| leaving != stick);
        self.known.retain(|drive| !gone.contains(&drive.path));
        self.asks_sticks = true;
        self.look_at_once();
    }

    /// The name of a drive that is being ejected, if its parts are what `meets` asks for.
    pub fn leaving(&self, meets: impl Fn(&[PathBuf]) -> bool) -> Option<&str> {
        let mut leaving = self.leaving.iter();
        let (name, _) = leaving.find(|(_, stick)| meets(&stick.parts))?;
        Some(name)
    }

    /// The name of the drive that `path` is on, if it is being ejected.
    pub fn leaving_with(&self, path: &Path) -> Option<&str> {
        self.leaving(|parts| parts.iter().any(|part| path.starts_with(part)))
    }

    pub fn measured(&mut self, path: &Path, room: Option<Disk>) -> bool {
        self.asked.remove(path);
        let drive = self.known.iter_mut().find(|drive| drive.path == path);
        drive.is_some_and(|drive| std::mem::replace(&mut drive.room, room) != room)
    }
}

#[cfg(test)]
#[path = "drives_tests.rs"]
mod tests;
