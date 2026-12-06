use std::io;
use std::path::Path;
use std::process::Command;

use crate::image_io::{run_tool, LockedSource};

pub fn check_ext4(path: &Path) -> io::Result<()> {
    run_tool(Command::new("e2fsck").args(["-f", "-n"]).arg(path))
}

pub fn check_ntfs(path: &Path) -> io::Result<()> {
    // ntfsfix checks essential structures but can succeed with the dirty flag set.
    let info = Command::new("ntfsinfo")
        .arg("-fm")
        .arg(path)
        .env("LC_ALL", "C")
        .output()?;
    if !info.status.success() {
        return Err(io::Error::other(format!(
            "ntfsinfo failed ({}): {}",
            info.status,
            String::from_utf8_lossy(&info.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&info.stdout);
    let mut flags = stdout
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Volume Flags:"));
    let value = flags.next().and_then(|line| line.split_whitespace().next());
    let value = value
        .and_then(|word| word.strip_prefix("0x"))
        .and_then(|hex| u16::from_str_radix(hex, 16).ok())
        .filter(|_| flags.next().is_none())
        .ok_or_else(|| io::Error::other("could not read NTFS volume flags"))?;

    const DIRTY_OR_MAINTENANCE_PENDING: u16 = 0x4037;
    if value & DIRTY_OR_MAINTENANCE_PENDING != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("NTFS volume is dirty or has pending maintenance (flags 0x{value:04x})"),
        ));
    }

    run_tool(Command::new("ntfsfix").arg("-n").arg(path))
}

/// The driver's read-only mount skips hibernation and log checks. Its read-write
/// probe may make changes, so run it only against an expendable copy.
pub fn check_ntfs_shutdown(source: &LockedSource, staged_image: &Path) -> io::Result<()> {
    let probe = tempfile::NamedTempFile::new_in(
        staged_image
            .parent()
            .ok_or_else(|| io::Error::other("missing staging directory"))?,
    )?;
    run_tool(
        Command::new("cp")
            .args(["--reflink=auto", "--sparse=always", "--"])
            .arg(&source.path)
            .arg(probe.path()),
    )?;
    source.verify_unchanged()?;

    let status = Command::new("ntfs-3g.probe")
        .arg("--readwrite")
        .arg(probe.path())
        .status()?;
    let message = match status.code() {
        Some(0) => return Ok(()),
        Some(14) => "Windows hibernation or cached metadata detected",
        Some(15) => "NTFS was not cleanly unmounted and may require journal recovery",
        _ => "NTFS shutdown probe failed",
    };
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{message} ({status})"),
    ))
}
