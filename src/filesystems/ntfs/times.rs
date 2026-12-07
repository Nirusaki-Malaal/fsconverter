use std::io;
use std::path::Path;

use crate::filesystems::ext4::{InodeTime, InodeTimes};

const EPOCH_DELTA: i64 = 11_644_473_600;
const TICKS_PER_SECOND: u64 = 10_000_000;

pub fn to_filetime(time: InodeTime) -> Option<u64> {
    if time.nanos >= 1_000_000_000 {
        return None;
    }
    let ticks = (i128::from(time.seconds) + i128::from(EPOCH_DELTA)) * i128::from(TICKS_PER_SECOND)
        + i128::from(time.nanos / 100);
    // Windows' FILETIME conversion APIs require the top bit to be clear.
    let ticks = i64::try_from(ticks).ok()?;
    u64::try_from(ticks).ok()
}

pub fn at_ntfs_precision(time: InodeTime) -> InodeTime {
    InodeTime {
        nanos: time.nanos / 100 * 100,
        ..time
    }
}

fn from_filetime(ticks: u64) -> InodeTime {
    InodeTime {
        seconds: (ticks / TICKS_PER_SECOND) as i64 - EPOCH_DELTA,
        nanos: (ticks % TICKS_PER_SECOND) as u32 * 100,
    }
}

pub fn read(path: &Path) -> io::Result<InodeTimes> {
    let raw = xattr::get(path, "system.ntfs_times")?
        .filter(|raw| raw.len() == 32)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing NTFS timestamps"))?;
    let mut times = raw.chunks_exact(8).map(|bytes| {
        from_filetime(u64::from_ne_bytes(
            bytes.try_into().expect("eight-byte timestamp"),
        ))
    });
    let [created, modified, accessed, changed] =
        std::array::from_fn(|_| times.next().expect("four timestamps"));
    Ok(InodeTimes {
        created,
        modified,
        accessed,
        changed,
    })
}
