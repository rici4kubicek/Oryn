use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use oryn_words::tr;
use parking_lot::Mutex;

use crate::family::Family;
use crate::stats::{drive_letter, Volume};
use crate::tools::launch::Os;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
}

impl Cmd {
    fn new(program: &str, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
        }
    }
}

pub type Runner = fn(&Cmd) -> Result<(), String>;

static RUNNER: Mutex<Option<Runner>> = Mutex::new(None);

/// A test must not eject a real disk.
const IN_TEST: bool = cfg!(any(test, feature = "test-support"));

/// Longer than the minute after which `diskutil` gives up by itself.
pub(crate) const DEADLINE: Duration = Duration::from_secs(90);

const NETWORK_FS: [&str; 12] = [
    "cifs",
    "smbfs",
    "smb3",
    "afpfs",
    "webdav",
    "davfs",
    "davfs2",
    "sshfs",
    "fuse.sshfs",
    "9p",
    "ncpfs",
    "afs",
];

pub fn is_network_fs(name: &str) -> bool {
    let name = name.trim().to_lowercase();
    name.starts_with("nfs") || NETWORK_FS.contains(&name.as_str())
}

pub fn ejectable(v: &Volume) -> bool {
    v.removable || v.network
}

pub fn set_runner(runner: Option<Runner>) {
    *RUNNER.lock() = runner;
}

pub fn device_for(mounts: &str, mount: &Path) -> Option<String> {
    mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?, fields.next()?))
        })
        .filter(|(device, at)| device.starts_with("/dev/") && Path::new(&unescape(at)) == mount)
        .map(|(device, _)| unescape(device))
        .next_back()
}

fn unescape(field: &str) -> String {
    field
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

pub fn plan(v: &Volume, os: Os, device: Option<&str>, has_udisks: bool) -> Vec<Cmd> {
    let mount = v.mount.to_string_lossy().into_owned();
    let sync = Cmd::new("sync", &[]);
    match os {
        // diskutil and udisks write what is left by themselves.
        Os::Mac if v.removable => vec![Cmd::new("diskutil", &["eject", &mount])],
        Os::Mac => vec![sync, Cmd::new("diskutil", &["unmount", &mount])],
        Os::Linux => match device {
            Some(dev) if v.removable && has_udisks => vec![
                Cmd::new("udisksctl", &["unmount", "-b", dev]),
                Cmd::new("udisksctl", &["power-off", "-b", dev]),
            ],
            _ => vec![sync, Cmd::new("umount", &[&mount])],
        },
        Os::Windows => {
            let target = windows_target(&mount);
            if v.removable {
                let script = format!(
                    "(New-Object -ComObject Shell.Application).Namespace(17).ParseName('{target}').InvokeVerb('Eject'); Start-Sleep -Seconds 2; if (Test-Path '{target}\\') {{ [Console]::Error.WriteLine('The drive is still in use'); exit 1 }}"
                );
                vec![Cmd::new("powershell", &["-NoProfile", "-Command", &script])]
            } else {
                vec![Cmd::new("net", &["use", &target, "/delete"])]
            }
        }
    }
}

fn windows_target(mount: &str) -> String {
    match drive_letter(mount) {
        Some(letter) => format!("{letter}:"),
        None => mount.into(),
    }
}

pub fn plan_here(v: &Volume) -> Vec<Cmd> {
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let device = device_for(&mounts, &v.mount);
    plan(v, Os::current(), device.as_deref(), on_path("udisksctl"))
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// Ejects the volume and forces nothing. The error is for the user. The volume can be
/// gone all the same, which [`is_mounted`] tells.
pub fn eject(v: &Volume) -> Result<(), String> {
    plan_here(v).iter().try_for_each(step)
}

fn step(cmd: &Cmd) -> Result<(), String> {
    run(std::slice::from_ref(cmd)).map_err(|told| trouble(cmd, &told))
}

fn trouble(cmd: &Cmd, told: &str) -> String {
    match cmd.args.first() {
        // Nothing of the volume is in use any more, as it is unmounted.
        Some(verb) if verb == "power-off" => tr!("The system did not switch it off").into(),
        _ => why(told),
    }
}

#[cfg(unix)]
pub fn is_mounted(mount: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let device = |path: &Path| path.metadata().ok().map(|facts| facts.dev());
    let own = device(mount);
    own.is_some() && own != mount.parent().and_then(device)
}

#[cfg(not(unix))]
pub fn is_mounted(mount: &Path) -> bool {
    mount.exists()
}

/// What the system told in plain words, with the program that uses the disk if it named one.
fn why(told: &str) -> String {
    let told = told.trim();
    if let Some(program) = dissenter(told) {
        return tr!(
            "{program} still uses it. Close what it has open there, and try again",
            program = program
        );
    }
    let lower = told.to_lowercase();
    if ["busy", "in use", "dissented"]
        .iter()
        .any(|word| lower.contains(word))
    {
        return tr!("A program still uses it. Close what is open there, and try again").into();
    }
    told.into()
}

/// The program that macOS names, as in `Unmount was dissented by PID 612 (/bin/zsh)`.
fn dissenter(told: &str) -> Option<&str> {
    let (_, after) = told.split_once("dissented by PID ")?;
    let (_, program) = after.lines().next()?.split_once('(')?;
    let program = program.strip_suffix(')')?;
    // The system itself has no path.
    let (_, name) = program.rsplit_once('/')?;
    (!name.is_empty()).then_some(name)
}

pub fn run(cmds: &[Cmd]) -> Result<(), String> {
    let usual = if IN_TEST { refuse } else { system };
    let runner = (*RUNNER.lock()).unwrap_or(usual);
    run_with(cmds, runner)
}

pub fn run_with(cmds: &[Cmd], runner: Runner) -> Result<(), String> {
    cmds.iter().try_for_each(runner)
}

fn refuse(cmd: &Cmd) -> Result<(), String> {
    Err(format!("{} does not run in a test", cmd.program))
}

fn system(cmd: &Cmd) -> Result<(), String> {
    within(cmd, DEADLINE)
}

fn within(cmd: &Cmd, most: Duration) -> Result<(), String> {
    let mut command = Command::new(&cmd.program);
    // `why` reads the English words.
    command.args(&cmd.args).env("LC_ALL", "C");
    command.stdin(Stdio::null());
    let failed = |error: io::Error| match error.kind() {
        io::ErrorKind::TimedOut => tr!("The system did not answer in time").to_string(),
        _ => format!("{} failed: {error}", cmd.program),
    };
    let (status, [_, mut told]) = finish(&mut command, most).map_err(failed)?;
    if status.success() {
        return Ok(());
    }
    let mut stderr = Vec::new();
    told.read_to_end(&mut stderr).map_err(failed)?;
    let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
    Err(if stderr.is_empty() {
        format!("{} failed", cmd.program)
    } else {
        stderr
    })
}

/// Runs the program to its end and returns what it wrote to stdout and stderr. One that
/// takes longer than `most` is ended, and that is an error.
pub(crate) fn finish(command: &mut Command, most: Duration) -> io::Result<(ExitStatus, [File; 2])> {
    let mut said = [tempfile::tempfile()?, tempfile::tempfile()?];
    command.stdout(said[0].try_clone()?);
    command.stderr(said[1].try_clone()?);
    let mut family = Family::spawn(command)?;
    let end = Instant::now() + most;
    let status = loop {
        if let Some(status) = family.child.try_wait()? {
            break status;
        }
        if Instant::now() >= end {
            family.kill();
            // It can hang in the system, where nothing ends it. So nobody waits for it.
            thread::spawn(move || family.child.wait());
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(25));
    };
    for file in &mut said {
        file.rewind()?;
    }
    Ok((status, said))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn vol(mount: &str, removable: bool, network: bool) -> Volume {
        Volume {
            name: "USB".into(),
            mount: PathBuf::from(mount),
            total: 100,
            free: 40,
            removable,
            network,
        }
    }

    fn cmd(program: &str, args: &[&str]) -> Cmd {
        Cmd::new(program, args)
    }

    #[test]
    fn network_file_systems_are_recognised_by_name() {
        for name in [
            "nfs",
            "NFS4",
            "smbfs",
            "cifs",
            " afpfs ",
            "webdav",
            "fuse.sshfs",
        ] {
            assert!(is_network_fs(name), "{name}");
        }
        for name in ["apfs", "ext4", "ntfs", "exfat", "vfat", ""] {
            assert!(!is_network_fs(name), "{name}");
        }
    }

    #[test]
    fn only_removable_or_network_drives_can_be_ejected() {
        assert!(ejectable(&vol("/a", true, false)));
        assert!(ejectable(&vol("/a", false, true)));
        assert!(!ejectable(&vol("/a", false, false)));
    }

    #[test]
    fn device_comes_from_the_mount_table() {
        let table = "/dev/sda1 / ext4 rw 0 0\n\
                     proc /proc proc rw 0 0\n\
                     /dev/sdb1 /media/me/MY\\040STICK vfat rw 0 0\n\
                     bad\n\
                     /dev/sdc1 /media/me/other vfat rw 0 0\n\
                     /dev/sdd1 /media/me/other vfat rw 0 0\n";
        let find = |m: &str| device_for(table, Path::new(m));
        assert_eq!(find("/media/me/MY STICK").as_deref(), Some("/dev/sdb1"));
        assert_eq!(find("/media/me/other").as_deref(), Some("/dev/sdd1"));
        assert_eq!(find("/proc"), None);
        assert_eq!(find("/media/me/missing"), None);
        assert_eq!(
            device_for("/dev/a /x\\011y\\012z\\134w t", Path::new("/x\ty\nz\\w")).as_deref(),
            Some("/dev/a")
        );
    }

    #[test]
    fn a_mount_with_a_space_is_found_through_its_octal_escape() {
        let table = "/dev/sdb1 /media/u/My\\040Drive vfat rw 0 0\n";
        assert_eq!(
            device_for(table, Path::new("/media/u/My Drive")).as_deref(),
            Some("/dev/sdb1")
        );
        assert_eq!(device_for(table, Path::new("/media/u/My\\040Drive")), None);
    }

    #[test]
    fn mac_ejects_removable_and_unmounts_network_drives() {
        let sync = cmd("sync", &[]);
        assert_eq!(
            plan(&vol("/Volumes/USB", true, false), Os::Mac, None, false),
            [cmd("diskutil", &["eject", "/Volumes/USB"])]
        );
        assert_eq!(
            plan(&vol("/Volumes/nas", false, true), Os::Mac, None, false),
            [sync, cmd("diskutil", &["unmount", "/Volumes/nas"])]
        );
    }

    #[test]
    fn linux_unmounts_and_powers_off_with_udisks() {
        let usb = vol("/media/me/USB", true, false);
        assert_eq!(
            plan(&usb, Os::Linux, Some("/dev/sdb1"), true),
            [
                cmd("udisksctl", &["unmount", "-b", "/dev/sdb1"]),
                cmd("udisksctl", &["power-off", "-b", "/dev/sdb1"]),
            ]
        );
    }

    #[test]
    fn linux_falls_back_to_umount() {
        let umount = [cmd("sync", &[]), cmd("umount", &["/media/me/USB"])];
        let usb = vol("/media/me/USB", true, false);
        assert_eq!(plan(&usb, Os::Linux, Some("/dev/sdb1"), false), umount);
        assert_eq!(plan(&usb, Os::Linux, None, true), umount);
        let nas = vol("/media/me/USB", false, true);
        assert_eq!(plan(&nas, Os::Linux, Some("/dev/sdb1"), true), umount);
    }

    #[test]
    fn windows_ejects_removable_and_disconnects_network_drives() {
        let script = "(New-Object -ComObject Shell.Application).Namespace(17).ParseName('E:').InvokeVerb('Eject'); Start-Sleep -Seconds 2; if (Test-Path 'E:\\') { [Console]::Error.WriteLine('The drive is still in use'); exit 1 }";
        assert_eq!(
            plan(&vol("E:\\", true, false), Os::Windows, None, false),
            [cmd("powershell", &["-NoProfile", "-Command", script])]
        );
        assert_eq!(
            plan(&vol("z:\\", false, true), Os::Windows, None, false),
            [cmd("net", &["use", "Z:", "/delete"])]
        );
        assert_eq!(
            plan(
                &vol("\\\\nas\\share", false, true),
                Os::Windows,
                None,
                false
            ),
            [cmd("net", &["use", "\\\\nas\\share", "/delete"])]
        );
    }

    #[test]
    fn plan_here_targets_the_current_os() {
        let plan = plan_here(&vol("/definitely/not/mounted", true, false));
        assert_eq!(
            plan.first().map(|c| c.program.as_str()),
            Some(match Os::current() {
                Os::Mac => "diskutil",
                Os::Linux => "sync",
                Os::Windows => "powershell",
            })
        );
    }

    fn pass(_: &Cmd) -> Result<(), String> {
        Ok(())
    }

    fn fail_on_b(c: &Cmd) -> Result<(), String> {
        if c.program == "b" {
            Err(format!("{} refused", c.program))
        } else {
            Ok(())
        }
    }

    #[test]
    fn run_stops_at_the_first_failure() {
        static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
        fn record(c: &Cmd) -> Result<(), String> {
            SEEN.lock().push(c.program.clone());
            fail_on_b(c)
        }
        let cmds = [cmd("a", &[]), cmd("b", &[]), cmd("c", &[])];
        assert_eq!(run_with(&cmds, record), Err("b refused".into()));
        assert_eq!(*SEEN.lock(), ["a", "b"]);
        assert_eq!(run_with(&cmds[..1], pass), Ok(()));
    }

    #[test]
    fn a_test_reaches_no_real_tool_and_can_set_a_runner() {
        let none = run(&[cmd("true", &[])]);
        assert_eq!(none, Err("true does not run in a test".into()));
        set_runner(Some(fail_on_b));
        let ok = run(&[cmd("a", &[])]);
        let err = run(&[cmd("b", &[])]);
        set_runner(None);
        assert_eq!(ok, Ok(()));
        assert_eq!(err, Err("b refused".into()));
    }

    #[cfg(unix)]
    #[test]
    fn the_system_runner_returns_trimmed_stderr() {
        let sh = |script: &str| cmd("sh", &["-c", script]);
        assert_eq!(system(&sh("exit 0")), Ok(()));
        assert_eq!(
            system(&sh("echo ' Resource busy ' >&2; exit 1")),
            Err("Resource busy".into())
        );
        assert_eq!(system(&sh("exit 2")), Err("sh failed".into()));
        let missing = system(&cmd("oryn-no-such-program", &[])).unwrap_err();
        assert!(
            missing.starts_with("oryn-no-such-program failed"),
            "{missing}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_tool_that_hangs_is_ended_and_one_that_says_much_is_not() {
        let marker = tempfile::tempdir().unwrap();
        let late = marker.path().join("late");
        let script = format!("sleep 2; touch '{}'", late.display());
        let started = Instant::now();
        let hangs = within(&cmd("sh", &["-c", &script]), Duration::from_millis(200));
        assert_eq!(hangs, Err("The system did not answer in time".into()));
        assert!(started.elapsed() < Duration::from_millis(1900));
        thread::sleep(Duration::from_millis(2500));
        assert!(!late.exists(), "it went on");

        let much = "head -c 300000 /dev/zero | tr '\\0' x >&2; exit 1";
        let told = system(&cmd("sh", &["-c", much])).unwrap_err();
        assert_eq!(told.len(), 300_000);
        assert!(DEADLINE > Duration::from_secs(60));
    }

    #[test]
    fn the_program_that_uses_the_disk_is_named_where_the_system_tells() {
        let told = |program: &str| {
            format!(
                "Unmount of disk7 failed: at least one volume could not be unmounted\n\
                 Unmount was dissented by PID 99260 ({program})\n\
                 Dissenter parent PPID 99095 (/bin/bash)"
            )
        };
        let words = |name: &str| {
            format!("{name} still uses it. Close what it has open there, and try again")
        };
        assert_eq!(why(&told("/bin/sleep")), words("sleep"));
        let app = "/Applications/Film (old).app/Contents/MacOS/Film (old)";
        assert_eq!(why(&told(app)), words("Film (old)"));
        let nameless = "A program still uses it. Close what is open there, and try again";
        for told in [
            &told("kernel")[..],
            "umount: /media/me/USB: target is busy.",
            "Error unmounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.DeviceBusy",
            "The drive is still in use",
        ] {
            assert_eq!(why(told), nameless, "{told}");
        }
        let other = "umount: /media/me/USB: must be superuser to unmount.";
        assert_eq!(why(&format!(" {other}\n")), other);
    }

    #[test]
    fn a_disk_that_is_only_not_switched_off_blames_no_program() {
        let udisks = |verb: &str| cmd("udisksctl", &[verb, "-b", "/dev/sdb1"]);
        let told = "Error powering off drive: Device is busy";
        assert_eq!(
            trouble(&udisks("power-off"), told),
            "The system did not switch it off"
        );
        assert!(trouble(&udisks("unmount"), told).starts_with("A program still uses it."));
    }

    #[test]
    fn a_folder_is_not_a_mounted_disk() {
        let root = if cfg!(windows) { "C:\\" } else { "/dev" };
        assert!(is_mounted(Path::new(root)));
        assert!(!is_mounted(Path::new("/definitely/not/mounted")));
        #[cfg(unix)]
        assert!(!is_mounted(Path::new(env!("CARGO_MANIFEST_DIR"))));
    }
}
