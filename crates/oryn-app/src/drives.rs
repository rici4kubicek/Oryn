use std::path::{Path, PathBuf};

use oryn_core::disk_space::{disk_space, mount_of};
use oryn_core::sticks::{self, eject_stick};
use oryn_ui::Disk;
use oryn_ui::host::{self, Drives, Parted, Stick};

pub struct DiskDrives;

impl Drives for DiskDrives {
    fn list(&self) -> Vec<(String, PathBuf)> {
        let mut drives = host::drives();
        if cfg!(target_os = "linux") {
            let home = mount_of(&host::home());
            drives.extend(home.and_then(|home| own_drive(&home, &drives, room_of)));
        }
        drives
    }

    fn room(&self, drive: &Path) -> Option<Disk> {
        room_of(drive)
    }

    fn ejectable(&self) -> Vec<Stick> {
        let sticks = sticks::sticks(&host::home()).into_iter();
        let stick = |stick: sticks::Stick| Stick {
            path: stick.volume.mount,
            parts: stick.parts,
            id: stick.id,
        };
        sticks.map(stick).collect()
    }

    fn eject(&self, stick: &Stick) -> Parted {
        eject_of(stick, &sticks::sticks(&host::home()))
    }
}

fn eject_of(stick: &Stick, now: &[sticks::Stick]) -> Parted {
    let Stick { path, parts, id } = stick;
    let (gone, done) = eject_stick(path, parts, id, now);
    Parted { gone, done }
}

pub fn room_of(folder: &Path) -> Option<Disk> {
    let room = disk_space(folder).filter(|room| room.total > 0)?;
    Some(Disk {
        free: room.free,
        total: room.total,
    })
}

fn own_drive(
    mount: &Path,
    drives: &[(String, PathBuf)],
    room: impl Fn(&Path) -> Option<Disk>,
) -> Option<(String, PathBuf)> {
    let name = mount.file_name()?.to_string_lossy().into_owned();
    let total = room(mount)?.total;
    let is_part = |(_, path): &(String, PathBuf)| {
        path == mount || (path == Path::new("/") && room(path).is_some_and(|r| r.total == total))
    };
    (!drives.iter().any(is_part)).then(|| (name, mount.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use oryn_core::eject;
    use oryn_core::stats::Volume;

    use super::*;

    #[test]
    fn the_drives_have_the_disk_of_the_system_with_its_room() {
        let drives = DiskDrives.list();
        let home = host::home();
        let root = home.ancestors().last().unwrap();
        let system = drives.iter().find(|(_, path)| path == root).unwrap();
        assert!(!system.0.is_empty());
        let room = DiskDrives.room(root).unwrap();
        assert!(room.total > 0 && room.free <= room.total);
        assert_eq!(DiskDrives.room(&root.join("no such drive")), None);
    }

    #[test]
    fn a_home_folder_on_a_disk_of_its_own_is_a_drive() {
        let sizes = |path: &Path| {
            let total = match path.to_str()? {
                "/" | "/home/me" => 100,
                "/home" => 900,
                "/data" => 500,
                _ => return None,
            };
            Some(Disk { free: 1, total })
        };
        let drives = [
            ("File System".into(), "/".into()),
            ("data".into(), "/data".into()),
        ];
        let own = |mount: &str| own_drive(Path::new(mount), &drives, sizes);
        assert_eq!(own("/home"), Some(("home".into(), "/home".into())));
        for mount in ["/", "/data", "/home/me", "/gone"] {
            assert_eq!(own(mount), None, "{mount}");
        }
    }

    #[test]
    fn an_eject_says_what_is_gone_also_after_an_error() {
        fn busy(_: &eject::Cmd) -> Result<(), String> {
            Err("Unmount was dissented by PID 7 (/bin/zsh)".into())
        }
        let here = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        // A disk that is mounted on every computer.
        let stays = match cfg!(unix) {
            true => Path::new("/dev"),
            false => here.ancestors().last().unwrap(),
        };
        let volume = Volume {
            name: String::new(),
            mount: here.join("no such disk"),
            total: 1,
            free: 0,
            removable: true,
            network: false,
        };
        let stick = Stick {
            path: volume.mount.clone(),
            parts: vec![volume.mount.clone(), stays.into()],
            id: "one".into(),
        };
        let now = sticks::Stick {
            volume,
            parts: stick.parts.clone(),
            id: "one".into(),
        };
        let eject = || eject_of(&stick, std::slice::from_ref(&now));
        eject::set_runner(Some(|_| Ok(())));
        assert_eq!(eject().gone, stick.parts);
        eject::set_runner(Some(busy));
        let parted = eject();
        eject::set_runner(None);
        assert_eq!(parted.gone, stick.parts[..1]);
        let why = parted.done.unwrap_err();
        assert!(why.starts_with("zsh still uses it."), "{why}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_of_the_system_that_has_no_size_has_no_room() {
        assert_eq!(room_of(Path::new("/proc")), None);
    }
}
