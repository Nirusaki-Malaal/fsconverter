use std::{fs, io};

use std::path::Path;

use crate::filesystems::ntfs::dos_attributes;
use crate::filesystems::ntfs::mount::ReadOnlyMount;
use crate::image::checks::check_ntfs_flags;

use super::super::{invalid, Filesystem};
use super::permissions::{self, Mapping};
use super::streams;

/// ntfs-3g records Linux ownership and mode in `$LX*` extended attributes.
/// They have no Windows meaning and are projected through the mounted view, so
/// they do not block a Linux conversion the way application EAs do.
fn only_linux_metadata_eas(data: &[u8]) -> bool {
    let mut offset = 0usize;
    loop {
        let header = match data.get(offset..offset + 8) {
            Some(header) => header,
            None => return false,
        };
        let next = u32::from_le_bytes(header[0..4].try_into().expect("four byte slice"));
        let name_len = header[5] as usize;
        let name = match data.get(offset + 8..offset + 8 + name_len) {
            Some(name) => name,
            None => return false,
        };
        if !(name == b"$LXUID" || name == b"$LXGID" || name == b"$LXMOD" || name == b"$LXDEV") {
            return false;
        }
        if next == 0 {
            return true;
        }
        // ntfs-3g may terminate the set by pointing exactly past the last
        // entry instead of writing a zero next-offset.
        let next = match offset.checked_add(next as usize) {
            Some(next) => next,
            None => return false,
        };
        if next >= data.len() {
            return next == data.len();
        }
        offset = next;
    }
}

fn check_ntfs_entry(path: &Path, display: &Path) -> io::Result<()> {
    // These flags require a specialized reader before Linux conversion.
    const UNSUPPORTED: u32 = 0x0400 | 0x1000 | 0x4000 | 0x0040_0000; // Reparse, offline, encrypted, recall on access.
    if dos_attributes::read_ntfs(path)? & UNSUPPORTED != 0 {
        return Err(invalid(format!(
            "unsupported NTFS reparse point, offline placeholder, or encrypted entry: {}",
            display.display()
        )));
    }
    if let Some(data) = xattr::get(path, "system.ntfs_ea")? {
        if !data.is_empty() && !only_linux_metadata_eas(&data) {
            return Err(invalid(format!(
                "native NTFS extended attributes require separate export: {}",
                display.display()
            )));
        }
    }
    Ok(())
}

pub struct Import {
    pub mount: ReadOnlyMount,
    pub entries: u64,
}

pub fn open_checked_import(
    source: &Path,
    destination: Filesystem,
    mapping: Option<&Mapping>,
) -> io::Result<Import> {
    if destination == Filesystem::Ntfs {
        return Err(invalid("NTFS import requires a Linux destination"));
    }
    check_ntfs_flags(source)?;
    let mount = ReadOnlyMount::open_mapped(source, mapping.map(Mapping::path))?;
    let entries = check_tree(mount.path(), destination, mapping)?;
    Ok(Import { mount, entries })
}

fn check_tree(root: &Path, destination: Filesystem, mapping: Option<&Mapping>) -> io::Result<u64> {
    let mut pending = vec![root.to_path_buf()];
    let mut count = 0;
    while let Some(path) = pending.pop() {
        let display = path.strip_prefix(root).unwrap_or(&path);
        check_ntfs_entry(&path, display)?;
        let kind = path.symlink_metadata()?.file_type();
        if !(kind.is_file() || kind.is_dir() || kind.is_symlink()) {
            return Err(invalid(format!(
                "unsupported special file {}",
                path.display()
            )));
        }
        if kind.is_symlink() && dos_attributes::read_import_flags(&path)? != 0 {
            return Err(invalid(format!(
                "Linux symlink cannot store NTFS DOS attributes: {}",
                display.display()
            )));
        }
        if let Some(mapping) = mapping {
            if kind.is_symlink() {
                return Err(invalid(format!(
                    "a Linux symlink cannot store its original NTFS security descriptor: {display:?}"
                )));
            }
            permissions::check(&path, mapping)
                .map_err(|err| io::Error::new(err.kind(), format!("{display:?}: {err}")))?;
        }
        destination.check_linux_import_entry(display, kind)?;
        if !crate::engine::mixed::enabled() && streams::names(&path)?.next().is_some() {
            return Err(invalid(format!(
                "alternate NTFS data streams cannot retain their disk locations: {}",
                display.display()
            )));
        }

        count += 1;
        if kind.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::only_linux_metadata_eas;

    fn entry(next: u32, name: &[u8], value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&next.to_le_bytes());
        out.push(0);
        out.push(name.len() as u8);
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(name);
        out.push(0);
        out.extend_from_slice(value);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out
    }

    #[test]
    fn accepts_ntfs3g_linux_metadata_extended_attributes() {
        let mut data = Vec::new();
        let first = entry(20, b"$LXUID", &1000u32.to_le_bytes());
        let second = entry(20, b"$LXGID", &1000u32.to_le_bytes());
        let last = entry(0, b"$LXMOD", &0o100644u32.to_le_bytes());
        data.extend_from_slice(&first);
        data.extend_from_slice(&second);
        data.extend_from_slice(&last);
        assert!(only_linux_metadata_eas(&data));
    }

    #[test]
    fn rejects_application_extended_attributes() {
        let data = entry(0, b"$EA", b"payload");
        assert!(!only_linux_metadata_eas(&data));
    }

    #[test]
    fn accepts_real_ntfs3g_metadata_extended_attributes() {
        // Captured from a WSL-created volume. The final entry's next-offset
        // points exactly past the end instead of being zero.
        let data = [
            0x14, 0x00, 0x00, 0x00, 0x00, 0x06, 0x04, 0x00, 0x24, 0x4c, 0x58, 0x55, 0x49, 0x44,
            0x00, 0xe8, 0x03, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x00, 0x06, 0x04, 0x00,
            0x24, 0x4c, 0x58, 0x47, 0x49, 0x44, 0x00, 0xe8, 0x03, 0x00, 0x00, 0x00, 0x14, 0x00,
            0x00, 0x00, 0x00, 0x06, 0x04, 0x00, 0x24, 0x4c, 0x58, 0x4d, 0x4f, 0x44, 0x00, 0xed,
            0x41, 0x00, 0x00, 0x00,
        ];
        assert!(only_linux_metadata_eas(&data));
    }

    #[test]
    fn rejects_truncated_extended_attributes() {
        assert!(!only_linux_metadata_eas(&[]));
        assert!(!only_linux_metadata_eas(&[0x14, 0, 0, 0, 0, 6]));
    }
}
