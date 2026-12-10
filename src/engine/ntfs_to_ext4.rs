//! Stage ext4 metadata while preserving the NTFS file data already on disk.

use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::adapters::{ext4, ntfs, Filesystem};
use crate::engine::btrfs::mount::DeviceMount;
use crate::filesystems::ext4::BLOCK_SIZE;
use crate::image::checks::{ntfs_volume_bytes, probe_ntfs_shutdown, read_label, NTFS_SECTOR};
use crate::image::file_blocks::SourceBlocks;

pub(crate) fn stage(
    source: &Path,
    snapshot: &Path,
    mapping: Option<&ntfs::permissions::Mapping>,
    final_ext4: bool,
) -> io::Result<SourceBlocks> {
    stage_with_streams(source, snapshot, mapping, final_ext4).map(|(blocks, _)| blocks)
}

pub(crate) fn stage_with_streams(
    source: &Path,
    snapshot: &Path,
    mapping: Option<&ntfs::permissions::Mapping>,
    final_ext4: bool,
) -> io::Result<(SourceBlocks, ntfs::streams::Plan)> {
    let mut target = File::options().read(true).write(true).open(snapshot)?;
    let source_size = target.seek(SeekFrom::End(0))?;
    let size = source_size;
    probe_ntfs_shutdown(snapshot)?;
    let label = if final_ext4 {
        read_label(source)?
    } else {
        String::new()
    };
    Filesystem::Ext4.validate_label(&label)?;
    let import = ntfs::open_checked_import(source, Filesystem::Ext4, mapping)?;
    let root = import.mount.path();
    // The read-only mount claims its device. Read the same unchanged NTFS
    // blocks through the distinct snapshot mapping before writing to it.
    let mut blocks = ntfs::block_locations::read_tree_blocks_inner(
        snapshot,
        root,
        crate::engine::mixed::enabled(),
    )?;
    let mut streams = ntfs::streams::Plan::read(snapshot, root, &mut blocks)?;
    let free = ntfs::block_locations::read_free_clusters(snapshot)?;
    if free.len() != blocks.payload.len()
        || (0..free.len()).any(|block| free.get(block) && blocks.payload.get(block))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NTFS allocation bitmap marks a file block as free",
        ));
    }
    if blocks.payload.len() != source_size / BLOCK_SIZE
        || size > source_size
        || size % BLOCK_SIZE != 0
        || (size / BLOCK_SIZE..blocks.payload.len()).any(|block| blocks.payload.get(block))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NTFS source and staged ext4 sizes differ",
        ));
    }
    check_ntfs_snapshot(source, snapshot, &target, &blocks)?;
    let original_payload = blocks.payload.clone();
    ntfs::resident::materialize(root, &target, &mut blocks, &free, size)?;
    streams.materialize(&target, &mut blocks, &free, size)?;
    let scratch = tempfile::Builder::new()
        .prefix("fsconverter-ext4-metadata-")
        .tempdir()?;
    let template_path = scratch.path().join("ext4");
    ext4::extent_writer::build_with_streams(
        root,
        &blocks,
        &template_path,
        size,
        &label,
        mapping.is_some() && final_ext4,
        final_ext4,
        &streams,
    )?;
    let template = File::open(&template_path)?;
    let scan = ext4::open(&template, size)?.scan()?;
    let mut boot = [0; NTFS_SECTOR as usize];
    File::open(source)?.read_exact_at(&mut boot, 0)?;
    let old_alternate = ntfs_volume_bytes(&boot)? - NTFS_SECTOR;
    if blocks.payload.get(old_alternate / BLOCK_SIZE) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NTFS alternate boot overlaps file data",
        ));
    }
    if old_alternate < size {
        target.write_all_at(&[0; NTFS_SECTOR as usize], old_alternate)?;
    }
    ext4::extent_writer::stage_metadata(&template, &target, &scan.ext4_free_map, &blocks.payload)?;
    target.sync_all()?;
    ext4::check(snapshot)?;
    if mapping.is_some() && final_ext4 {
        let mut converted = DeviceMount::open(snapshot, Filesystem::Ext4, true)?;
        ntfs::permissions::restore_tree(root, converted.path())?;
        converted.close()?;
    }
    if streams.store.is_some() {
        let mut converted = DeviceMount::open(snapshot, Filesystem::Ext4, true)?;
        streams.tag(converted.path())?;
        streams.verify(&target, converted.path())?;
        converted.close()?;
    }
    ntfs::linux_metadata::restore_and_verify_with_store(root, &target, snapshot, streams.store.as_deref())?;
    Filesystem::Ext4.check_output_label(snapshot, &label)?;
    ext4::check(snapshot)?;
    // Newly allocated rewritten blocks belong to the staged filesystem. Only
    // original nonresident payload must remain untouched by snapshot writes.
    blocks.payload = original_payload;
    Ok((blocks, streams))
}

fn check_ntfs_snapshot(
    source: &Path,
    snapshot: &Path,
    target: &File,
    blocks: &SourceBlocks,
) -> io::Result<()> {
    let mut boot = [0; NTFS_SECTOR as usize];
    File::open(source)?.read_exact_at(&mut boot, 0)?;
    let backup = blocks.payload.len() * BLOCK_SIZE - NTFS_SECTOR;
    if blocks.payload.get(backup / BLOCK_SIZE) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NTFS backup boot sector overlaps file data",
        ));
    }
    // The partition preflight already validates the original alternate.
    // ntfsfix expects it at the end of the bounded device it is given.
    let mut existing = [0; NTFS_SECTOR as usize];
    target.read_exact_at(&mut existing, backup)?;
    if existing == boot {
        return Filesystem::Ntfs.check(snapshot);
    }
    target.write_all_at(&boot, backup)?;
    target.sync_all()?;
    Filesystem::Ntfs.check(snapshot)?;
    target.write_all_at(&[0; NTFS_SECTOR as usize], backup)
}
