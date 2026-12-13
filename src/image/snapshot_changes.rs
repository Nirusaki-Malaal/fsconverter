//! Check the persistent Device Mapper exception table before publication.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use super::bitmap::BitSet;
use super::partition_journal::CHUNK;

const ENTRY_BYTES: usize = 16;
const AREA_STRIDE: u64 = CHUNK / ENTRY_BYTES as u64 + 1;
const HEADER: [u8; 16] = [b'S', b'n', b'A', b'p', 1, 0, 0, 0, 1, 0, 0, 0, 8, 0, 0, 0];

pub(super) fn verify(
    store: &File,
    store_chunks: u64,
    payload: &BitSet,
    expected_changes: u64,
) -> io::Result<()> {
    read(store, store_chunks, payload, expected_changes).map(|_| ())
}

pub(super) fn read(
    store: &File,
    store_chunks: u64,
    payload: &BitSet,
    expected_changes: u64,
) -> io::Result<Vec<super::metadata_replay::Change>> {
    let mut changes = Vec::new();
    let mut header = [0; HEADER.len()];
    store.read_exact_at(&mut header, 0)?;
    if header != HEADER {
        return Err(invalid("unsupported or invalid persistent snapshot header"));
    }
    let mut source_seen = BitSet::new(payload.len());
    let mut store_seen = BitSet::new(store_chunks);
    let mut area = [0; CHUNK as usize];
    let mut count = 0;
    for chunk in (1..store_chunks).step_by(AREA_STRIDE as usize) {
        store.read_exact_at(&mut area, chunk * CHUNK)?;
        for entry in area.chunks_exact(ENTRY_BYTES) {
            let origin = u64::from_le_bytes(entry[..8].try_into().unwrap());
            let staged = u64::from_le_bytes(entry[8..].try_into().unwrap());
            if staged == 0 {
                return if count == expected_changes {
                    Ok(changes)
                } else {
                    Err(invalid("snapshot change count disagrees with the kernel"))
                };
            }
            if origin >= payload.len()
                || source_seen.get(origin)
                || staged >= store_chunks
                || staged % AREA_STRIDE == 1
                || store_seen.get(staged)
                || count >= expected_changes
            {
                return Err(invalid("invalid persistent snapshot change entry"));
            }
            if payload.get(origin) {
                return Err(invalid(format!(
                    "snapshot tried to change protected file data at byte {}",
                    origin * CHUNK
                )));
            }
            source_seen.set(origin);
            store_seen.set(staged);
            changes.push(super::metadata_replay::Change {
                destination_block: origin,
                image_block: staged,
            });
            count += 1;
        }
    }
    Err(invalid("persistent snapshot table has no end marker"))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_payload_changes_and_corrupt_recovery_records() {
        let store = tempfile::tempfile().unwrap();
        store.set_len(8 * CHUNK).unwrap();
        store.write_all_at(&HEADER, 0).unwrap();
        let mut payload = BitSet::new(64);
        payload.set(17);
        let entry = |offset, origin: u64, staged: u64| {
            store.write_all_at(&origin.to_le_bytes(), offset).unwrap();
            store
                .write_all_at(&staged.to_le_bytes(), offset + 8)
                .unwrap();
        };
        entry(CHUNK, 16, 2);
        assert!(verify(&store, 8, &payload, 1).is_ok());
        assert!(verify(&store, 8, &payload, 2).is_err());
        entry(CHUNK + 16, 17, 3);
        assert!(verify(&store, 8, &payload, 2)
            .unwrap_err()
            .to_string()
            .contains("protected file data"));
        entry(CHUNK + 16, 18, 2);
        assert!(verify(&store, 8, &payload, 2).is_err());
        entry(CHUNK + 16, 18, 8);
        assert!(verify(&store, 8, &payload, 2).is_err());
    }
}
