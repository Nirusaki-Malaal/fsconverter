//! Durable metadata redo records in blocks that are free in both layouts.
//!
//! A caller must hold the partition's exclusive claim and prove that the
//! locator block may be replaced. Staging can write only to common free space
//! and the locator. Publication never uses the temporary metadata image.

use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;

use super::bitmap::BitSet;
use super::metadata_store::find_common_space;
use super::partition_journal::{checksum, CHUNK};

const MAGIC: &[u8; 8] = b"FSMETA01";
const BLOCK: usize = CHUNK as usize;
const ENTRY: usize = 16;
const RANGES_OFFSET: usize = 64;
const MAX_RUNS: usize = (BLOCK - RANGES_OFFSET - 4) / 16;

#[derive(Clone, Copy)]
pub struct Geometry {
    pub partition_blocks: u64,
    pub anchor_block: u64,
    pub partition_id: [u8; 16],
}

pub struct MetadataSource<'a> {
    pub image: &'a File,
    pub changes: &'a [Change],
    pub source_free: &'a BitSet,
    pub destination_free: &'a BitSet,
    pub protected_files: &'a BitSet,
}

#[derive(Clone, Copy)]
pub struct Change {
    pub destination_block: u64,
    pub image_block: u64,
}

pub struct Ready {
    geometry: Geometry,
    runs: Vec<Range<u64>>,
    count: u64,
    index_checksum: u32,
}

struct Entry {
    block: u64,
    checksum: u32,
}

/// Write and flush the metadata redo records, then publish the replay locator
/// in a separate flush. A crash before that locator cannot authorize replay.
pub fn prepare(disk: &File, geometry: Geometry, source: MetadataSource<'_>) -> io::Result<Ready> {
    check_geometry(geometry)?;
    let available = source.source_free.len().min(source.destination_free.len());
    if source.protected_files.len() != geometry.partition_blocks
        || available > geometry.partition_blocks
        || source.protected_files.get(geometry.anchor_block)
    {
        return Err(invalid("metadata replay has an invalid protected file map"));
    }
    if open(disk, geometry)?.is_some() {
        return Err(invalid("a metadata replay already owns the locator"));
    }
    let count = source.changes.len() as u64;
    check_count(geometry, count)?;
    let mut change_map = BitSet::new(geometry.partition_blocks);
    for change in source.changes {
        let block = change.destination_block;
        if block >= geometry.partition_blocks
            || block == geometry.anchor_block
            || source.protected_files.get(block)
            || change_map.get(block)
        {
            return Err(invalid(
                "metadata replay targets a file, locator, or duplicate block",
            ));
        }
        change_map.set(block);
    }

    let mut usable = source.destination_free.clone();
    let exclusions = source
        .protected_files
        .set_ranges()
        .chain(change_map.set_ranges());
    for range in exclusions {
        usable.clear_range(range.start, range.end - range.start);
    }
    if geometry.anchor_block < usable.len() {
        usable.clear(geometry.anchor_block);
    }
    let index_blocks = index_size(count)?.div_ceil(CHUNK);
    let runs = find_common_space(
        source.source_free,
        &usable,
        &[],
        count + index_blocks,
        MAX_RUNS,
    )?;
    let mut index = reserved_vec(index_size(count)?)?;
    let mut entries = Cursor::new(&runs);
    let mut data = Cursor::new(&runs);
    data.skip(index_blocks)?;
    let mut buffer = [0; BLOCK];

    let mut changes = source.changes.to_vec();
    changes.sort_unstable_by_key(|change| change.destination_block);
    println!(
        "Allocating recovery storage: {} records, {} index blocks, {} free-space runs.",
        count,
        index_blocks,
        runs.len()
    );
    for (position, change) in changes.into_iter().enumerate() {
        source
            .image
            .read_exact_at(&mut buffer, byte_offset(change.image_block)?)?;
        disk.write_all_at(&buffer, byte_offset(data.next()?)?)?;
        index.extend_from_slice(&change.destination_block.to_le_bytes());
        index.extend_from_slice(&checksum(&buffer).to_le_bytes());
        index.extend_from_slice(&[0; 4]);
        if position % 128 == 0 || position as u64 + 1 == count {
            crate::engine::progress::work(position as u64 + 1, count, "Storing recovery records");
        }
    }
    for chunk in index.chunks(BLOCK) {
        buffer.fill(0);
        buffer[..chunk.len()].copy_from_slice(chunk);
        disk.write_all_at(&buffer, byte_offset(entries.next()?)?)?;
    }
    let ready = Ready {
        geometry,
        runs,
        count,
        index_checksum: checksum(&index),
    };
    disk.sync_all()?;
    disk.write_all_at(&ready.encode(), byte_offset(geometry.anchor_block)?)?;
    disk.sync_all()?;
    open(disk, geometry)?.ok_or_else(|| invalid("metadata replay locator did not persist"))
}

/// Discard staging by dropping the locator. The redo records remain in blocks
/// that are free in both layouts and are never dereferenced without it.
pub fn discard(disk: &File, geometry: Geometry) -> io::Result<()> {
    check_geometry(geometry)?;
    disk.write_all_at(&[0; BLOCK], byte_offset(geometry.anchor_block)?)?;
    disk.sync_all()
}

/// Load the on-disk locator without assuming either filesystem is readable.
pub fn open(disk: &File, geometry: Geometry) -> io::Result<Option<Ready>> {
    check_geometry(geometry)?;
    let mut anchor = [0; BLOCK];
    disk.read_exact_at(&mut anchor, byte_offset(geometry.anchor_block)?)?;
    if &anchor[..8] != MAGIC {
        return Ok(None);
    }
    if anchor[8..24] != geometry.partition_id
        || number(&anchor[24..32]) != geometry.partition_blocks
        || number(&anchor[32..40]) != geometry.anchor_block
        || checksum(&anchor[..BLOCK - 4]) != word(&anchor[BLOCK - 4..])
    {
        return Err(invalid(
            "metadata replay locator failed identity or checksum validation",
        ));
    }
    let count = number(&anchor[40..48]);
    check_count(geometry, count)?;
    let index_checksum = word(&anchor[48..52]);
    let length = word(&anchor[52..56]) as usize;
    if !(1..=MAX_RUNS).contains(&length) {
        return Err(invalid("metadata replay locator has an invalid run count"));
    }
    let mut runs = Vec::with_capacity(length);
    let mut prior_end = 0;
    let mut total = 0;
    for entry in anchor[RANGES_OFFSET..RANGES_OFFSET + 16 * length].chunks_exact(16) {
        let start = number(&entry[..8]);
        let end = number(&entry[8..]);
        if start < prior_end
            || start >= end
            || end > geometry.partition_blocks
            || (start..end).contains(&geometry.anchor_block)
        {
            return Err(invalid(
                "metadata replay runs are invalid or overlap the locator",
            ));
        }
        runs.push(start..end);
        prior_end = end;
        total += end - start;
    }
    if total != count + index_size(count)?.div_ceil(CHUNK) {
        return Err(invalid(
            "metadata replay locator disagrees with the record size",
        ));
    }
    Ok(Some(Ready {
        geometry,
        runs,
        count,
        index_checksum,
    }))
}

impl Ready {
    /// Validate every record before writing any destination block. Keep the
    /// locator until the caller has verified the target and retired it.
    pub fn replay(&self, disk: &File) -> io::Result<()> {
        let entries = self.read_index(disk)?;
        let offset = index_size(self.count)?.div_ceil(CHUNK);
        let mut data = Cursor::new(&self.runs);
        data.skip(offset)?;
        let mut buffer = [0; BLOCK];
        println!(
            "Validating {} recovery records before any destination write.",
            entries.len()
        );
        for (position, entry) in entries.iter().enumerate() {
            read_record(disk, data.next()?, entry, &mut buffer)?;
            if position % 128 == 0 || position + 1 == entries.len() {
                crate::engine::progress::work(
                    position as u64 + 1,
                    entries.len() as u64,
                    "Validating recovery records",
                );
            }
        }
        let mut data = Cursor::new(&self.runs);
        data.skip(offset)?;
        let mut boot = None;
        println!(
            "Publishing verified metadata: {} blocks ({} bytes).",
            entries.len(),
            entries.len() as u64 * CHUNK
        );
        for (position, entry) in entries.iter().enumerate() {
            read_record(disk, data.next()?, entry, &mut buffer)?;
            if entry.block == 0 {
                boot = Some(buffer);
            } else {
                disk.write_all_at(&buffer, byte_offset(entry.block)?)?;
            }
            if position % 128 == 0 || position + 1 == entries.len() {
                crate::engine::progress::work(
                    position as u64 + 1,
                    entries.len() as u64,
                    "Publishing metadata blocks",
                );
            }
            if std::env::var("FSCONVERTER_TEST_ABORT_AFTER_REPLAY_BLOCKS")
                .ok()
                .and_then(|n| n.parse::<usize>().ok())
                == Some(position + 1)
            {
                return Err(io::Error::other(
                    "simulated interruption during metadata replay",
                ));
            }
        }
        disk.sync_all()?;
        if let Some(boot) = boot {
            disk.write_all_at(&boot, 0)?;
            disk.sync_all()?;
        }
        Ok(())
    }

    pub fn retire_after_verification(
        &self,
        disk: &File,
        verify: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        println!("Checking completion before retiring recovery records.");
        verify()?;
        println!("Destination verification passed; retiring recovery locator.");
        disk.write_all_at(&[0; BLOCK], byte_offset(self.geometry.anchor_block)?)?;
        disk.sync_all()
    }

    fn read_index(&self, disk: &File) -> io::Result<Vec<Entry>> {
        let bytes = index_size(self.count)?;
        let mut raw = reserved_vec(bytes)?;
        raw.resize(bytes as usize, 0);
        let mut cursor = Cursor::new(&self.runs);
        for block in raw.chunks_mut(BLOCK) {
            disk.read_exact_at(block, byte_offset(cursor.next()?)?)?;
        }
        if checksum(&raw) != self.index_checksum {
            return Err(invalid("metadata replay index checksum differs"));
        }
        let mut previous = None;
        raw.chunks_exact(ENTRY)
            .map(|chunk| {
                let block = number(&chunk[..8]);
                let run = self.runs.partition_point(|range| range.end <= block);
                if block >= self.geometry.partition_blocks
                    || block == self.geometry.anchor_block
                    || previous.is_some_and(|prior| block <= prior)
                    || self
                        .runs
                        .get(run)
                        .is_some_and(|range| range.contains(&block))
                {
                    return Err(invalid(
                        "metadata replay index has an invalid destination block",
                    ));
                }
                previous = Some(block);
                Ok(Entry {
                    block,
                    checksum: word(&chunk[8..12]),
                })
            })
            .collect()
    }

    fn encode(&self) -> [u8; BLOCK] {
        let mut anchor = [0; BLOCK];
        anchor[..8].copy_from_slice(MAGIC);
        anchor[8..24].copy_from_slice(&self.geometry.partition_id);
        anchor[24..32].copy_from_slice(&self.geometry.partition_blocks.to_le_bytes());
        anchor[32..40].copy_from_slice(&self.geometry.anchor_block.to_le_bytes());
        anchor[40..48].copy_from_slice(&self.count.to_le_bytes());
        anchor[48..52].copy_from_slice(&self.index_checksum.to_le_bytes());
        anchor[52..56].copy_from_slice(&(self.runs.len() as u32).to_le_bytes());
        for (range, record) in self
            .runs
            .iter()
            .zip(anchor[RANGES_OFFSET..].chunks_exact_mut(16))
        {
            record[..8].copy_from_slice(&range.start.to_le_bytes());
            record[8..].copy_from_slice(&range.end.to_le_bytes());
        }
        let check = checksum(&anchor[..BLOCK - 4]);
        anchor[BLOCK - 4..].copy_from_slice(&check.to_le_bytes());
        anchor
    }
}

struct Cursor<'a> {
    runs: &'a [Range<u64>],
    offset: u64,
}

impl<'a> Cursor<'a> {
    fn new(runs: &'a [Range<u64>]) -> Self {
        Self { runs, offset: 0 }
    }

    fn next(&mut self) -> io::Result<u64> {
        let current = self
            .runs
            .first()
            .ok_or_else(|| invalid("metadata replay is truncated"))?;
        let block = current.start + self.offset;
        self.skip(1)?;
        Ok(block)
    }

    fn skip(&mut self, mut count: u64) -> io::Result<()> {
        while count != 0 {
            let run = self
                .runs
                .first()
                .ok_or_else(|| invalid("metadata replay is truncated"))?;
            let step = count.min(run.end - run.start - self.offset);
            self.offset += step;
            count -= step;
            if self.offset == run.end - run.start {
                self.runs = &self.runs[1..];
                self.offset = 0;
            }
        }
        Ok(())
    }
}

fn read_record(
    disk: &File,
    stored: u64,
    entry: &Entry,
    buffer: &mut [u8; BLOCK],
) -> io::Result<()> {
    disk.read_exact_at(buffer, byte_offset(stored)?)?;
    if checksum(buffer) != entry.checksum {
        return Err(invalid(format!(
            "metadata replay checksum differs for block {}",
            entry.block
        )));
    }
    Ok(())
}

fn check_geometry(geometry: Geometry) -> io::Result<()> {
    byte_offset(geometry.partition_blocks)?;
    if geometry.partition_id == [0; 16]
        || geometry.anchor_block == 0
        || geometry.anchor_block >= geometry.partition_blocks
    {
        return Err(invalid("invalid metadata replay geometry"));
    }
    Ok(())
}

fn check_count(geometry: Geometry, count: u64) -> io::Result<()> {
    if count == 0 || count >= geometry.partition_blocks {
        return Err(invalid("invalid metadata replay record count"));
    }
    Ok(())
}

fn index_size(count: u64) -> io::Result<u64> {
    count
        .checked_mul(ENTRY as u64)
        .ok_or_else(|| invalid("metadata index size overflows"))
}

fn reserved_vec(bytes: u64) -> io::Result<Vec<u8>> {
    let bytes = usize::try_from(bytes).map_err(io::Error::other)?;
    let mut vector = Vec::new();
    vector.try_reserve_exact(bytes).map_err(io::Error::other)?;
    Ok(vector)
}

fn byte_offset(block: u64) -> io::Result<u64> {
    block
        .checked_mul(CHUNK)
        .ok_or_else(|| invalid("metadata replay block offset overflows"))
}

fn number(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().unwrap())
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().unwrap())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GEOMETRY: Geometry = Geometry {
        partition_blocks: 64,
        anchor_block: 63,
        partition_id: [0x3c; 16],
    };

    fn fixture() -> (File, File, BitSet, BitSet, BitSet) {
        let disk = tempfile::tempfile().unwrap();
        disk.set_len(64 * CHUNK).unwrap();
        for block in 0..64 {
            disk.write_all_at(&[0x44; BLOCK], block * CHUNK).unwrap();
        }
        let image = tempfile::tempfile().unwrap();
        for block in 0..3 {
            image
                .write_all_at(&[0x90 + block as u8; BLOCK], block * CHUNK)
                .unwrap();
        }
        let mut source = BitSet::new(64);
        source.set_range(18, 2);
        source.set_range(40, 2);
        source.set(51);
        let mut destination = source.clone();
        destination.clear(51);
        let mut payload = BitSet::new(64);
        payload.set(7);
        (disk, image, source, destination, payload)
    }

    fn changes() -> [Change; 3] {
        [
            Change {
                destination_block: 10,
                image_block: 2,
            },
            Change {
                destination_block: 0,
                image_block: 0,
            },
            Change {
                destination_block: 8,
                image_block: 1,
            },
        ]
    }

    fn first_byte(disk: &File, block: u64) -> u8 {
        let mut byte = [0];
        disk.read_exact_at(&mut byte, block * CHUNK).unwrap();
        byte[0]
    }

    #[test]
    fn resumes_after_partial_replay_from_scattered_space() {
        let (disk, image, source, destination, payload) = fixture();
        let ready = prepare(
            &disk,
            GEOMETRY,
            MetadataSource {
                image: &image,
                changes: &changes(),
                source_free: &source,
                destination_free: &destination,
                protected_files: &payload,
            },
        )
        .unwrap();
        assert_eq!(ready.runs, [18..20, 40..42]);
        assert_eq!(first_byte(&disk, 0), 0x44);
        assert_eq!(first_byte(&disk, 8), 0x44);
        disk.write_all_at(&[0x91; 512], 8 * CHUNK).unwrap();
        disk.sync_all().unwrap();
        let ready = open(&disk, GEOMETRY).unwrap().unwrap();
        assert!(ready
            .retire_after_verification(&disk, || Err(invalid("not verified")))
            .is_err());
        assert!(open(&disk, GEOMETRY).unwrap().is_some());
        ready.replay(&disk).unwrap();
        ready.replay(&disk).unwrap();
        assert_eq!(first_byte(&disk, 0), 0x90);
        assert_eq!(first_byte(&disk, 8), 0x91);
        assert_eq!(first_byte(&disk, 10), 0x92);
        assert_eq!(first_byte(&disk, 7), 0x44);
        ready.retire_after_verification(&disk, || Ok(())).unwrap();
        assert!(open(&disk, GEOMETRY).unwrap().is_none());
    }

    #[test]
    fn refuses_a_corrupt_record_before_touching_any_destination() {
        let (disk, image, source, destination, payload) = fixture();
        let ready = prepare(
            &disk,
            GEOMETRY,
            MetadataSource {
                image: &image,
                changes: &changes(),
                source_free: &source,
                destination_free: &destination,
                protected_files: &payload,
            },
        )
        .unwrap();
        disk.write_all_at(&[0x01; 512], 41 * CHUNK).unwrap();
        assert!(ready
            .replay(&disk)
            .unwrap_err()
            .to_string()
            .contains("checksum"));
        assert_eq!(first_byte(&disk, 0), 0x44);
        assert_eq!(first_byte(&disk, 8), 0x44);
        assert_eq!(first_byte(&disk, 10), 0x44);
        disk.write_all_at(&[0x01; 512], 63 * CHUNK + 512).unwrap();
        assert!(open(&disk, GEOMETRY).is_err());
    }

    #[test]
    fn capacity_and_payload_collisions_leave_the_original_bytes_intact() {
        let (disk, image, source, mut destination, payload) = fixture();
        let mut entries = changes();
        entries[1].destination_block = 7;
        assert!(prepare(
            &disk,
            GEOMETRY,
            MetadataSource {
                image: &image,
                changes: &entries,
                source_free: &source,
                destination_free: &destination,
                protected_files: &payload,
            }
        )
        .is_err());
        destination.clear(40);
        assert_eq!(
            prepare(
                &disk,
                GEOMETRY,
                MetadataSource {
                    image: &image,
                    changes: &changes(),
                    source_free: &source,
                    destination_free: &destination,
                    protected_files: &payload,
                }
            )
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::StorageFull
        );
        for block in 0..64 {
            assert_eq!(first_byte(&disk, block), 0x44);
        }
        assert_eq!(checksum(b"123456789"), 0xcbf4_3926);
    }
}
