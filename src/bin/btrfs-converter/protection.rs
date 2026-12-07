use std::io;
use std::path::Path;

use rustix::fs::{ioctl_getflags, ioctl_setflags, open, IFlags, Mode, OFlags};

const PRESERVED: IFlags = IFlags::IMMUTABLE
    .union(IFlags::APPEND)
    .union(IFlags::NOATIME)
    .union(IFlags::NODUMP);

pub fn preserve(source: &Path, destination: &Path) -> io::Result<()> {
    let mut pending = vec![source.to_path_buf()];
    while let Some(path) = pending.pop() {
        let kind = path.symlink_metadata()?.file_type();
        if kind.is_dir() {
            for entry in path.read_dir()? {
                pending.push(entry?.path());
            }
        } else if !kind.is_file() {
            continue;
        }

        let open_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let input = open(&path, open_flags, Mode::empty())?;
        let desired = ioctl_getflags(&input)? & PRESERVED;
        if desired.is_empty() {
            continue;
        }

        let relative = path.strip_prefix(source).map_err(io::Error::other)?;
        let output = open(destination.join(relative), open_flags, Mode::empty())?;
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
    }
    Ok(())
}
