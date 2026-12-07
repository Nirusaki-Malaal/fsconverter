use std::io;

use super::{i32_le, u16_le, u32_le, EXT4_XATTR_INDEX_SYSTEM, EXT4_XATTR_MAGIC};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeTime {
    pub seconds: i64,
    pub nanos: u32,
}

impl InodeTime {
    pub fn fits_ext4(self) -> bool {
        (i64::from(i32::MIN)..=0x37fff_ffff).contains(&self.seconds) && self.nanos < 1_000_000_000
    }
}

pub(super) fn inode_extra_end(raw: &[u8]) -> io::Result<usize> {
    if raw.len() == 128 {
        return Ok(128);
    }
    let extra = usize::from(u16_le(raw, 128));
    let end = 128 + extra;
    if end > raw.len() || extra % 4 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ext4 inode extra size",
        ));
    }
    Ok(end)
}

fn decode_time(raw: &[u8], base: usize, extra: usize, end: usize) -> io::Result<InodeTime> {
    let low_seconds = i64::from(i32_le(raw, base));
    let high = if extra + 4 <= end {
        u32_le(raw, extra)
    } else {
        0
    };
    let nanos = high >> 2;
    if nanos >= 1_000_000_000 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ext4 timestamp nanoseconds",
        ));
    }
    Ok(InodeTime {
        seconds: low_seconds + (i64::from(high & 3) << 32),
        nanos,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeTimes {
    pub accessed: InodeTime,
    pub modified: InodeTime,
    pub changed: InodeTime,
    pub created: InodeTime,
}

pub(super) fn read_times(raw: &[u8]) -> io::Result<InodeTimes> {
    let end = inode_extra_end(raw)?;
    let modified = decode_time(raw, 0x10, 0x88, end)?;
    Ok(InodeTimes {
        accessed: decode_time(raw, 0x08, 0x8c, end)?,
        modified,
        changed: decode_time(raw, 0x0c, 0x84, end)?,
        created: if end >= 0x94 {
            decode_time(raw, 0x90, 0x94, end)?
        } else {
            modified
        },
    })
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PosixMetadata {
    pub(super) mode: u16,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) xattrs: bool,
    pub(super) nonportable_flags: bool,
}

pub(super) fn read_posix_metadata(raw: &[u8]) -> io::Result<PosixMetadata> {
    let end = inode_extra_end(raw)?;
    let external = u32_le(raw, 0x68) != 0 || u16_le(raw, 0x76) != 0;
    Ok(PosixMetadata {
        mode: u16_le(raw, 0) & 0o7777,
        uid: u32::from(u16_le(raw, 0x02)) | (u32::from(u16_le(raw, 0x78)) << 16),
        gid: u32::from(u16_le(raw, 0x18)) | (u32::from(u16_le(raw, 0x7a)) << 16),
        xattrs: external || has_inline_xattr(raw, end)?,
        // Synchronous updates, immutable, append-only, no-dump, no-atime, journal-data, and dirsync.
        nonportable_flags: u32_le(raw, 0x20)
            & (0x08 | 0x10 | 0x20 | 0x40 | 0x80 | 0x4000 | 0x1_0000)
            != 0,
    })
}

fn has_inline_xattr(raw: &[u8], header: usize) -> io::Result<bool> {
    if header + 4 > raw.len() || u32_le(raw, header) != EXT4_XATTR_MAGIC {
        return Ok(false);
    }
    let mut entries = &raw[header + 4..];
    while entries.len() >= 4 && u32_le(entries, 0) != 0 {
        let name_end = 16 + usize::from(entries[0]);
        let next = (name_end + 3) & !3;
        let name = entries.get(16..name_end).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid ext4 inode xattr entry")
        })?;
        if entries[1] != EXT4_XATTR_INDEX_SYSTEM || name != b"data" {
            return Ok(true);
        }
        entries = entries.get(next..).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated ext4 inode xattr entry",
            )
        })?;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_nanoseconds_and_extended_epochs() {
        let mut raw = [0; 256];
        raw[128..130].copy_from_slice(&32u16.to_le_bytes());
        raw[0x10..0x14].copy_from_slice(&(-1i32).to_le_bytes());
        raw[0x88..0x8c].copy_from_slice(&((123_456_789u32 << 2) | 1).to_le_bytes());
        let time = read_times(&raw).unwrap().modified;
        assert_eq!(
            time,
            InodeTime {
                seconds: 4_294_967_295,
                nanos: 123_456_789
            }
        );
    }

    #[test]
    fn ignores_unavailable_extra_fields() {
        let mut raw = [0; 256];
        raw[0x10..0x14].copy_from_slice(&(-1i32).to_le_bytes());
        raw[0x88..0x8c].fill(255);
        let times = read_times(&raw).unwrap();
        assert_eq!(
            times.modified,
            InodeTime {
                seconds: -1,
                nanos: 0
            }
        );
        assert_eq!(times.created, times.modified);
    }
}
