use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::Command;

use crate::filesystems::ntfs::dos_attributes;
use crate::filesystems::ntfs::mount::ReadOnlyMount;
use crate::image::checks::{
    check_ntfs_shutdown, ntfs_volume_bytes, probe_ntfs_shutdown, read_label, NTFS_SECTOR,
};
use crate::image::io::{capture, LockedSource};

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

fn open_checked_import(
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

pub(crate) struct PartitionImport {
    pub import: Import,
    pub size: u64,
    pub label: String,
}

/// Verify shutdown and inspect the tree before erasing boot records on the snapshot.
pub(crate) fn prepare_partition_import(
    source: &Path,
    snapshot: &Path,
    destination: Filesystem,
) -> io::Result<PartitionImport> {
    let origin = source.metadata()?;
    let target = snapshot.metadata()?;
    if !origin.file_type().is_block_device()
        || !target.file_type().is_block_device()
        || origin.rdev() == target.rdev()
        || capture(Command::new("blockdev").arg("--getro").arg(source))?.stdout != b"1\n"
    {
        return Err(invalid(
            "expected a read-only source and a separate snapshot device",
        ));
    }
    let mut staged = File::options().read(true).write(true).open(snapshot)?;
    let size = staged.seek(SeekFrom::End(0))?;
    if size < NTFS_SECTOR || size != File::open(source)?.seek(SeekFrom::End(0))? {
        return Err(invalid("invalid source and snapshot sizes"));
    }
    let mut boot = [0; NTFS_SECTOR as usize];
    staged.read_exact_at(&mut boot, 0)?;
    let bytes = ntfs_volume_bytes(&boot)?;
    if bytes > size {
        return Err(invalid("NTFS volume exceeds the snapshot bounds"));
    }
    // Preflight validated the alternate, which can still be at the physical
    // partition end after shrinking. ntfsfix checks the end of its device.
    staged.write_all_at(&boot, size - NTFS_SECTOR)?;
    staged.sync_all()?;
    Filesystem::Ntfs.check(snapshot)?;
    probe_ntfs_shutdown(snapshot)?;
    let label = read_label(source)?;
    destination.validate_label(&label)?;
    let import = open_checked_import(source, None, destination)?;
    let zero = [0; NTFS_SECTOR as usize];
    staged.write_all_at(&zero, 0)?;
    staged.write_all_at(&zero, size - NTFS_SECTOR)?;
    if bytes != size {
        staged.write_all_at(&zero, bytes - NTFS_SECTOR)?;
    }
    staged.sync_all()?;
    Ok(PartitionImport {
        import,
        size,
        label,
    })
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
