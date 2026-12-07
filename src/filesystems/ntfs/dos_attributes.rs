//! Windows attributes that have no direct Linux inode-flag equivalent.

use std::io;
use std::path::Path;

pub const XATTR: &str = "user.ntfs.dos_attributes";
pub const READ_ONLY: u32 = 0x01;
const SYSTEM: u32 = 0x04;
const PRESERVED: u32 = READ_ONLY | 0x02 | SYSTEM;

pub(crate) fn read_ntfs(path: &Path) -> io::Result<u32> {
    let raw = xattr::get(path, "system.ntfs_attrib")?
        .and_then(|value| <[u8; 4]>::try_from(value).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("missing or invalid NTFS file attributes on {path:?}"),
            )
        })?;
    Ok(u32::from_le_bytes(raw))
}

pub fn read_import_flags(path: &Path) -> io::Result<u32> {
    let flags = read_ntfs(path)? & PRESERVED;
    // ntfs-3g uses the system bit as part of its Interix symlink encoding.
    // The Linux symlink itself carries that information after import.
    if flags & SYSTEM != 0 && path.symlink_metadata()?.is_symlink() {
        return Ok(flags & !SYSTEM);
    }
    Ok(flags)
}

pub fn encode(flags: u32) -> String {
    format!("{flags:08x}")
}

pub(crate) fn decode(value: &[u8]) -> io::Result<u32> {
    let flags = std::str::from_utf8(value)
        .ok()
        .filter(|value| value.len() == 8 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .and_then(|value| u32::from_str_radix(value, 16).ok())
        .filter(|flags| flags & !PRESERVED == 0);
    flags.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid saved NTFS DOS attributes",
        )
    })
}
