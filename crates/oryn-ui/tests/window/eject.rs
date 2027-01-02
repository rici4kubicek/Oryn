use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use organza::{PointerButton, Role};
use oryn_ui::{Disk, Ejects, Mode, PlaceGroup, PlaceKind, Settings, SidebarPlace, Work};

use crate::closed::new_tab;
use crate::quick::lines;
use crate::search::{begin, bring, end, hit, tabs, works};
use crate::stage::{COMMAND, Stage};
use crate::terminal::{offered, toggle, went};

const USB: &str = "/usb";

/// A window with the folder of a disk that can be taken out, and with the inner disk.
fn stage() -> Stage {
    let mut stage = Stage::new(Mode::List);
    for (path, names) in [("/usb", vec!["Films/"]), ("/usb/Films", vec!["a.txt"])] {
        let names = names.into_iter().map(String::from).collect();
        stage.disk.push((path, names));
    }
    stage.show_usb(Ejects::Can);
    stage
}

impl Stage {
    fn show_usb(&mut self, ejects: Ejects) {
        let disk = |label: &str, path: &str, ejects| SidebarPlace {
            kind: PlaceKind::Disk,
            label: label.into(),
            path: path.into(),
            note: String::new(),
            room: Some(Disk {
                free: 1_000_000_000,
                total: 2_000_000_000,
            }),
            pinned: false,
            ejects,
        };
        let places = vec![
            disk("Inner", "/", Ejects::Never),
            disk("Stick", USB, ejects),
        ];
        let group = PlaceGroup {
            title: "Disks and servers".into(),
            places,
        };
        self.window.set_places(&mut self.ui, vec![group]);
        self.settle();
    }

    fn right_click(&mut self, label: &str) -> Vec<String> {
        let pos = self.button(label).bounds.center();
        self.press_with(PointerButton::Secondary, pos);
        let mut items = self.ui.access_tree();
        items.retain(|n| n.role == Role::MenuItem);
        items.into_iter().map(|n| n.label).collect()
    }

    /// What the command in the list of all commands asks for, if the list has it.
    fn command(&mut self) -> Option<Vec<Work>> {
        self.key_with("p", COMMAND);
        self.type_text("Eject the disk");
        let has_it = self.node(Role::ListItem, "Eject the disk").is_some();
        self.key(if has_it { "enter" } else { "escape" });
        self.settle();
        let mut works = works(self);
        works.retain(|work| !matches!(work, Work::FindOften { .. }));
        has_it.then_some(works)
    }

    fn let_go(&mut self) -> bool {
        self.let_go_of(&[USB])
    }

    fn let_go_of(&mut self, disks: &[&str]) -> bool {
        let disks: Vec<PathBuf> = disks.iter().map(PathBuf::from).collect();
        let gone = (self.window).let_go(&mut self.ui, &disks, Path::new("/home"));
        self.settle();
        gone
    }

    fn leave(&mut self) {
        (self.window).leave(&mut self.ui, &[USB.into()], Path::new("/home"));
        self.settle();
    }

    fn stay(&mut self) {
        self.window.stay(&[USB.into()]);
        self.settle();
    }
}

fn eject() -> Vec<Work> {
    vec![Work::Eject(USB.into())]
}

#[test]
fn a_right_click_offers_eject_only_on_a_disk_that_can_be_taken_out() {
    let mut stage = stage();
    assert!(stage.right_click("Inner").is_empty());
    assert_eq!(stage.right_click("Stick"), ["Eject"]);
    let item = stage.node(Role::MenuItem, "Eject").expect("the item");
    stage.click_at(item.bounds.center());
    stage.settle();
    assert_eq!(works(&mut stage), eject());
    assert_eq!(stage.window.path(), Some("/home"), "it opens nothing");
}

#[test]
fn the_row_says_that_the_disk_is_being_ejected_and_offers_nothing_meanwhile() {
    let mut stage = stage();
    assert_eq!(stage.button("Stick").help, "1.0 GB free of 2.0 GB");
    stage.window.visit(USB);
    stage.show_usb(Ejects::Now);
    assert_eq!(stage.button("Stick").help, "Ejecting…");
    assert_eq!(stage.button("Inner").help, "1.0 GB free of 2.0 GB");
    assert!(stage.right_click("Stick").is_empty());
    assert_eq!(stage.command(), None);
}

#[test]
fn the_command_ejects_the_disk_of_the_open_folder() {
    let mut stage = stage();
    assert_eq!(stage.command(), None, "the inner disk stays");
    stage.window.visit("/usb/Films");
    stage.settle();
    assert_eq!(stage.command(), Some(eject()));
}

#[test]
fn tabs_and_panes_on_a_disk_that_is_gone_go_to_another_folder() {
    let mut stage = stage();
    new_tab(&mut stage, "/usb/Films");
    new_tab(&mut stage, "/home/Photos");
    stage.key_with("\\", COMMAND);
    stage.settle();
    stage.window.visit(USB);
    stage.settle();
    assert!(stage.let_go());
    stage.leave();
    assert_eq!(stage.window.path(), Some("/home"));
    let open: Vec<String> = stage.window.folders().map(String::from).collect();
    assert!(!open.iter().any(|path| path.starts_with(USB)), "{open:?}");
    assert!(open.iter().any(|path| path == "/home/Photos"), "{open:?}");
    assert!(!tabs(&stage).contains(&"Films".into()));
}

#[test]
fn the_shell_leaves_the_disk_and_comes_back_if_the_disk_stays() {
    let (mut stage, shell) = offered(stage());
    shell.waits.set(true);
    toggle(&mut stage);
    stage.window.visit("/usb/Films");
    stage.settle();
    assert_eq!(went(&shell), ["/usb/Films"]);
    assert!(stage.let_go());
    stage.window.visit(USB);
    stage.settle();
    assert_eq!(went(&shell), ["/home"], "it does not go back at once");
    stage.stay();
    assert_eq!(went(&shell), ["/usb"]);
}

#[test]
fn a_shell_that_cannot_leave_the_disk_is_left_alone() {
    let (mut stage, shell) = offered(stage());
    shell.waits.set(true);
    toggle(&mut stage);
    stage.window.visit(USB);
    stage.settle();
    went(&shell);
    shell.waits.set(false);
    assert!(!stage.let_go());
    stage.window.visit("/home");
    stage.settle();
    assert!(!stage.let_go(), "it is still there");
    shell.waits.set(true);
    assert!(stage.let_go());
}

#[test]
fn a_shell_in_another_folder_stays_where_it_is() {
    let (mut stage, shell) = offered(stage());
    toggle(&mut stage);
    assert!(stage.let_go());
    assert!(went(&shell).is_empty());
}

#[test]
fn a_search_that_goes_through_the_disk_ends_and_others_go_on() {
    for (folder, ends) in [(USB, true), ("/", true), ("/home", false)] {
        let mut stage = stage();
        stage.window.visit(folder);
        stage.settle();
        let ticket = begin(&mut stage, "a");
        bring(&mut stage, ticket, vec![hit(folder, "a.txt", 1)]);
        assert!(stage.let_go());
        assert_eq!(stage.window.searching().is_none(), ends, "{folder}");
    }
}

#[test]
fn results_look_again_when_a_disk_is_gone() {
    let mut stage = stage();
    let ticket = begin(&mut stage, "a");
    bring(&mut stage, ticket, vec![hit("/usb/Films", "a.txt", 1)]);
    end(&mut stage, ticket, false, 0);
    assert!(stage.let_go());
    assert!(stage.window.next_look().is_none());
    stage.leave();
    let look = stage.window.next_look().expect("it looks");
    assert_eq!(look.found.len(), 1);
}

#[test]
fn folders_are_not_counted_while_their_disk_is_being_ejected() {
    let mut stage = stage();
    let settings = Settings {
        folder_sizes: true,
        ..Settings::default()
    };
    stage.window.set_settings(&mut stage.ui, settings, None);
    for folder in [USB, "/"] {
        stage.window.visit(folder);
        stage.settle();
        let jobs = std::iter::from_fn(|| stage.window.next_job());
        let job = jobs.last().expect("it counts");
        assert!(!job.stop.load(Ordering::Relaxed));
        assert!(stage.let_go());
        assert!(job.stop.load(Ordering::Relaxed), "the count ends");
        assert!(stage.window.next_job().is_none());
        stage.stay();
        assert!(stage.window.next_job().is_some(), "it counts again");
    }
    stage.window.visit("/home");
    stage.settle();
    let job = stage.window.next_job().expect("it counts");
    assert!(stage.let_go());
    assert!(!job.stop.load(Ordering::Relaxed), "it is elsewhere");
}

#[test]
fn all_parts_of_a_disk_are_let_go() {
    let (mut stage, shell) = offered(stage());
    shell.waits.set(true);
    toggle(&mut stage);
    stage.window.visit("/usb/Films");
    stage.settle();
    went(&shell);
    assert!(stage.let_go_of(&["/other", USB]));
    assert_eq!(went(&shell), ["/home"]);
}

#[test]
fn quick_view_closes_before_a_disk_can_be_ejected() {
    let mut stage = stage();
    stage.window.visit("/usb/Films");
    stage.settle();
    let request = stage.quick("a.txt");
    stage.answer(request.ticket, Ok(lines(&["a"])));
    assert!(stage.node(Role::Button, "Stick").is_none(), "it is covered");
    stage.key_with("p", COMMAND);
    assert!(stage.node(Role::Dialog, "All commands").is_none());
    stage.key("escape");
    assert!(stage.view().is_none());
    assert_eq!(stage.right_click("Stick"), ["Eject"]);
}
