use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;

use crate::filesystems::ext4::EXT4_FEATURE_INCOMPAT_64BIT;
use crate::image::io::{copy_image, run_tool, LockedSource};

pub(crate) const NTFS_SECTOR: u64 = 512;

pub(crate) fn is_ntfs_boot_record(sector: &[u8; NTFS_SECTOR as usize]) -> bool {
    &sector[3..11] == b"NTFS    " && sector[510..] == [0x55, 0xaa]
}

pub(crate) fn ntfs_volume_bytes(boot: &[u8; NTFS_SECTOR as usize]) -> io::Result<u64> {
    if !is_ntfs_boot_record(boot) || u16::from_le_bytes([boot[11], boot[12]]) != NTFS_SECTOR as u16
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "expected an NTFS partition with 512-byte sectors",
        ));
    }
    // NTFS excludes the backup sector from the count in the boot record.
    let sectors = u64::from_le_bytes(boot[0x28..0x30].try_into().unwrap());
    sectors
        .checked_add(1)
        .and_then(|sectors| sectors.checked_mul(NTFS_SECTOR))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid NTFS volume size"))
}

// ext4's read-only compatibility bits for persistent quota metadata.
pub const EXT4_RO_COMPAT_QUOTA: u32 = 0x0100;
pub const EXT4_RO_COMPAT_PROJECT: u32 = 0x2000;

pub fn ext4_quota_features(ro_compat: u32) -> Option<&'static str> {
    if ro_compat & EXT4_RO_COMPAT_PROJECT != 0 {
        Some("ext4 project IDs, inheritance, and project quota configuration")
    } else if ro_compat & EXT4_RO_COMPAT_QUOTA != 0 {
        Some("ext4 quota configuration")
    } else {
        None
    }
}

pub struct Ext4Layout {
    pub block_size: u64,
    pub filesystem_bytes: u64,
    pub incompat: u32,
    pub ro_compat: u32,
}

pub fn read_ext4_layout(file: &File) -> io::Result<Ext4Layout> {
    let mut superblock = [0; 1024];
    file.read_exact_at(&mut superblock, 1024)?;
    require_clean_ext4_superblock(&superblock)?;
    let feature_word = |start: usize| {
        let mut word = [0; 4];
        word.copy_from_slice(&superblock[start..start + 4]);
        u32::from_le_bytes(word)
    };
    let block_size = 1024u64
        .checked_shl(feature_word(0x18))
        .filter(|size| *size <= 64 * 1024)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid ext4 block size"))?;
    let incompat = feature_word(0x60);
    let mut blocks = u64::from(feature_word(0x04));
    if incompat & EXT4_FEATURE_INCOMPAT_64BIT != 0 {
        blocks |= u64::from(feature_word(0x150)) << 32;
    }
    let filesystem_bytes = blocks
        .checked_mul(block_size)
        .filter(|&bytes| bytes > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid ext4 volume size"))?;
    Ok(Ext4Layout {
        block_size,
        filesystem_bytes,
        incompat,
        ro_compat: feature_word(0x64),
    })
}

pub(crate) fn require_clean_ext4_superblock(superblock: &[u8; 1024]) -> io::Result<()> {
    const EXT4_MAGIC: u16 = 0xef53;
    const CLEAN: u16 = 1;
    const NEEDS_RECOVERY: u32 = 0x0004;
    const ORPHAN_PRESENT: u32 = 0x0001_0000;
    let word = |offset| u16::from_le_bytes([superblock[offset], superblock[offset + 1]]);
    let dword = |i| {
        u32::from_le_bytes([
            superblock[i],
            superblock[i + 1],
            superblock[i + 2],
            superblock[i + 3],
        ])
    };
    if word(0x38) != EXT4_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing ext4 superblock signature",
        ));
    }
    if word(0x3a) != CLEAN
        || dword(0x60) & NEEDS_RECOVERY != 0
        || dword(0x64) & ORPHAN_PRESENT != 0
        || dword(0xe8) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ext4 must be cleanly unmounted with no pending journal recovery or orphans",
        ));
    }
    Ok(())
}

pub fn check_ext4(path: &Path) -> io::Result<()> {
    let mut superblock = [0; 1024];
    File::open(path)?.read_exact_at(&mut superblock, 1024)?;
    require_clean_ext4_superblock(&superblock)?;
    run_tool(Command::new("e2fsck").args(["-f", "-n"]).arg(path))
}

pub fn read_label(path: &Path) -> io::Result<String> {
    let output = Command::new("blkid")
        .args(["-p", "-s", "LABEL", "-o", "value"])
        .arg(path)
        .output()?;
    if !output.status.success() && output.status.code() != Some(2) {
        return Err(io::Error::other(format!(
            "could not read source label: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let mut label = String::from_utf8(output.stdout).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "volume label is not UTF-8; supply --label",
        )
    })?;
    if label.ends_with('\n') {
        label.pop();
    }
    Ok(label)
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
    copy_image(&source.path, probe.path(), false)?;
    source.verify_unchanged()?;

    probe_ntfs_shutdown(probe.path())
}

/// The supplied path must be an expendable copy or writable snapshot.
pub(crate) fn probe_ntfs_shutdown(path: &Path) -> io::Result<()> {
    let status = Command::new("ntfs-3g.probe")
        .arg("--readwrite")
        .arg(path)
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
