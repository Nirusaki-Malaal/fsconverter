use std::fmt;
use std::io;
use std::path::Path;
use std::process::{Command, Output};
use std::str::FromStr;

use ext4_to_ntfs::filesystem_checks::{check_ext4, check_ntfs};
use ext4_to_ntfs::image_io::run_tool;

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

pub fn capture(command: &mut Command) -> io::Result<Output> {
    let result = command.env("LC_ALL", "C").output().map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("could not run {:?}: {err}", command.get_program()),
        )
    })?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "{:?} failed ({}) {}",
            command.get_program(),
            result.status,
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(result)
}

impl Filesystem {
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
            Self::Ext4 => check_ext4(path),
            Self::Ntfs => check_ntfs(path),
            Self::Btrfs => check_btrfs(path),
        }
    }

    pub fn validate_label(self, label: &str) -> io::Result<()> {
        let valid = match self {
            Self::Ext4 => label.len() <= 16,
            Self::Btrfs => label.len() <= 255 && !label.contains('/'),
            Self::Ntfs => label.encode_utf16().count() <= 32,
        } && !label.chars().any(char::is_control);
        if !valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid {self} volume label"),
            ));
        }
        Ok(())
    }
}

fn check_btrfs(path: &Path) -> io::Result<()> {
    let info = capture(
        Command::new("btrfs")
            .args(["inspect-internal", "dump-super"])
            .arg(path),
    )?;
    let stdout = String::from_utf8_lossy(&info.stdout);
    let field = |name: &str| {
        stdout.lines().find_map(|line| {
            let mut columns = line.split_whitespace();
            (columns.next() == Some(name))
                .then(|| columns.next())
                .flatten()
        })
    };

    if field("num_devices") != Some("1") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "only standalone single-device Btrfs images can be converted",
        ));
    }
    if field("log_root") != Some("0") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Btrfs image has a pending tree log. Cleanly unmount it before converting",
        ));
    }
    run_tool(
        Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(path),
    )
}

pub fn has_btrfs_quotas(image: &Path) -> io::Result<bool> {
    // Both full qgroups and simple quotas have a quota tree. Inspect the
    // offline image so this does not depend on a mounted filesystem's sysfs ABI.
    let result = capture(
        Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "--roots", "--noscan"])
            .arg(image),
    )?;
    let roots = String::from_utf8_lossy(&result.stdout);
    if !roots.lines().any(|line| line.starts_with("root tree:")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "could not read Btrfs tree roots",
        ));
    }
    Ok(roots.lines().any(|line| {
        line.starts_with("quota tree key ")
            || line.contains("(QUOTA_TREE ROOT_ITEM ")
            || line.contains("(8 ROOT_ITEM ")
    }))
}

pub fn ensure_no_subvolumes(root: &Path) -> io::Result<()> {
    let result = capture(
        Command::new("btrfs")
            .args(["subvolume", "list", "-a"])
            .arg(root),
    )?;
    if !result.stdout.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Btrfs snapshots or subvolumes require a separate export",
        ));
    }
    Ok(())
}
