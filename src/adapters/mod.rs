//! Filesystem compatibility policies shared by the conversion commands.
//! Source code reads filesystem metadata. Destination rules consume the facts in
//! `crate::metadata` without opening the source image. Engines coordinate source
//! reads, destination checks, image staging, and writes.

pub mod btrfs;
pub mod ext4;
pub mod ntfs;

use std::fmt;
use std::fs::FileType;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;
use std::str::FromStr;

use crate::image::checks::read_label;
use crate::image::io::capture;
use crate::metadata::InodeTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filesystem {
    Ext4,
    Ntfs,
    Btrfs,
}

impl fmt::Display for Filesystem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Ext4 => "ext4",
            Self::Ntfs => "ntfs",
            Self::Btrfs => "btrfs",
        })
    }
}

impl FromStr for Filesystem {
    type Err = io::Error;

    fn from_str(value: &str) -> io::Result<Self> {
        match value {
            "ext4" => Ok(Self::Ext4),
            "ntfs" => Ok(Self::Ntfs),
            "btrfs" => Ok(Self::Btrfs),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported filesystem {value:?}"),
            )),
        }
    }
}

impl Filesystem {
    // The NTFS reader supplies the file type and the original name bytes.
    fn check_linux_import_entry(self, relative: &Path, kind: FileType) -> io::Result<()> {
        let (name, max_bytes) = match self {
            Self::Ext4 => ("ext4", ext4::MAX_NAME_BYTES),
            Self::Btrfs => ("Btrfs", btrfs::MAX_NAME_BYTES),
            Self::Ntfs => return Err(invalid("NTFS import requires a Linux destination")),
        };
        if relative
            .file_name()
            .is_some_and(|entry| entry.as_bytes().len() > max_bytes)
        {
            return Err(invalid(format!(
                "filename exceeds the {name} limit of {max_bytes} bytes: {relative:?}"
            )));
        }
        if self == Self::Ext4 {
            ext4::check_import_entry(relative, kind)?;
        }
        Ok(())
    }

    pub fn detect(path: &Path) -> io::Result<Self> {
        let info = capture(
            Command::new("blkid")
                .args(["-p", "-s", "TYPE", "-o", "value"])
                .arg(path),
        )?;
        String::from_utf8_lossy(&info.stdout).trim().parse()
    }

    pub fn check(self, path: &Path) -> io::Result<()> {
        match self {
            Self::Ext4 => ext4::check(path),
            Self::Ntfs => ntfs::check(path),
            Self::Btrfs => btrfs::check(path),
        }
    }

    pub fn validate_label(self, label: &str) -> io::Result<()> {
        let valid = match self {
            Self::Ext4 => ext4::accepts_label(label),
            Self::Ntfs => ntfs::accepts_label(label),
            Self::Btrfs => btrfs::accepts_label(label),
        };
        if valid && !label.chars().any(char::is_control) {
            Ok(())
        } else {
            Err(invalid(format!("invalid {self} volume label")))
        }
    }

    pub fn accepts_timestamp(self, time: InodeTime) -> bool {
        match self {
            Self::Ext4 => ext4::accepts_timestamp(time),
            Self::Ntfs => ntfs::accepts_timestamp(time),
            Self::Btrfs => btrfs::accepts_timestamp(time),
        }
    }

    pub fn check_output_label(self, path: &Path, label: &str) -> io::Result<()> {
        let expected = if self == Self::Ntfs && label.is_empty() {
            ntfs::DEFAULT_LABEL
        } else {
            label
        };
        if read_label(path)? == expected {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staged volume label differs from the requested label",
            ))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Ext4ToNtfs,
    Ext4ToBtrfs,
    NtfsToExt4,
    NtfsToBtrfs,
    BtrfsToExt4,
    BtrfsToNtfs,
}

impl Route {
    pub fn between(source: Filesystem, destination: Filesystem) -> io::Result<Self> {
        use Filesystem::{Btrfs, Ext4, Ntfs};
        match (source, destination) {
            (Ext4, Ntfs) => Ok(Self::Ext4ToNtfs),
            (Ext4, Btrfs) => Ok(Self::Ext4ToBtrfs),
            (Ntfs, Ext4) => Ok(Self::NtfsToExt4),
            (Ntfs, Btrfs) => Ok(Self::NtfsToBtrfs),
            (Btrfs, Ext4) => Ok(Self::BtrfsToExt4),
            (Btrfs, Ntfs) => Ok(Self::BtrfsToNtfs),
            _ => Err(invalid("source and destination filesystems must differ")),
        }
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
