use std::fs;
use std::io;
use std::path::Path;

use rustix::fs::{ioctl_getflags, ioctl_setflags, open, IFlags, Mode, OFlags};

const PRESERVED: IFlags = IFlags::IMMUTABLE
    .union(IFlags::APPEND)
    .union(IFlags::NOATIME)
    .union(IFlags::NODUMP)
    .union(IFlags::SYNC);

const OPEN_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const CASEFOLD: IFlags = IFlags::from_bits_retain(0x4000_0000);

fn visit_flags(
    source: &Path,
    directories_only: bool,
    mut visit: impl FnMut(&Path, IFlags) -> io::Result<()>,
) -> io::Result<()> {
    let mut pending = vec![source.to_path_buf()];
    while let Some(path) = pending.pop() {
        let kind = path.symlink_metadata()?.file_type();
        if kind.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        } else if directories_only || !kind.is_file() {
            continue;
        }
        let input = open(&path, OPEN_FLAGS, Mode::empty())?;
        let relative = path.strip_prefix(source).map_err(io::Error::other)?;
        visit(relative, ioctl_getflags(&input)?)?;
    }
    Ok(())
}

pub fn reject_casefold(source: &Path) -> io::Result<()> {
    visit_flags(source, true, |path, flags| {
        if flags.contains(CASEFOLD) {
            return Err(super::invalid(format!(
                "casefolded ext4 directory cannot retain case-insensitive lookup on Btrfs: {:?}",
                path
            )));
        }
        Ok(())
    })
}

pub fn reject_nocow(source: &Path) -> io::Result<()> {
    visit_flags(source, false, |path, flags| {
        if flags.contains(IFlags::NOCOW) {
            return Err(super::invalid(format!(
                "Btrfs no-copy-on-write flag (+C) on {:?} cannot be preserved. Pass --allow-lossy-metadata to proceed",
                path
            )));
        }
        Ok(())
    })
}

pub fn preserve(source: &Path, destination: &Path) -> io::Result<()> {
    visit_flags(source, false, |relative, flags| {
        let desired = flags & PRESERVED;
        if desired.is_empty() {
            return Ok(());
        }
        let output = open(destination.join(relative), OPEN_FLAGS, Mode::empty())?;
        let current = ioctl_getflags(&output)?;
        if current & PRESERVED != desired {
            ioctl_setflags(&output, (current - PRESERVED) | desired).map_err(|err| {
                io::Error::other(format!(
                    "could not copy inode flags on {}: {err}",
                    relative.display()
                ))
            })?;
            if ioctl_getflags(&output)? & PRESERVED != desired {
                return Err(io::Error::other(format!(
                    "inode flags differ on staged file {}",
                    relative.display()
                )));
            }
        }
        Ok(())
    })
}
