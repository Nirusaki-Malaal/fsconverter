//! Read-only Linux block device access for partition preflight.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

use rustix::fs::{major, minor, open, Mode, OFlags};

pub(crate) fn open_preview(path: &Path) -> io::Result<(File, u64)> {
    let path = path.canonicalize()?;
    let named = path.symlink_metadata()?;
    let block = named.file_type().is_block_device();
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

    let start_sector = if block {
        partition_geometry(opened.rdev())?
    } else {
        0
    };
    Ok((file, start_sector))
}

fn partition_geometry(device: u64) -> io::Result<u64> {
    let sysfs = fs::canonicalize(format!(
        "/sys/dev/block/{}:{}",
        major(device),
        minor(device)
    ))?;
    let partition = sysfs.join("partition").try_exists()?;
    let disk = if partition {
        sysfs
            .parent()
            .ok_or_else(|| io::Error::other("missing parent disk in sysfs"))?
    } else {
        &sysfs
    };
    if read_number(&disk.join("queue/logical_block_size"))? != 512 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ext4-to-NTFS device preflight requires 512-byte logical sectors",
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
