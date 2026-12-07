use std::io;
use std::path::Path;
use std::process::Command;

use ext4_to_ntfs::image_io::run_tool;
use rustix::fs::{statx, AtFlags, StatxAttributes, StatxFlags, CWD};

const PROTECTION: StatxAttributes = StatxAttributes::IMMUTABLE.union(StatxAttributes::APPEND);

fn attributes(path: &Path) -> io::Result<StatxAttributes> {
    let info = statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::TYPE)?;
    if !info.stx_attributes_mask.contains(PROTECTION) {
        return Err(io::Error::other(format!(
            "cannot verify inode protection flags on {}",
            path.display()
        )));
    }
    Ok(info.stx_attributes & PROTECTION)
}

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
        let wanted = attributes(&path)?;
        if wanted.is_empty() {
            continue;
        }
        let relative = path.strip_prefix(source).map_err(io::Error::other)?;
        let target = destination.join(relative);
        if attributes(&target)? != wanted {
            let mode = if wanted == PROTECTION {
                "+ai"
            } else if wanted.contains(StatxAttributes::IMMUTABLE) {
                "+i"
            } else {
                "+a"
            };
            run_tool(Command::new("chattr").arg(mode).arg(&target))?;
            if attributes(&target)? != wanted {
                return Err(io::Error::other(format!(
                    "inode protection flags differ on staged file {}",
                    relative.display()
                )));
            }
        }
    }
    Ok(())
}
