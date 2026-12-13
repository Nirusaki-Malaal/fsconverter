//! Explicit preparation of the selected partition before conversion.
//! Filesystem shrinking happens only on commit. Unmount never uses lazy detach.
use super::{
    block::Partition,
    checks,
    io::{capture, run_tool},
    partition_preflight,
};
use crate::adapters::Filesystem;
use rustix::fs::{major, minor};
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
const RESERVE: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub enum TailPlan {
    Ready,
    ShrinkNtfs {
        volume_bytes: u64,
        target_bytes: u64,
    },
}

pub fn inspect_ntfs_tail(path: &Path, expected_uuid: Option<&str>) -> io::Result<TailPlan> {
    let partition = Partition::open(path)?;
    partition.verify_uuid(expected_uuid)?;
    partition_preflight::check_available(&partition, Filesystem::Ntfs)?;
    let bytes = partition_preflight::ntfs_checked_bytes(&partition, false)?;
    let bounded = bytes
        .checked_next_multiple_of(4096)
        .ok_or_else(|| io::Error::other("NTFS size overflow"))?;
    if partition.bytes.saturating_sub(bounded) >= super::partition_journal::JOURNAL_BYTES + 12288 {
        return Ok(TailPlan::Ready);
    }
    let target = partition
        .bytes
        .checked_sub(RESERVE)
        .filter(|n| *n >= 16 * RESERVE)
        .map(|n| n / 4096 * 4096)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::StorageFull,
                "partition is too small to reserve a recovery tail",
            )
        })?;
    if target >= bytes {
        return Err(io::Error::other("invalid NTFS tail preparation geometry"));
    }
    Ok(TailPlan::ShrinkNtfs {
        volume_bytes: bytes,
        target_bytes: target,
    })
}

/// Validate native resize without writing. Recheck the plan at commit time.
pub fn check_ntfs_tail_resize(path: &Path, expected_uuid: Option<&str>) -> io::Result<TailPlan> {
    let plan = inspect_ntfs_tail(path, expected_uuid)?;
    if let TailPlan::ShrinkNtfs { target_bytes, .. } = plan {
        native_resize(path, expected_uuid, target_bytes, true)?;
    }
    Ok(plan)
}
pub fn prepare_ntfs_tail(path: &Path, expected_uuid: Option<&str>) -> io::Result<()> {
    let plan = check_ntfs_tail_resize(path, expected_uuid)?;
    if let TailPlan::ShrinkNtfs {
        volume_bytes,
        target_bytes,
    } = plan
    {
        println!("Preparing recovery tail: shrinking NTFS from {volume_bytes} to {target_bytes} bytes inside the existing partition.");
        native_resize(path, expected_uuid, target_bytes, false)?;
        // Resize deliberately schedules a check. Verify the completed resize
        // before clearing only that newly introduced flag. Preexisting dirty
        // or hibernated sources were rejected before invoking ntfsresize.
        let partition = Partition::open(path)?;
        partition.verify_uuid(expected_uuid)?;
        let partition = partition.into_writable()?;
        let pinned = format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            std::os::fd::AsRawFd::as_raw_fd(&partition.file)
        );
        capture(
            Command::new("ntfsresize")
                .args(["--check", "--force"])
                .arg(&pinned),
        )?;
        run_tool(Command::new("ntfsfix").arg("-d").arg(&pinned))?;
        drop(partition);
        if !matches!(inspect_ntfs_tail(path, expected_uuid)?, TailPlan::Ready) {
            return Err(io::Error::other(
                "NTFS resize did not create the required recovery tail",
            ));
        }
    }
    Ok(())
}
fn native_resize(path: &Path, uuid: Option<&str>, target: u64, dry_run: bool) -> io::Result<()> {
    let partition = Partition::open(path)?;
    partition.verify_uuid(uuid)?;
    // Refuse dirty/hibernated sources before the native tool's force option.
    checks::probe_ntfs_shutdown(path)?;
    checks::check_ntfs_flags(path)?;
    let partition = partition.into_writable()?;
    let pinned = format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        std::os::fd::AsRawFd::as_raw_fd(&partition.file)
    );
    let mut command = Command::new("ntfsresize");
    command.args([
        "--force",
        "--no-progress-bar",
        "--size",
        &target.to_string(),
    ]);
    if dry_run {
        command.arg("--no-action");
    }
    run_tool(command.arg(pinned))
}

/// Unmount only this GPT partition, revalidating its selected identity first.
/// Local filesystems may reject a forced unmount while busy; that is a stop.
pub fn unmount_selected(path: &Path, uuid: Option<&str>) -> io::Result<()> {
    let pinned = Partition::from_file(File::open(path)?)?;
    pinned.verify_uuid(uuid)?;
    let device = pinned.file.metadata()?.rdev();
    let device = format!("{}:{}", major(device), minor(device));
    let mounts = mountpoints(&fs::read_to_string("/proc/self/mountinfo")?, &device)?;
    let executable = std::env::current_exe()?.canonicalize()?;
    let current = std::env::current_dir()?.canonicalize()?;
    for mount in &mounts {
        if protected(mount, &executable, &current) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to unmount system or active application filesystem at {}",
                    mount.display()
                ),
            ));
        }
    }
    for mount in mounts {
        // Flush this filesystem, rather than issuing a host-wide sync.
        let mounted = File::open(&mount)?;
        rustix::fs::syncfs(&mounted)?;
        drop(mounted);
        println!("Unmounting selected partition at {}.", mount.display());
        let normal = Command::new("umount")
            .env("LC_ALL", "C")
            .arg("--")
            .arg(&mount)
            .output()?;
        if !normal.status.success() {
            let diagnostic = String::from_utf8_lossy(&normal.stderr);
            if diagnostic.to_ascii_lowercase().contains("busy") {
                return Err(io::Error::new(io::ErrorKind::ResourceBusy,
                    format!("selected filesystem is busy; close its open files before retrying: {diagnostic}")));
            }
            // MNT_FORCE can abort a FUSE connection before checking its users.
            // Only use that fallback after a separate holder check; never use
            // lazy detach or kill applications to manufacture exclusive access.
            let users = Command::new("fuser")
                .args(["--mount", "--"])
                .arg(&mount)
                .output()?;
            if users.status.code() != Some(1) || !users.stderr.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    "forced unmount refused: filesystem users could not be excluded",
                ));
            }
            println!("Normal unmount failed; attempting forced unmount without lazy detach.");
            run_tool(Command::new("umount").args(["--force", "--"]).arg(&mount))?;
        }
    }
    if !mountpoints(&fs::read_to_string("/proc/self/mountinfo")?, &device)?.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "selected partition is still mounted",
        ));
    }
    drop(pinned);
    let checked = Partition::open(path)?;
    checked.verify_uuid(uuid)
}
fn protected(mount: &Path, executable: &Path, current: &Path) -> bool {
    [
        "/",
        "/boot",
        "/boot/efi",
        "/home",
        "/root",
        "/usr",
        "/var",
        "/etc",
        "/run",
        "/tmp",
        "/dev",
        "/proc",
        "/sys",
    ]
    .iter()
    .any(|critical| mount == Path::new(critical))
        || executable.starts_with(mount)
        || current.starts_with(mount)
        || fs::read_to_string("/etc/passwd").is_ok_and(|passwd| {
            passwd
                .lines()
                .filter_map(|line| line.split(':').nth(5))
                .filter(|home| !home.is_empty() && *home != "/" && *home != "/nonexistent")
                .any(|home| Path::new(home).starts_with(mount))
        })
}
fn mountpoints(report: &str, device: &str) -> io::Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    for line in report.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 6 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid mount table",
            ));
        }
        if fields[2] != device {
            continue;
        }
        let bytes = fields[4].as_bytes();
        let mut decoded = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                let digits = bytes
                    .get(i + 1..i + 4)
                    .ok_or_else(|| io::Error::other("invalid escaped mount path"))?;
                if !digits.iter().all(|b| (b'0'..=b'7').contains(b)) {
                    return Err(io::Error::other("invalid escaped mount path"));
                }
                let value = (digits[0] - b'0') as u16 * 64
                    + (digits[1] - b'0') as u16 * 8
                    + (digits[2] - b'0') as u16;
                if value == 0 || value > 255 {
                    return Err(io::Error::other("invalid mount path byte"));
                }
                decoded.push(value as u8);
                i += 4;
            } else {
                decoded.push(bytes[i]);
                i += 1;
            }
        }
        let mount = PathBuf::from(std::ffi::OsString::from_vec(decoded));
        if !mount.is_absolute() {
            return Err(io::Error::other("mount point is not absolute"));
        }
        result.push(mount);
    }
    result.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    result.dedup();
    Ok(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_selected_mounts_and_nested_first() {
        let report="1 0 8:1 / /media/disk\\040one rw - ntfs3 /dev/sda1 rw\n2 1 8:1 /dir /media/disk\\040one/nested rw - ntfs3 /dev/sda1 rw\n3 0 8:2 / /other rw - ext4 /dev/sda2 rw\n";
        assert_eq!(
            mountpoints(report, "8:1").unwrap(),
            vec![
                PathBuf::from("/media/disk one/nested"),
                PathBuf::from("/media/disk one")
            ]
        );
        assert!(protected(
            Path::new("/"),
            Path::new("/app"),
            Path::new("/tmp")
        ));
        assert!(protected(
            Path::new("/media/app"),
            Path::new("/media/app/gui"),
            Path::new("/tmp")
        ));
        assert!(!protected(
            Path::new("/media/data"),
            Path::new("/usr/bin/gui"),
            Path::new("/tmp")
        ));
    }
}

/// Filesystem-specific preparation is internal to the standard conversion flow.
#[derive(Debug, Clone, Copy)]
pub struct Preparation {
    pub filesystem: Filesystem,
    pub volume_bytes: u64,
    pub resize_to: Option<u64>,
    force_ext4_resize: bool,
}

pub fn inspect_automatic(
    path: &Path,
    source: Filesystem,
    uuid: Option<&str>,
) -> io::Result<Preparation> {
    if source == Filesystem::Ntfs {
        return Ok(match inspect_ntfs_tail(path, uuid)? {
            TailPlan::Ready => Preparation {
                filesystem: source,
                force_ext4_resize: false,
                volume_bytes: 0,
                resize_to: None,
            },
            TailPlan::ShrinkNtfs {
                volume_bytes,
                target_bytes,
            } => Preparation {
                filesystem: source,
                force_ext4_resize: false,
                volume_bytes,
                resize_to: Some(target_bytes),
            },
        });
    }
    let partition = Partition::open(path)?;
    partition.verify_uuid(uuid)?;
    partition_preflight::check_available(&partition, source)?;
    if Filesystem::detect(path)? != source {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "selected source filesystem changed",
        ));
    }
    let bytes = match source {
        Filesystem::Ext4 => {
            let layout = checks::read_ext4_layout(&partition.file)?;
            if layout.block_size != 4096 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "in-place conversion requires 4 KiB ext4 blocks",
                ));
            }
            layout.filesystem_bytes
        }
        Filesystem::Btrfs => {
            let report = capture(
                Command::new("btrfs")
                    .args(["inspect-internal", "dump-super"])
                    .arg(path),
            )?;
            let report = String::from_utf8(report.stdout).map_err(io::Error::other)?;
            let field = |name: &str| {
                report.lines().find_map(|line| {
                    let mut words = line.split_whitespace();
                    (words.next() == Some(name)).then(|| words.next()).flatten()
                })
            };
            if field("num_devices") != Some("1") || field("log_root") != Some("0") {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "automatic preparation requires clean single-device Btrfs",
                ));
            }
            field("dev_item.total_bytes")
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| io::Error::other("invalid Btrfs device size"))?
        }
        Filesystem::Ntfs => unreachable!(),
    };
    if bytes == 0 || bytes % 4096 != 0 || bytes > partition.bytes {
        return Err(io::Error::other("invalid source filesystem geometry"));
    }
    let resize_to = if partition.bytes - bytes >= super::partition_journal::JOURNAL_BYTES + 12288 {
        None
    } else {
        Some(
            partition
                .bytes
                .checked_sub(RESERVE)
                .map(|n| n / 4096 * 4096)
                .filter(|n| *n > 0 && *n < bytes)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::StorageFull,
                        "no room for automatic recovery preparation",
                    )
                })?,
        )
    };
    Ok(Preparation {
        filesystem: source,
        force_ext4_resize: false,
        volume_bytes: bytes,
        resize_to,
    })
}

/// Read-only capacity and filesystem checks. Actual resizing belongs to commit.
pub fn check_automatic(
    path: &Path,
    source: Filesystem,
    uuid: Option<&str>,
) -> io::Result<Preparation> {
    let mut plan = inspect_automatic(path, source, uuid)?;
    let Some(target) = plan.resize_to else {
        return Ok(plan);
    };
    println!("Checking automatic {source} preparation: {} -> {target} bytes; partition table stays unchanged.",plan.volume_bytes);
    if source == Filesystem::Ntfs {
        check_ntfs_tail_resize(path, uuid)?;
        return Ok(plan);
    }
    source.check(path)?;
    match source {
        Filesystem::Ext4 => {
            let report = capture(Command::new("resize2fs").arg("-P").arg(path))?;
            let report = String::from_utf8(report.stdout).map_err(io::Error::other)?;
            let minimum = report
                .split_whitespace()
                .last()
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or_else(|| io::Error::other("resize2fs did not report a minimum size"))?;
            if target / 4096 < minimum {
                // The native minimum estimate can be overly pessimistic for
                // sparse inode tables and flex groups. Bypass only that estimate
                // for our tiny reserve when every removed block is FREE and no
                // block group disappears. No payload relocation is needed.
                let partition = Partition::open(path)?;
                partition.verify_uuid(uuid)?;
                let mut superblock = [0u8; 1024];
                partition.file.read_exact_at(&mut superblock, 1024)?;
                let per_group = u64::from(u32::from_le_bytes(
                    superblock[0x20..0x24].try_into().unwrap(),
                ));
                let old_blocks = plan.volume_bytes / 4096;
                let new_blocks = target / 4096;
                let map = crate::adapters::ext4::open(&partition.file, plan.volume_bytes)?
                    .physical_free_map()?;
                let safe_trim = free_ext4_tail_can_trim(&map, old_blocks, new_blocks, per_group);
                if !safe_trim {
                    return Err(io::Error::new(io::ErrorKind::StorageFull,
                        "ext4 minimum resize estimate exceeds the target and a free-tail trim cannot be proved safe"));
                }
                plan.force_ext4_resize = true;
                println!("ext4 recovery reserve: verified free tail, unchanged block groups; using bounded native trim.");
            }
        }
        Filesystem::Btrfs => {
            let partition = Partition::open(path)?;
            partition.verify_uuid(uuid)?;
            let _partition = partition.into_writable()?;
            let mut mount = crate::engine::btrfs::mount::DeviceMount::open(path, source, false)?;
            let report = capture(
                Command::new("btrfs")
                    .args(["inspect-internal", "min-dev-size"])
                    .arg(mount.path()),
            )?;
            let report = String::from_utf8(report.stdout).map_err(io::Error::other)?;
            let minimum = report
                .split_whitespace()
                .find_map(|n| n.parse::<u64>().ok())
                .ok_or_else(|| io::Error::other("Btrfs did not report a minimum device size"))?;
            mount.close()?;
            if target < minimum {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "Btrfs has insufficient free space for automatic preparation",
                ));
            }
        }
        Filesystem::Ntfs => unreachable!(),
    }
    Ok(plan)
}

pub fn prepare_automatic(path: &Path, source: Filesystem, uuid: Option<&str>) -> io::Result<()> {
    let plan = check_automatic(path, source, uuid)?;
    let Some(target) = plan.resize_to else {
        println!("Automatic preparation: existing recovery reserve is sufficient.");
        return Ok(());
    };
    if source == Filesystem::Ntfs {
        return prepare_ntfs_tail(path, uuid);
    }
    println!(
        "Preparing {source} recovery reserve automatically: {} -> {target} bytes.",
        plan.volume_bytes
    );
    let partition = Partition::open(path)?;
    partition.verify_uuid(uuid)?;
    let partition = partition.into_writable()?;
    let pinned = format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        std::os::fd::AsRawFd::as_raw_fd(&partition.file)
    );
    match source {
        Filesystem::Ext4 => {
            // Source passed a read-only fsck above. Update its clean-check state
            // so native offline resize can operate without an interactive step.
            run_tool(Command::new("e2fsck").args(["-f", "-p"]).arg(&pinned))?;
            let mut resize = Command::new("resize2fs");
            if plan.force_ext4_resize {
                resize.arg("-f");
            }
            run_tool(resize.arg(&pinned).arg((target / 4096).to_string()))?;
        }
        Filesystem::Btrfs => {
            let mut mount = crate::engine::btrfs::mount::DeviceMount::open(path, source, true)?;
            run_tool(
                Command::new("btrfs")
                    .args(["filesystem", "resize"])
                    .arg(format!("1:{target}"))
                    .arg(mount.path()),
            )?;
            mount.close()?;
        }
        Filesystem::Ntfs => unreachable!(),
    }
    drop(partition);
    let updated = inspect_automatic(path, source, uuid)?;
    if updated.resize_to.is_some() {
        return Err(io::Error::other(
            "native resize did not create the required recovery reserve",
        ));
    }
    source.check(path)?;
    println!("Automatic preparation completed and {source} was checked.");
    Ok(())
}

// Do not weaken this to a free-block total: occupied tail blocks would require
// relocation, and disappearing groups may contain filesystem metadata.
fn free_ext4_tail_can_trim(
    map: &super::bitmap::BitSet,
    old: u64,
    new: u64,
    per_group: u64,
) -> bool {
    new < old
        && old - new <= RESERVE / 4096
        && per_group != 0
        && map.len() == old
        && old.div_ceil(per_group) == new.div_ceil(per_group)
        && map.count_ones() >= old - new + 4096
        && (new..old).all(|block| map.get(block))
}

#[cfg(test)]
mod reserve_tests {
    use super::*;
    #[test]
    fn bounded_trim_requires_free_tail_and_preserved_groups() {
        let mut free = super::super::bitmap::BitSet::new(8192);
        free.set_range(0, 8192);
        assert!(free_ext4_tail_can_trim(&free, 8192, 8192 - 256, 8192));
        free.clear(8191);
        assert!(!free_ext4_tail_can_trim(&free, 8192, 8192 - 256, 8192));
        free.set(8191);
        assert!(!free_ext4_tail_can_trim(&free, 8192, 8192 - 257, 8192));
        assert!(!free_ext4_tail_can_trim(&free, 8192, 8191, 1));
        assert!(!free_ext4_tail_can_trim(&free, 8192, 8192, 8192));
        free.clear_range(0, 8192 - 256);
        assert!(!free_ext4_tail_can_trim(&free, 8192, 8192 - 256, 8192));
    }
}
