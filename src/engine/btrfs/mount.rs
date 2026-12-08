use std::os::unix::{
    ffi::OsStrExt,
    fs::{FileTypeExt, MetadataExt},
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use crate::image::io::{capture, run_tool};

use crate::adapters::Filesystem;

pub struct LoopMount {
    directory: tempfile::TempDir,
    device: PathBuf,
    image: Option<PathBuf>,
    mounted: bool,
    attached: bool,
}

impl LoopMount {
    pub fn open(path: &Path, filesystem: Filesystem, writable: bool) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("converter-mount-")
            .tempdir()?;
        let mut attach = Command::new("losetup");
        attach.args(["--find", "--show"]);
        if !writable {
            attach.arg("--read-only");
        }
        let dev = capture(attach.arg("--").arg(path))?;
        let device = PathBuf::from(
            String::from_utf8(dev.stdout)
                .map_err(|_| io::Error::other("invalid loop device returned by losetup"))?
                .trim(),
        );
        let mut mount = Self {
            directory,
            device,
            image: Some(path.to_owned()),
            mounted: false,
            attached: true,
        };

        mount.mount(filesystem, writable)?;
        // Linux keeps an in-use loop device until its mount closes, then
        // removes it automatically. This also covers a later forced stop.
        run_tool(Command::new("losetup").arg("-d").arg(&mount.device))?;
        mount.attached = false;
        Ok(mount)
    }

    /// Mount a device owned by the caller. Unmount on close and leave the mapper alone.
    pub fn open_device(path: &Path, filesystem: Filesystem, writable: bool) -> io::Result<Self> {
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
            image: None,
            mounted: false,
            attached: false,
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
        if self.attached {
            run_tool(Command::new("losetup").arg("-d").arg(&self.device))?;
            self.attached = false;
        }
        self.wait_for_detach()
    }

    fn wait_for_detach(&self) -> io::Result<()> {
        let Some(image) = &self.image else {
            return Ok(());
        };
        let device_name = self
            .device
            .file_name()
            .ok_or_else(|| io::Error::other("missing loop device name"))?;
        let backing = Path::new("/sys/block")
            .join(device_name)
            .join("loop/backing_file");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match fs::read(&backing) {
                Ok(bytes) => {
                    let path = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
                    if path != image.as_os_str().as_bytes() {
                        return Ok(());
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(err),
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("loop detach did not finish for {}", image.display()),
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for LoopMount {
    fn drop(&mut self) {
        if self.close().is_err() && self.mounted {
            if run_tool(Command::new("umount").arg("-l").arg(self.path())).is_err() {
                self.directory.disable_cleanup(true);
            } else {
                self.mounted = false;
                let _ = self.close();
            }
        }
    }
}
