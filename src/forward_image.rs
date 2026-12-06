use std::fs::File;
use std::io;
use std::path::Path;
use std::process::Command;

use ext4_to_ntfs::filesystem_checks::{check_ext4, check_ntfs};
use ext4_to_ntfs::image_io::{absolute_filename, run_tool, LockedSource, StagedImage};

pub fn commit<T>(path: &Path, convert: impl FnOnce(&File, u64) -> io::Result<T>) -> io::Result<T> {
    let source = LockedSource::open(absolute_filename(path)?, true)?;
    check_ext4(&source.path)?;
    let image = StagedImage::new(source.path.clone(), ".ext4-to-ntfs-")?;
    run_tool(
        Command::new("cp")
            .args([
                "--reflink=auto",
                "--sparse=always",
                "--preserve=mode,ownership,xattr",
                "--",
            ])
            .arg(&source.path)
            .arg(image.path()),
    )?;
    image.verify_named_file()?;
    source.verify_unchanged()?;
    let report = convert(image.file(), source.size())?;
    check_ntfs(image.path())?;
    image.publish(&source, true)?;
    Ok(report)
}
