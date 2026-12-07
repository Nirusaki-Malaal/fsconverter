use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::dos_attributes;

fn input_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn check_ntfs_entry(path: &Path, display: &Path) -> io::Result<()> {
    // These flags describe Windows-specific data or behavior that mkfs.ext4 cannot copy.
    const UNSUPPORTED: u32 = 0x0400 | 0x1000 | 0x4000 | 0x0040_0000; // Reparse, offline, encrypted, recall on access.
    if dos_attributes::read_ntfs(path)? & UNSUPPORTED != 0 {
        return Err(input_error(format!(
            "unsupported NTFS reparse point, offline placeholder, or encrypted entry: {}",
            display.display()
        )));
    }
    if xattr::get(path, "system.ntfs_ea")?.is_some_and(|data| !data.is_empty()) {
        return Err(input_error(format!(
            "native NTFS extended attributes require separate export: {}",
            display.display()
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub enum TreeDestination {
    Ext4,
    Btrfs,
}

pub fn check_tree(root: &Path, destination: TreeDestination) -> io::Result<u64> {
    let mut pending = vec![root.to_path_buf()];
    let mut count = 0;
    let lost_and_found = root.join("lost+found");
    let filesystem = match destination {
        TreeDestination::Ext4 => "ext4",
        TreeDestination::Btrfs => "Btrfs",
    };
    while let Some(path) = pending.pop() {
        let display = path.strip_prefix(root).unwrap_or(&path);
        check_ntfs_entry(&path, display)?;
        let kind = path.symlink_metadata()?.file_type();
        if !(kind.is_file() || kind.is_dir() || kind.is_symlink()) {
            return Err(input_error(format!(
                "unsupported special file {}",
                path.display()
            )));
        }
        if kind.is_symlink() && dos_attributes::read_import_flags(&path)? != 0 {
            return Err(input_error(format!(
                "Linux symlink cannot store NTFS DOS attributes: {}",
                display.display()
            )));
        }
        if matches!(destination, TreeDestination::Ext4) && path == lost_and_found && !kind.is_dir()
        {
            return Err(input_error(
                "the source has a non-directory named lost+found at its root",
            ));
        }
        if xattr::list(&path)
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("could not inspect streams on {}: {err}", path.display()),
                )
            })?
            .any(|name| name.as_bytes().starts_with(b"user."))
        {
            return Err(input_error(format!(
                "alternate NTFS data streams require separate export: {}",
                display.display()
            )));
        }

        count += 1;
        if kind.is_dir() {
            for entry in fs::read_dir(&path)? {
                let entry = entry?;
                if entry.file_name().as_bytes().len() > 255 {
                    let path = entry.path();
                    let relative = path.strip_prefix(root).map_err(io::Error::other)?;
                    return Err(input_error(format!(
                        "filename exceeds the {filesystem} limit of 255 bytes: {relative:?}"
                    )));
                }
                pending.push(entry.path());
            }
        }
    }
    Ok(count)
}
