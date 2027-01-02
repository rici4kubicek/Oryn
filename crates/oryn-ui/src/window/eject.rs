//! Ejecting a disk, and what the window has open on it.

use std::path::{Path, PathBuf};

use organza::Ui;

use super::Window;
use crate::folder::{Place, Tab, Travel};
use crate::location::Location;
use crate::results::State;
use crate::sidebar::{Ejects, PlaceKind, SidebarPlace};
use crate::work::Work;

pub(super) fn is_on(disk: &Path, place: &Location) -> bool {
    place
        .here()
        .is_some_and(|path| Path::new(path).starts_with(disk))
}

/// Whether the folder is on one of the disks, or one of them is in it.
pub(super) fn meets(disks: &[PathBuf], folder: &Location) -> bool {
    let holds =
        |disk: &PathBuf| !folder.is_nowhere() && folder.here().is_some_and(|f| disk.starts_with(f));
    disks.iter().any(|disk| is_on(disk, folder) || holds(disk))
}

impl Window {
    fn disks(&self) -> impl Iterator<Item = &SidebarPlace> {
        let places = self.places.iter().flat_map(|group| &group.places);
        places.filter(|place| place.kind == PlaceKind::Disk)
    }

    /// The disk that the open folder is on, if it can be ejected.
    pub(super) fn disk_to_eject(&self) -> Option<&Location> {
        let folder = self.pane.open().root();
        let here =
            |disk: &&SidebarPlace| disk.path.local().is_some_and(|disk| is_on(&disk, folder));
        // One disk can be mounted in a folder of another.
        let length = |disk: &&SidebarPlace| disk.path.here().map(str::len);
        let disk = self.disks().filter(here).max_by_key(length)?;
        (disk.ejects == Ejects::Can).then_some(&disk.path)
    }

    pub(super) fn ask_to_eject(&mut self, disk: Option<Location>) {
        let disk = disk.or_else(|| self.disk_to_eject().cloned());
        if let Some(disk) = disk.and_then(|disk| disk.local()) {
            self.jobs.ask(Work::Eject(disk));
        }
    }

    /// Whether the folder is on a disk that is being ejected.
    pub(super) fn is_ejecting(&self, folder: &Location) -> bool {
        self.leaving.iter().any(|disk| is_on(disk, folder))
    }

    /// Ends what keeps the disks from being ejected, until [`Window::leave`] or
    /// [`Window::stay`]: searches and counts of folders there, and the shell of the
    /// terminal goes to the folder `to`. False if the shell cannot leave, and then nothing
    /// ends.
    pub fn let_go(&mut self, ui: &mut Ui, disks: &[PathBuf], to: &Path) -> bool {
        self.hear(ui);
        if !self.drawer.leave(ui, disks, to) {
            return false;
        }
        self.leaving.extend_from_slice(disks);
        let there = |tab: &Tab| {
            let results = tab.open.results.as_ref()?;
            let there = results.is_searching() && meets(disks, &results.search.folder);
            there.then_some(results.ticket)
        };
        let ticket = self.panes().flat_map(|pane| &pane.tabs).find_map(there);
        if let Some(ticket) = ticket {
            self.end_search(ui, ticket, State::Stopped);
        }
        true
    }

    /// The disks are gone. Their folders make way for the folder `to`.
    pub fn leave(&mut self, ui: &mut Ui, disks: &[PathBuf], to: &Path) {
        self.hear(ui);
        self.leaving.retain(|disk| !disks.contains(disk));
        let panes = std::iter::once(&mut self.pane).chain(&mut self.other);
        for tab in panes.flat_map(|pane| &mut pane.tabs) {
            if let Some(results) = &mut tab.open.results {
                results.look_again();
            } else if goes_with(tab, disks) {
                self.lists.ask(tab, Place::At(to.into()), Travel::To);
            }
        }
    }

    /// The disks were not ejected, so all goes on as before.
    pub fn stay(&mut self, disks: &[PathBuf]) {
        self.leaving.retain(|disk| !disks.contains(disk));
        let on = |folder: &Path| disks.iter().any(|disk| folder.starts_with(disk));
        let folders = self.folders().map(String::from);
        let folders: Vec<_> = folders.filter(|folder| on(Path::new(folder))).collect();
        folders.iter().for_each(|folder| self.changed(folder));
        self.drawer.come_along();
    }
}

/// Whether the tab shows a folder of the disks and is not on its way to another place.
fn goes_with(tab: &Tab, disks: &[PathBuf]) -> bool {
    let there = |path: &Location| disks.iter().any(|disk| is_on(disk, path));
    tab.path().is_some_and(there) && (!tab.leaves() || there(&tab.asked))
}
