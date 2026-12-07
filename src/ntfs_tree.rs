use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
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
                    return Err(input_error(format!(
                        "filename exceeds the {filesystem} limit of 255 bytes: {}",
                        entry.path().display()
                    )));
                }
                pending.push(entry.path());
            }
        }
    }
    Ok(count)
}

// The imported Linux mode enforces the Windows read-only bit on regular
// files. The xattr retains the DOS flags for a later conversion back to NTFS.
pub fn apply_dos_attributes(source: &Path, destination: &Path) -> io::Result<()> {
    let mut pending = vec![source.to_owned()];
    let mut seen = HashSet::new();
    while let Some(path) = pending.pop() {
        let input = path.symlink_metadata()?;
        if input.is_dir() {
            for entry in path.read_dir()? {
                pending.push(entry?.path());
            }
        }
        if !seen.insert(input.ino()) {
            continue;
        }
        let flags = dos_attributes::read_import_flags(&path)?;
        if flags == 0 {
            continue;
        }
        let relative = path.strip_prefix(source).map_err(io::Error::other)?;
        let output = destination.join(relative);
        let encoded = dos_attributes::encode(flags);
        xattr::set(&output, dos_attributes::XATTR, encoded.as_bytes())?;
        if input.is_file() && flags & dos_attributes::READ_ONLY != 0 {
            let mode = output.symlink_metadata()?.permissions().mode();
            fs::set_permissions(&output, fs::Permissions::from_mode(mode & !0o222))?;
            if output.symlink_metadata()?.permissions().mode() & 0o222 != 0 {
                return Err(io::Error::other(format!(
                    "read-only mode was not set on {relative:?}"
                )));
            }
        }
        if xattr::get(&output, dos_attributes::XATTR)?.as_deref() != Some(encoded.as_bytes()) {
            return Err(io::Error::other(format!(
                "DOS attributes differ on {relative:?}"
            )));
        }
    }
    Ok(())
}
