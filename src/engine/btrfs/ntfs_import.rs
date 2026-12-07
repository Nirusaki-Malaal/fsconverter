use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::filesystems::ext4::InodeTime;
use crate::filesystems::ntfs::{dos_attributes, times as ntfs_times};
use rustix::fs::{Timespec, Timestamps};

fn restore_dos_attributes(path: &Path, output: &Path, regular: bool) -> io::Result<()> {
    let flags = dos_attributes::read_import_flags(path)?;
    if flags == 0 {
        return Ok(());
    }

    let encoded = dos_attributes::encode(flags);
    xattr::set(output, dos_attributes::XATTR, encoded.as_bytes())?;
    if regular && flags & dos_attributes::READ_ONLY != 0 {
        let mode = output.symlink_metadata()?.permissions().mode();
        fs::set_permissions(output, fs::Permissions::from_mode(mode & !0o222))?;
        if output.symlink_metadata()?.permissions().mode() & 0o222 != 0 {
            return Err(io::Error::other(format!(
                "read-only mode was not set on {path:?}"
            )));
        }
    }
    if xattr::get(output, dos_attributes::XATTR)?.as_deref() != Some(encoded.as_bytes()) {
        return Err(io::Error::other(format!(
            "DOS attributes differ on {path:?}"
        )));
    }
    Ok(())
}

pub fn restore_metadata(source: &Path, destination: &Path) -> io::Result<()> {
    super::tree_metadata::restore(source, destination, |path, output, input| {
        restore_dos_attributes(path, output, input.is_file())?;
        let times = ntfs_times::read(path)?;
        let timespec = |time: InodeTime| Timespec {
            tv_sec: time.seconds,
            tv_nsec: time.nanos as _,
        };
        let stamp = Timestamps {
            last_access: timespec(times.accessed),
            last_modification: timespec(times.modified),
        };
        super::tree_metadata::set_times(output, &stamp)
    })
}
