//! Detect named streams that cannot retain their storage during conversion.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const SOURCE_PREFIX: &[u8] = b"user.";

pub(super) fn names(path: &Path) -> io::Result<impl Iterator<Item = OsString>> {
    Ok(xattr::list(path)?.filter(|name| name.as_bytes().starts_with(SOURCE_PREFIX)))
}
