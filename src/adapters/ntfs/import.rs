use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::filesystems::ntfs::dos_attributes;
use crate::filesystems::ntfs::mount::ReadOnlyMount;
use crate::image::checks::check_ntfs_shutdown;
use crate::image::io::LockedSource;

use super::super::{invalid, Filesystem};

fn check_ntfs_entry(path: &Path, display: &Path) -> io::Result<()> {
    // These flags describe Windows-specific data or behavior that mkfs.ext4 cannot copy.
    const UNSUPPORTED: u32 = 0x0400 | 0x1000 | 0x4000 | 0x0040_0000; // Reparse, offline, encrypted, recall on access.
    if dos_attributes::read_ntfs(path)? & UNSUPPORTED != 0 {
        return Err(invalid(format!(
            "unsupported NTFS reparse point, offline placeholder, or encrypted entry: {}",
            display.display()
        )));
    }
    if xattr::get(path, "system.ntfs_ea")?.is_some_and(|data| !data.is_empty()) {
        return Err(invalid(format!(
            "native NTFS extended attributes require separate export: {}",
            display.display()
        )));
    }
    Ok(())
}

pub struct Import {
    pub mount: ReadOnlyMount,
    pub entries: u64,
}

pub fn open_import(
    source: &LockedSource,
    probe: &Path,
    user_mapping: Option<&Path>,
    destination: Filesystem,
) -> io::Result<Import> {
    check_ntfs_shutdown(source, probe)?;
    open_checked_import(&source.path, user_mapping, destination)
}

pub(crate) fn open_checked_import(
    source: &Path,
    user_mapping: Option<&Path>,
    destination: Filesystem,
) -> io::Result<Import> {
    if destination == Filesystem::Ntfs {
        return Err(invalid("NTFS import requires a Linux destination"));
    }
    let mount = ReadOnlyMount::open(source, user_mapping)?;
    let entries = check_tree(mount.path(), destination)?;
    Ok(Import { mount, entries })
}

fn check_tree(root: &Path, destination: Filesystem) -> io::Result<u64> {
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
        destination.check_linux_import_entry(display, kind)?;
        if xattr::list(&path)
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("could not inspect streams on {}: {err}", path.display()),
                )
            })?
            .any(|name| name.as_bytes().starts_with(b"user."))
        {
            return Err(invalid(format!(
                "alternate NTFS data streams require separate export: {}",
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
