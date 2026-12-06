use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn run_tool(command: &mut Command) -> io::Result<()> {
    let name = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .map_err(|err| io::Error::new(err.kind(), format!("could not run {name}: {err}")))?;
    if !status.success() {
        return Err(io::Error::other(format!("{name} failed ({status})")));
    }
    Ok(())
}

pub fn absolute_filename(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected an image filename"))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(parent.canonicalize()?.join(name))
}

fn same_inode(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

fn version(metadata: &Metadata) -> (u64, i64, i64, i64, i64) {
    (
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

pub struct LockedSource {
    pub path: PathBuf,
    pub file: File,
    initial: Metadata,
}

impl LockedSource {
    pub fn open(path: PathBuf, replacing: bool) -> io::Result<Self> {
        let named = path.symlink_metadata()?;
        if !named.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source must be a regular image file",
            ));
        }
        let file = OpenOptions::new().read(true).write(replacing).open(&path)?;
        let lock = if replacing {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        lock.map_err(|err| {
            let err = io::Error::from(err);
            io::Error::new(
                err.kind(),
                format!("could not lock source {}: {err}", path.display()),
            )
        })?;

        let initial = file.metadata()?;
        if !same_inode(&named, &initial) || !initial.is_file() {
            return Err(io::Error::other("source changed while opening it"));
        }
        if replacing && initial.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "commit requires an image with a single hard link",
            ));
        }
        let source = Self {
            path,
            file,
            initial,
        };
        source.verify_unchanged()?;
        Ok(source)
    }

    pub fn size(&self) -> u64 {
        self.initial.len()
    }

    pub fn ensure_detached(&self) -> io::Result<()> {
        for entry in std::fs::read_dir("/sys/block")? {
            let entry = entry?;
            if !entry.file_name().as_bytes().starts_with(b"loop") {
                continue;
            }
            let backing = entry.path().join("loop/backing_file");
            let bytes = match std::fs::read(backing) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let filename = std::ffi::OsStr::from_bytes(bytes.strip_suffix(b"\n").unwrap_or(&bytes));
            if filename == self.path.as_os_str()
                || std::fs::metadata(filename).is_ok_and(|meta| same_inode(&self.initial, &meta))
            {
                return Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    format!(
                        "source is attached to {}. Detach it before converting",
                        entry.file_name().to_string_lossy()
                    ),
                ));
            }
        }
        Ok(())
    }

    pub fn verify_unchanged(&self) -> io::Result<()> {
        let current = self.path.symlink_metadata()?;
        if !same_inode(&self.initial, &current) || version(&self.initial) != version(&current) {
            return Err(io::Error::other(format!(
                "source image changed: {}",
                self.path.display()
            )));
        }
        Ok(())
    }
}

pub struct StagedImage {
    // Drop the image before removing its private directory.
    image: tempfile::NamedTempFile,
    directory: tempfile::TempDir,
    destination: PathBuf,
    parent: File,
}

impl StagedImage {
    pub fn new(destination: PathBuf, prefix: &str) -> io::Result<Self> {
        let parent_path = destination.parent().expect("absolute image path");
        let parent = File::open(parent_path)?;
        let directory = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(parent_path)?;
        let image = tempfile::NamedTempFile::new_in(directory.path())?;
        Ok(Self {
            image,
            directory,
            destination,
            parent,
        })
    }

    pub fn file(&self) -> &File {
        self.image.as_file()
    }

    pub fn path(&self) -> &Path {
        self.image.path()
    }

    pub fn verify_named_file(&self) -> io::Result<()> {
        if same_inode(&self.file().metadata()?, &self.path().symlink_metadata()?) {
            Ok(())
        } else {
            Err(io::Error::other(
                "staged image pathname no longer matches its file descriptor",
            ))
        }
    }

    pub fn publish(self, source: &LockedSource, replace_source: bool) -> io::Result<()> {
        self.verify_named_file()?;
        self.file().sync_all().map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("could not sync staged image before publication: {err}"),
            )
        })?;
        let staging_dir = File::open(self.directory.path())?;
        staging_dir.sync_all()?;
        if replace_source {
            // Establish a durable old image and directory entry before the rename.
            source.file.sync_all()?;
        }
        self.parent.sync_all().map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("could not sync destination directory before publication: {err}"),
            )
        })?;
        source.verify_unchanged()?;
        source.ensure_detached()?;

        let Self {
            image,
            directory: _directory,
            destination,
            parent,
        } = self;
        let result = if replace_source {
            image.persist(&destination)
        } else {
            image.persist_noclobber(&destination)
        };
        result.map_err(|err| err.error)?;
        parent.sync_all().map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "image published at {}, but directory sync failed: {err}",
                    destination.display()
                ),
            )
        })?;
        staging_dir.sync_all().map_err(|err| {
            io::Error::new(err.kind(), format!("image published and destination synced, but staging directory sync failed: {err}"))
        })?;
        Ok(())
    }
}
