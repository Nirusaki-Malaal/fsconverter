//! Source timestamp overrides for NTFS exports.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use crate::filesystems::ext4::{InodeTime, InodeTimes};
use crate::filesystems::ntfs::times as ntfs_times;

pub type TimestampManifest = HashMap<u32, InodeTimes>;

pub fn read(path: &Path) -> io::Result<TimestampManifest> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid source timestamp manifest",
        )
    };
    let mut entries = TimestampManifest::new();
    for line in BufReader::new(File::open(path)?).lines() {
        let line = line?;
        let mut fields = line.split_ascii_whitespace();
        let inode = fields
            .next()
            .and_then(|word| word.parse::<u32>().ok())
            .ok_or_else(invalid)?;
        let mut time = || {
            let seconds = fields.next()?.parse().ok()?;
            let nanos = fields.next()?.parse().ok()?;
            let time = InodeTime { seconds, nanos };
            ntfs_times::to_filetime(time).map(|_| time)
        };
        let times = InodeTimes {
            created: time().ok_or_else(invalid)?,
            modified: time().ok_or_else(invalid)?,
            accessed: time().ok_or_else(invalid)?,
            changed: time().ok_or_else(invalid)?,
        };
        if fields.next().is_some() || entries.insert(inode, times).is_some() {
            return Err(invalid());
        }
    }
    Ok(entries)
}
