use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::input_error;

pub fn check_tree(root: &Path) -> io::Result<u64> {
    let mut pending = vec![root.to_path_buf()];
    let mut count = 0;
    let lost_and_found = root.join("lost+found");
    while let Some(path) = pending.pop() {
        let kind = path.symlink_metadata()?.file_type();
        if !(kind.is_file() || kind.is_dir() || kind.is_symlink()) {
            return Err(input_error(format!(
                "unsupported special file {}",
                path.display()
            )));
        }
        if path == lost_and_found && !kind.is_dir() {
            return Err(input_error(
                "the source has a non-directory named lost+found at its root",
            ));
        }
        if xattr::list(&path)
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("could not inspect streams on {}: {err}", path.display()),
                )
            })?
            .any(|name| name.as_bytes().starts_with(b"user."))
        {
            return Err(input_error(format!(
                "alternate NTFS data streams require separate export: {}",
                path.strip_prefix(root).unwrap_or(&path).display()
            )));
        }

        count += 1;
        if kind.is_dir() {
            for entry in fs::read_dir(&path)? {
                let entry = entry?;
                if entry.file_name().as_bytes().len() > 255 {
                    return Err(input_error(format!(
                        "filename exceeds the ext4 limit of 255 bytes: {}",
                        entry.path().display()
                    )));
                }
                pending.push(entry.path());
            }
        }
    }
    Ok(count)
}
