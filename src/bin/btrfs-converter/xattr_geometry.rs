use std::collections::{HashMap, HashSet};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

// Btrfs stores names with the same CRC32C in a single leaf item.
const LEAF_AND_ITEM_HEADERS: usize = 101 + 25;
const XATTR_RECORD_HEADER: usize = 30;
const MAX_NODE_SIZE: usize = 64 * 1024;

fn btrfs_name_hash(name: &[u8]) -> u32 {
    const CASTAGNOLI_REVERSED: u32 = 0x82f6_3b78;
    let mut crc = !1u32;
    for &byte in name {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let low_bit = crc & 1;
            crc = (crc >> 1) ^ (CASTAGNOLI_REVERSED * low_bit);
        }
    }
    crc
}

pub fn required_nodesize(root: &Path, minimum: usize) -> io::Result<usize> {
    let mut pending = vec![root.to_path_buf()];
    let mut visited = HashSet::new();
    let mut nodesize = minimum;
    while let Some(path) = pending.pop() {
        let metadata = path.symlink_metadata()?;
        if !visited.insert(metadata.ino()) {
            continue;
        }
        if metadata.is_dir() {
            for child in path.read_dir()? {
                pending.push(child?.path());
            }
        }
        let mut leaf_items = HashMap::new();
        for name in xattr::list(&path)? {
            // ACLs in the system namespace are copied by rsync -A.
            let bytes = name.as_encoded_bytes();
            if bytes.starts_with(b"system.")
                && bytes != b"system.posix_acl_access"
                && bytes != b"system.posix_acl_default"
            {
                continue;
            }
            let length = xattr::get(&path, &name)?.map_or(0, |value| value.len());
            let packed = leaf_items
                .entry(btrfs_name_hash(bytes))
                .or_insert(LEAF_AND_ITEM_HEADERS);
            *packed += XATTR_RECORD_HEADER + bytes.len() + length;
            let item_length = *packed;
            if item_length > MAX_NODE_SIZE {
                let relative = path.strip_prefix(root).map_err(io::Error::other)?;
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "extended attribute {name:?} on {relative:?} exceeds the maximum Btrfs metadata node size when packed with attributes of the same hash"
                    ),
                ));
            }
            nodesize = nodesize.max(item_length.next_power_of_two());
        }
    }
    Ok(nodesize)
}
