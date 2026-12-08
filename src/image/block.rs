//! Read-only Linux block device access for partition preflight.

use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

use rustix::fs::{major, minor, open, Mode, OFlags};

pub(crate) fn open_preview(path: &Path) -> io::Result<(File, u64)> {
    let (file, block) = open_readonly(path, false)?;
    let start_sector = if block {
        partition_geometry(&sysfs_path(file.metadata()?.rdev())?)?
    } else {
        0
    };
    Ok((file, start_sector))
}

fn open_readonly(path: &Path, require_partition: bool) -> io::Result<(File, bool)> {
    let path = path.canonicalize()?;
    let named = path.symlink_metadata()?;
    let block = named.file_type().is_block_device();
    if require_partition && !block {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "recovery inspection requires a GPT partition device",
        ));
    }
    if !block && !named.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "preflight requires a regular image or block device",
        ));
    }
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW;
    if block {
        flags |= OFlags::EXCL;
    }
    let file = File::from(open(&path, flags, Mode::empty()).map_err(|error| {
        if block && error == rustix::io::Errno::BUSY {
            io::Error::new(
                io::ErrorKind::ResourceBusy,
                "block device is in use; unmount it before running preflight",
            )
        } else {
            error.into()
        }
    })?);
    let opened = file.metadata()?;
    if (opened.dev(), opened.ino(), opened.rdev()) != (named.dev(), named.ino(), named.rdev()) {
        return Err(io::Error::other(
            "preflight target changed while opening it",
        ));
    }

    Ok((file, block))
}

pub(crate) struct Partition {
    pub file: File,
    pub bytes: u64,
    pub id: [u8; 16],
}

impl Partition {
    pub fn open(path: &Path) -> io::Result<Self> {
        let (mut file, _) = open_readonly(path, true)?;
        let sysfs = sysfs_path(file.metadata()?.rdev())?;
        if !sysfs.join("partition").try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "recovery inspection requires a partition, not a whole disk",
            ));
        }
        let events = fs::read_to_string(sysfs.join("uevent"))?;
        let id = events
            .lines()
            .find_map(|line| line.strip_prefix("PARTUUID="))
            .and_then(parse_partition_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the kernel did not report a GPT partition UUID",
                )
            })?;
        let bytes = file.seek(SeekFrom::End(0))?;
        let sysfs_bytes = read_number(&sysfs.join("size"))?.checked_mul(512);
        if sysfs_bytes != Some(bytes) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "partition size changed while opening it",
            ));
        }
        Ok(Self { file, bytes, id })
    }

    pub fn ntfs_start_sector(&self) -> io::Result<u64> {
        partition_geometry(&sysfs_path(self.file.metadata()?.rdev())?)
    }

    pub fn verify_uuid(&self, expected: Option<&str>) -> io::Result<()> {
        if let Some(uuid) = expected {
            if parse_partition_id(uuid) != Some(self.id) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "partition identity changed since selection",
                ));
            }
        }
        Ok(())
    }

    // Device mapper takes the exclusive kernel claim itself. Reopen the
    // pinned device without O_EXCL so that it can take over the claim.
    pub fn into_writable(mut self) -> io::Result<Self> {
        let reopened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/proc/self/fd/{}", self.file.as_raw_fd()))?;
        if reopened.metadata()?.rdev() != self.file.metadata()?.rdev() {
            return Err(io::Error::other("partition changed while reopening it"));
        }
        self.file = reopened;
        Ok(self)
    }
}

pub(super) fn require_snapshot_alignment(file: &File, chunk_bytes: u64) -> io::Result<()> {
    let sysfs = sysfs_path(file.metadata()?.rdev())?;
    if !sysfs.join("partition").try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot requires a partition device",
        ));
    }
    let disk = sysfs
        .parent()
        .ok_or_else(|| io::Error::other("missing parent disk in sysfs"))?;
    let logical = read_number(&disk.join("queue/logical_block_size"))?;
    let physical = read_number(&disk.join("queue/physical_block_size"))?;
    let alignment_offset = read_number(&sysfs.join("alignment_offset"))?;
    let start_bytes = read_number(&sysfs.join("start"))?.checked_mul(512);
    if logical == 0
        || physical == 0
        || chunk_bytes % logical != 0
        || chunk_bytes % physical != 0
        || alignment_offset != 0
        || !start_bytes.is_some_and(|start| start % chunk_bytes == 0)
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "partition is not aligned for isolated snapshot and journal writes",
        ));
    }
    Ok(())
}

fn parse_partition_id(value: &str) -> Option<[u8; 16]> {
    if value.len() != 36 || ![8, 13, 18, 23].iter().all(|&i| value.as_bytes()[i] == b'-') {
        return None;
    }
    let hex: Vec<_> = value.bytes().filter(|&byte| byte != b'-').collect();
    if hex.len() != 32 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut id = [0; 16];
    for (output, pair) in id.iter_mut().zip(hex.chunks_exact(2)) {
        let pair = std::str::from_utf8(pair).ok()?;
        *output = u8::from_str_radix(pair, 16).ok()?;
    }
    (id != [0; 16]).then_some(id)
}

pub(super) fn sysfs_path(device: u64) -> io::Result<std::path::PathBuf> {
    fs::canonicalize(format!(
        "/sys/dev/block/{}:{}",
        major(device),
        minor(device)
    ))
}

fn partition_geometry(sysfs: &Path) -> io::Result<u64> {
    let partition = sysfs.join("partition").try_exists()?;
    let disk = if partition {
        sysfs
            .parent()
            .ok_or_else(|| io::Error::other("missing parent disk in sysfs"))?
    } else {
        sysfs
    };
    if read_number(&disk.join("queue/logical_block_size"))? != 512 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "NTFS device preflight requires 512-byte logical sectors",
        ));
    }
    if partition {
        read_number(&sysfs.join("start"))
    } else {
        Ok(0)
    }
}

fn read_number(path: &Path) -> io::Result<u64> {
    fs::read_to_string(path)?.trim().parse().map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid block geometry at {}: {err}", path.display()),
        )
    })
}
