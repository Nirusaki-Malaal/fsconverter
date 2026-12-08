use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{fs, io};

use crate::image::io::{capture, run_tool};

use crate::adapters::Filesystem;

pub struct DeviceMount {
    directory: tempfile::TempDir,
    device: PathBuf,
    mounted: bool,
}

impl DeviceMount {
    /// Mount a device owned by the caller. Unmount on close and leave the mapper alone.
    pub fn open(path: &Path, filesystem: Filesystem, writable: bool) -> io::Result<Self> {
        if !path.metadata()?.file_type().is_block_device() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a block device",
            ));
        }
        let mut mount = Self {
            directory: tempfile::Builder::new()
                .prefix("converter-mount-")
                .tempdir()?,
            device: path.to_owned(),
            mounted: false,
        };
        mount.mount(filesystem, writable)?;
        Ok(mount)
    }

    fn mount(&mut self, filesystem: Filesystem, writable: bool) -> io::Result<()> {
        let options = match (filesystem, writable) {
            (Filesystem::Btrfs, false) => {
                "ro,rescue=nologreplay,skip_balance,subvolid=5,nodev,nosuid,noexec"
            }
            (Filesystem::Btrfs, true) => "rw,noatime,skip_balance,subvolid=5,nodev,nosuid,noexec",
            (Filesystem::Ext4, false) => "ro,noload,nodev,nosuid,noexec",
            (Filesystem::Ext4, true) => "rw,noatime,nodev,nosuid,noexec",
            (Filesystem::Ntfs, _) => return Err(io::Error::other("NTFS requires the FUSE reader")),
        };
        run_tool(
            Command::new("mount")
                .args(["-t", &filesystem.to_string(), "-o", options])
                .arg(&self.device)
                .arg(self.path()),
        )?;
        self.mounted = true;

        let device_number = self.device.metadata()?.rdev();
        let matches = if filesystem == Filesystem::Btrfs {
            let devices = capture(
                Command::new("btrfs")
                    .args(["filesystem", "show"])
                    .arg(self.path()),
            )?;
            let shown = String::from_utf8_lossy(&devices.stdout);
            let mut paths = shown.lines().filter_map(|line| {
                let line = line.trim_start();
                line.starts_with("devid")
                    .then(|| line.rsplit_once(" path ").map(|(_, path)| path))
                    .flatten()
            });
            paths.next().is_some_and(|path| {
                fs::metadata(path).is_ok_and(|meta| {
                    meta.file_type().is_block_device() && meta.rdev() == device_number
                })
            }) && paths.next().is_none()
        } else {
            let device = format!(
                "{}:{}",
                rustix::fs::major(device_number),
                rustix::fs::minor(device_number)
            );
            let mounted = capture(
                Command::new("findmnt")
                    .args(["-n", "-o", "MAJ:MIN", "--mountpoint"])
                    .arg(self.path()),
            )?;
            String::from_utf8_lossy(&mounted.stdout).trim() == device
        };
        if !matches {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "mounted filesystem did not use its assigned device",
            ));
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    pub fn close(&mut self) -> io::Result<()> {
        if self.mounted {
            run_tool(Command::new("umount").arg(self.path()))?;
            self.mounted = false;
        }
        Ok(())
    }
}

impl Drop for DeviceMount {
    fn drop(&mut self) {
        if self.close().is_err() && self.mounted {
            if run_tool(Command::new("umount").arg("-l").arg(self.path())).is_err() {
                self.directory.disable_cleanup(true);
            }
        }
    }
}
