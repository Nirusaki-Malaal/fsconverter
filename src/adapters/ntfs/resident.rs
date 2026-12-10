//! Materialize small MFT-resident values in free source clusters on the snapshot.
//! Ordinary file extents are never rewritten by this handler.
use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

use crate::image::bitmap::BitSet;
use crate::image::file_blocks::{DataRun, SourceBlocks};

pub(crate) fn materialize(
    root: &Path,
    snapshot: &File,
    blocks: &mut SourceBlocks,
    free: &BitSet,
    output_bytes: u64,
) -> io::Result<()> {
    if !blocks
        .files
        .values()
        .any(|file| file.bytes != 0 && file.runs.is_empty())
    {
        return Ok(());
    }
    if !crate::engine::mixed::enabled() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "resident rewrite requires mixed mode",
        ));
    }
    let mut pending = vec![root.to_path_buf()];
    let mut seen = HashSet::new();
    let mut next = (output_bytes / 4096).min(free.len());
    let mut rewritten = 0u64;
    let mut count = 0u64;
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            let metadata = path.symlink_metadata()?;
            if metadata.is_dir() {
                pending.push(path);
                continue;
            }
            if !metadata.is_file() || !seen.insert(metadata.ino()) {
                continue;
            }
            let file = blocks.files.get_mut(&metadata.ino()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "missing NTFS file binding")
            })?;
            if file.bytes == 0 || !file.runs.is_empty() {
                continue;
            }
            if !crate::engine::mixed::enabled() || file.bytes > 4096 || file.bytes != metadata.len()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid resident rewrite plan",
                ));
            }
            let cluster = loop {
                next = next.checked_sub(1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::StorageFull,
                        "no free cluster for resident NTFS data",
                    )
                })?;
                // Avoid the Btrfs superblock reservations as this intermediate
                // ext4 filesystem can subsequently be converted to Btrfs.
                let reserved = next < 256
                    || (16384..16400).contains(&next)
                    || (67108864..67108880).contains(&next);
                if !reserved && free.get(next) && !blocks.payload.get(next) {
                    break next;
                }
            };
            let data = fs::read(&path)?;
            if data.len() as u64 != file.bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "resident source size changed",
                ));
            }
            let mut padded = [0; 4096];
            padded[..data.len()].copy_from_slice(&data);
            snapshot.write_all_at(&padded, cluster * 4096)?;
            // Every rewritten byte is compared even when full-tree verification
            // is disabled. sync_all below also propagates write failures.
            let mut observed = [0; 4096];
            snapshot.read_exact_at(&mut observed, cluster * 4096)?;
            if observed != padded {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "resident rewrite verification failed",
                ));
            }
            file.runs.push(DataRun {
                logical_cluster: 0,
                disk_cluster: Some(cluster),
                clusters: 1,
            });
            blocks.payload.set(cluster);
            rewritten += file.bytes;
            count += 1;
        }
    }
    if count != 0 {
        snapshot.sync_all()?;
        println!("Mixed conversion rewrote {rewritten} bytes in {count} resident NTFS files ({count} allocated clusters). Other file blocks reused.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::file_blocks::FileBlocks;
    use std::collections::HashMap;

    #[test]
    fn refuses_without_opt_in_or_space_and_preserves_existing_payload() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        fs::create_dir(&root).unwrap();
        let file = root.join("small");
        fs::write(&file, b"resident").unwrap();
        let inode = file.metadata().unwrap().ino();
        let snapshot = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(temp.path().join("snapshot"))
            .unwrap();
        snapshot.set_len(512 * 4096).unwrap();
        snapshot.write_all_at(&[0x79; 4096], 300 * 4096).unwrap();
        let mut original = BitSet::new(512);
        original.set(300);
        let mut blocks = SourceBlocks {
            payload: original,
            files: HashMap::from([(
                inode,
                FileBlocks {
                    bytes: 8,
                    runs: vec![],
                },
            )]),
        };
        let mut free = BitSet::new(512);
        free.set(300); // A contradictory free bit must never permit overwrite.
        assert_eq!(
            materialize(&root, &snapshot, &mut blocks, &free, 512 * 4096)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        crate::engine::mixed::with_rewriting(true, || {
            assert_eq!(
                materialize(&root, &snapshot, &mut blocks, &free, 512 * 4096)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::StorageFull
            );
            free.set(301);
            materialize(&root, &snapshot, &mut blocks, &free, 512 * 4096).unwrap();
        });
        assert_eq!(blocks.files[&inode].runs[0].disk_cluster, Some(301));
        let mut observed = [0; 4096];
        snapshot.read_exact_at(&mut observed, 300 * 4096).unwrap();
        assert_eq!(observed, [0x79; 4096]);
        snapshot.read_exact_at(&mut observed, 301 * 4096).unwrap();
        assert_eq!(&observed[..8], b"resident");
        assert!(observed[8..].iter().all(|&byte| byte == 0));
    }
}
