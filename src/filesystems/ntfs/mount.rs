use std::ffi::OsString;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::Command;

use crate::image::io::run_tool;

pub struct ReadOnlyMount {
    directory: tempfile::TempDir,
    active: bool,
}

impl ReadOnlyMount {
    pub fn open(source: &Path) -> io::Result<Self> {
        Self::open_mapped(source, None)
    }

    pub(crate) fn open_mapped(source: &Path, mapping: Option<&Path>) -> io::Result<Self> {
        if !source.metadata()?.file_type().is_block_device() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an NTFS block device",
            ));
        }
        let directory = tempfile::Builder::new().prefix("ntfs-to-ext4-").tempdir()?;
        let underlying_device = directory.path().metadata()?.dev();
        let mut mount = Self {
            directory,
            active: false,
        };
        let mut options =
            OsString::from("ro,norecover,nodev,nosuid,noexec,no_def_opts,streams_interface=xattr");
        if let Some(path) = mapping {
            options.push(",acl,usermapping=");
            options.push(path.as_os_str());
        } else {
            options.push(",fmask=0177,dmask=0077,usermapping=/dev/null");
        }
        let result = run_tool(
            Command::new("ntfs-3g")
                .arg("-o")
                .arg(options)
                .arg(source)
                .arg(mount.directory.path())
                .env("LC_ALL", "C.UTF-8"),
        );
        mount.active = mount.directory.path().metadata()?.dev() != underlying_device;
        result?;
        if !mount.active {
            return Err(io::Error::other("ntfs-3g did not mount the NTFS device"));
        }
        Ok(mount)
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    pub fn close(&mut self) -> io::Result<()> {
        run_tool(
            Command::new("fusermount3")
                .arg("-u")
                .arg(self.directory.path()),
        )?;
        self.active = false;
        Ok(())
    }
}

impl Drop for ReadOnlyMount {
    fn drop(&mut self) {
        if self.active && self.close().is_err() {
            // A lazy unmount can detach a busy read-only mount during cleanup.
            let _ = run_tool(
                Command::new("fusermount3")
                    .args(["-u", "-z"])
                    .arg(self.directory.path()),
            );
        }
    }
}
