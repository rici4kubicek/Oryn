//! The disks that can be taken out, and what goes with them.

use std::path::{Path, PathBuf};

use crate::eject::{self, is_mounted};
use crate::stats::{list_volumes, Volume};
use oryn_words::tr;

/// A volume on a disk that can be taken out.
#[derive(Clone, Debug)]
pub struct Stick {
    pub volume: Volume,
    /// Where the volumes are that go when this one is ejected, with its own place.
    pub parts: Vec<PathBuf>,
    /// Another volume at the same place has another id.
    pub id: String,
}

/// A volume and the disk that it is on.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Part {
    mount: PathBuf,
    disk: String,
    id: String,
}

pub fn sticks(home: &Path) -> Vec<Stick> {
    let volumes = list_volumes();
    let parts = parts(&volumes);
    taken_out(volumes, &parts, home, cfg!(target_os = "macos"))
}

/// Without the disks that the system or the folder `home` is on. `together` is whether
/// the system ejects all volumes of a disk.
fn taken_out(volumes: Vec<Volume>, parts: &[Part], home: &Path, together: bool) -> Vec<Stick> {
    let real = home.canonicalize().unwrap_or_else(|_| home.into());
    // The home folder is below the root of the system too.
    let stays = |part: &Path| home.starts_with(part) || real.starts_with(part);
    let removable = volumes.into_iter().filter(|volume| volume.removable);
    let stick = |volume: Volume| {
        let own = parts.iter().find(|part| part.mount == volume.mount)?;
        let same = parts.iter().filter(|part| part.disk == own.disk);
        let same: Vec<_> = same.map(|part| part.mount.clone()).collect();
        (!same.iter().any(|part| stays(part))).then(|| Stick {
            parts: match together {
                true => same,
                false => vec![own.mount.clone()],
            },
            id: own.id.clone(),
            volume,
        })
    };
    removable.filter_map(stick).collect()
}

/// Ejects the volume at `mount`, if it is still the one with this id and these parts. One
/// that is gone already with all its parts needs nothing more.
/// Returns the parts that are gone, also after an error, and the error for the user.
pub fn eject_stick(
    mount: &Path,
    parts: &[PathBuf],
    id: &str,
    now: &[Stick],
) -> (Vec<PathBuf>, Result<(), String>) {
    let same = |stick: &&Stick| stick.volume.mount == mount;
    let done = match now.iter().find(same) {
        _ if !parts.iter().any(|part| is_mounted(part)) => Ok(()),
        Some(stick) if stick.id == id && stick.parts == parts => eject::eject(&stick.volume),
        None if is_mounted(mount) => {
            Err(tr!("The system does not tell about this disk now. Try again").into())
        }
        _ => Err(tr!("The disk there has changed. Try again").into()),
    };
    let gone = parts
        .iter()
        .filter(|part| done.is_ok() || !is_mounted(part));
    (gone.cloned().collect(), done)
}

#[cfg(target_os = "macos")]
fn parts(_: &[Volume]) -> Vec<Part> {
    use std::process::{Command, Stdio};
    let said = |command: &mut Command| {
        let (_, [said, _]) = eject::finish(command, eject::DEADLINE).ok()?;
        Some(said)
    };
    let list = || {
        let mut list = Command::new("diskutil");
        let list = said(list.args(["list", "-plist"]).stdin(Stdio::null()))?;
        let mut json = Command::new("plutil");
        let json = said(json.args(["-convert", "json", "-o", "-", "-"]).stdin(list))?;
        serde_json::from_reader(json).ok()
    };
    list().map(|all| listed(&all)).unwrap_or_default()
}

/// The mounted volumes in the list of `diskutil`. APFS has its volumes on a disk of their
/// own, which says on which real disk it is.
#[cfg(any(target_os = "macos", test))]
fn listed(all: &serde_json::Value) -> Vec<Part> {
    use serde_json::Value;
    let many = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let mut parts = Vec::new();
    for disk in many(&all["AllDisksAndPartitions"]) {
        let store = &disk["APFSPhysicalStores"][0]["DeviceIdentifier"];
        let on = match store.as_str() {
            Some(store) => whole(store).to_string(),
            None => text(&disk["DeviceIdentifier"]),
        };
        let inside = ["Partitions", "APFSVolumes"].map(|key| many(&disk[key]));
        // A disk without partitions is a volume itself.
        for volume in inside.concat().iter().chain([&disk]) {
            let Some(mount) = volume["MountPoint"].as_str() else {
                continue;
            };
            let keys = ["DeviceIdentifier", "VolumeUUID", "DiskUUID", "VolumeName"];
            let id = keys.map(|key| text(&volume[key])).join(" ");
            parts.push(Part {
                mount: mount.into(),
                disk: on.clone(),
                id: format!("{id} {}", volume["Size"]),
            });
        }
    }
    parts
}

/// `disk4` of `disk4s1`.
#[cfg(any(target_os = "macos", test))]
fn whole(device: &str) -> &str {
    let number = device.trim_start_matches("disk");
    let end = number.find('s').unwrap_or(number.len());
    &device[..device.len() - number.len() + end]
}

#[cfg(target_os = "linux")]
fn parts(volumes: &[Volume]) -> Vec<Part> {
    use std::fs;
    let mounts = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let names = fs::read_dir("/dev/disk/by-uuid");
    let names: Vec<_> = names.into_iter().flatten().flatten().collect();
    let part = |volume: &Volume| {
        let device = crate::eject::device_for(&mounts, &volume.mount)?;
        let device = Path::new(&device).canonicalize().ok()?;
        let is_it = |link: &&fs::DirEntry| link.path().canonicalize().is_ok_and(|to| to == device);
        let uuid = names.iter().find(is_it).map(fs::DirEntry::file_name);
        let known = Path::new("/sys/class/block").join(device.file_name()?);
        let known = known.canonicalize().ok()?;
        let disk = match known.join("partition").exists() {
            true => known.parent()?,
            false => &known,
        };
        Some(Part {
            mount: volume.mount.clone(),
            disk: disk.to_string_lossy().into(),
            id: format!("{} {uuid:?} {}", device.display(), volume.total),
        })
    };
    volumes.iter().filter_map(part).collect()
}

#[cfg(windows)]
fn parts(volumes: &[Volume]) -> Vec<Part> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::GetVolumeInformationW;
    let part = |volume: &Volume| {
        let (root, mut serial) = (HSTRING::from(volume.mount.as_path()), 0u32);
        let serial_of = Some(&mut serial as *mut _);
        unsafe { GetVolumeInformationW(&root, None, serial_of, None, None, None) }.ok()?;
        Some(Part {
            mount: volume.mount.clone(),
            disk: volume.mount.to_string_lossy().into(),
            id: format!("{serial} {}", volume.total),
        })
    };
    let removable = volumes.iter().filter(|volume| volume.removable);
    removable.filter_map(part).collect()
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn parts(_: &[Volume]) -> Vec<Part> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(mount: &str, removable: bool) -> Volume {
        Volume {
            name: String::new(),
            mount: mount.into(),
            total: 1,
            free: 0,
            removable,
            network: false,
        }
    }

    fn part(mount: &str, disk: &str) -> Part {
        Part {
            mount: mount.into(),
            disk: disk.into(),
            id: format!("id of {mount}"),
        }
    }

    fn found(home: &str, together: bool) -> Vec<(String, usize)> {
        let all = [
            ("/", "disk1", true),
            ("/Volumes/Beside", "disk1", true),
            ("/Volumes/A", "disk4", true),
            ("/Volumes/B", "disk4", true),
            ("/Volumes/Inner", "disk2", false),
        ];
        let volumes = all.map(|(mount, _, removable)| volume(mount, removable));
        let mut volumes = Vec::from(volumes);
        volumes.push(volume("/Volumes/Unknown", true));
        let mut parts = Vec::from(all.map(|(mount, disk, _)| part(mount, disk)));
        // It is not in the list of volumes, and goes all the same.
        parts.push(part("/Volumes/Hidden", "disk4"));
        let sticks = taken_out(volumes, &parts, Path::new(home), together).into_iter();
        let shown = |stick: Stick| {
            let mount = stick.volume.mount.to_string_lossy().into_owned();
            (mount, stick.parts.len())
        };
        sticks.map(shown).collect()
    }

    #[test]
    fn a_disk_has_all_its_volumes_and_never_the_system_or_the_home_folder() {
        let both = |parts| [("/Volumes/A".into(), parts), ("/Volumes/B".into(), parts)];
        assert_eq!(found("/Users/me", true), both(3));
        assert_eq!(found("/Users/me", false), both(1));
        for together in [true, false] {
            assert_eq!(found("/Volumes/B/me", together), []);
        }
    }

    #[test]
    fn apfs_volumes_belong_to_the_real_disk() {
        let all = serde_json::json!({"AllDisksAndPartitions": [
            {"DeviceIdentifier": "disk14", "Partitions": [
                {"DeviceIdentifier": "disk14s1"},
                {"DeviceIdentifier": "disk14s2", "MountPoint": "/Volumes/Old", "Size": 7,
                 "VolumeUUID": "U1", "VolumeName": "Old"},
            ]},
            {"DeviceIdentifier": "disk15", "Partitions": [],
             "APFSPhysicalStores": [{"DeviceIdentifier": "disk14s1"}],
             "APFSVolumes": [
                {"DeviceIdentifier": "disk15s1", "MountPoint": "/Volumes/A"},
                {"DeviceIdentifier": "disk15s2"},
             ]},
            {"DeviceIdentifier": "disk16", "MountPoint": "/Volumes/Plain"},
        ]});
        let parts = listed(&all);
        let shown = parts
            .iter()
            .map(|part| (part.mount.to_str().unwrap(), &part.disk[..]));
        let right = [
            ("/Volumes/Old", "disk14"),
            ("/Volumes/A", "disk14"),
            ("/Volumes/Plain", "disk16"),
        ];
        assert_eq!(shown.collect::<Vec<_>>(), right);
        assert_eq!(parts[0].id, "disk14s2 U1  Old 7");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_disk_of_the_system_is_known_and_cannot_be_taken_out() {
        assert!(parts(&[]).iter().any(|part| part.mount == Path::new("/")));
        let sticks = sticks(Path::new("/Users/me"));
        assert!(sticks
            .iter()
            .all(|stick| stick.volume.mount != Path::new("/")));
    }

    #[test]
    fn another_disk_at_the_same_place_is_not_ejected() {
        // It is mounted on every computer, and no test reaches a tool that ejects it.
        let mount = Path::new(if cfg!(windows) { "C:\\" } else { "/dev" });
        let stick = Stick {
            volume: volume(mount.to_str().unwrap(), true),
            parts: vec![mount.into()],
            id: "one".into(),
        };
        let parts = stick.parts.clone();
        let both = [mount.to_path_buf(), "/Volumes/B".into()];
        let changed = Err("The disk there has changed. Try again".to_string());
        let eject = |parts: &[PathBuf], id: &str| {
            eject_stick(mount, parts, id, std::slice::from_ref(&stick)).1
        };
        assert_eq!(eject(&parts, "another"), changed);
        assert_eq!(eject(&both, "one"), changed, "another volume was mounted");
        let untold = (
            Vec::new(),
            Err("The system does not tell about this disk now. Try again".into()),
        );
        assert_eq!(eject_stick(mount, &parts, "one", &[]), untold);
    }

    #[test]
    fn a_disk_that_is_gone_already_is_ejected_only_with_all_its_parts() {
        let gone = Path::new("/definitely/not/mounted");
        let parts = [gone.to_path_buf(), "/not/mounted/either".into()];
        let ejected = (parts.to_vec(), Ok(()));
        assert_eq!(eject_stick(gone, &parts, "one", &[]), ejected);
        let root = if cfg!(windows) { "C:\\" } else { "/dev" };
        let parts = [gone.to_path_buf(), root.into()];
        let changed = Err("The disk there has changed. Try again".into());
        let partly = (vec![gone.to_path_buf()], changed);
        assert_eq!(eject_stick(gone, &parts, "one", &[]), partly);
    }
}
