use std::io;

use crate::filesystems::ntfs::dos_attributes;

use super::{u16_le, u32_le, EXT4_XATTR_INDEX_SYSTEM, EXT4_XATTR_MAGIC};

// ext4 stores user.* names without the namespace prefix, with index 1.
const USER_INDEX: u8 = 1;
const NAME: &[u8] = b"ntfs.dos_attributes";

#[derive(Default)]
pub(super) struct Attributes {
    pub dos: Option<u32>,
    pub other: bool,
    pub stream_tag: Option<crate::metadata::streams::Tag>,
}

fn find(entries: &[u8], value_area: &[u8]) -> io::Result<Attributes> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid ext4 DOS xattr entry");
    let mut offset = 0;
    let mut found = Attributes::default();
    while let Some(entry) = entries.get(offset..) {
        if entry.len() < 4 {
            return Err(invalid());
        }
        if u32_le(entry, 0) == 0 {
            return Ok(found);
        }
        let end = 16 + usize::from(entry[0]);
        let size = (end + 3) & !3;
        let name = entry.get(16..end).ok_or_else(invalid)?;
        if entry[1] == USER_INDEX && name == NAME {
            if found.dos.is_some() || u32_le(entry, 4) != 0 || u32_le(entry, 8) != 8 {
                return Err(invalid());
            }
            let start = usize::from(u16_le(entry, 2));
            let value = value_area.get(start..start + 8).ok_or_else(invalid)?;
            found.dos = Some(dos_attributes::decode(value)?);
        } else if entry[1] == 4 && name == crate::metadata::streams::EXT4_NAME {
            if found.stream_tag.is_some() || u32_le(entry, 4) != 0 { return Err(invalid()); }
            let start = usize::from(u16_le(entry, 2));
            let len = u32_le(entry, 8) as usize;
            let value = value_area.get(start..start.checked_add(len).ok_or_else(invalid)?).ok_or_else(invalid)?;
            found.stream_tag = Some(crate::metadata::streams::Tag::decode(value)?);
        } else if entry[1] != EXT4_XATTR_INDEX_SYSTEM || name != b"data" {
            found.other = true;
        }
        offset += size;
    }
    Err(invalid())
}

pub(super) fn inline(raw: &[u8], header: usize) -> io::Result<Attributes> {
    let tail = &raw[header..];
    if tail.len() < 4 || u32_le(tail, 0) != EXT4_XATTR_MAGIC {
        return Ok(Attributes::default());
    }
    let entries = &tail[4..];
    find(entries, entries)
}

pub(super) fn external(block: &[u8; 4096]) -> io::Result<Attributes> {
    if u32_le(block, 0) != EXT4_XATTR_MAGIC || u32_le(block, 8) != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ext4 xattr block",
        ));
    }
    find(&block[32..], block)
}
