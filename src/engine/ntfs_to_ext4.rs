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
use crate::image::metadata_replay::Change;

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
    let (mut blocks, mut streams) = ntfs::scan_data_and_streams(snapshot, root)?;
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
        &mut blocks,
        &template_path,
        size,
        &label,
        mapping.is_some() && final_ext4,
        final_ext4,
        &streams,
        None,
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
    ntfs::linux_metadata::restore_and_verify_with_store(
        root,
        &target,
        snapshot,
        streams.store.as_deref(),
    )?;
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

pub(crate) use crate::image::staged_metadata::StagedTemplate;

/// Build the metadata image for a free-block (redo) conversion. Unlike the
/// snapshot path this never writes to the source; callers stage the returned
/// change list through `metadata_replay`.
pub(crate) fn build_template(
    mount_source: &Path,
    read_source: &Path,
    final_ext4: bool,
) -> io::Result<StagedTemplate> {
    probe_ntfs_shutdown(mount_source)?;
    let label = read_label(mount_source)?;
    Filesystem::Ext4.validate_label(&label)?;
    // The read-only mount claims its device, so metadata is read through a
    // separate linear view of the same partition.
    let import = ntfs::open_checked_import(mount_source, Filesystem::Ext4, None)?;
    let root = import.mount.path();
    let (mut blocks, mut streams) = ntfs::scan_data_and_streams(read_source, root)?;
    let source_free = ntfs::block_locations::read_free_clusters(read_source)?;
    if streams.store.is_some() || !streams.streams.is_empty() {
        drop(import);
        return crate::image::metadata_capture::stage(
            mount_source,
            read_source,
            Filesystem::Ntfs,
            Filesystem::Ext4,
            blocks.payload.len() * BLOCK_SIZE,
            |source, snapshot| {
                stage(source, snapshot, None, final_ext4).map(|blocks| blocks.payload)
            },
        );
    }
    if blocks.payload.len() == 0 || source_free.len() != blocks.payload.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NTFS free map and file payload disagree",
        ));
    }
    if (0..source_free.len()).any(|block| source_free.get(block) && blocks.payload.get(block)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NTFS allocation bitmap marks a file block as free",
        ));
    }
    let size = blocks.payload.len() * BLOCK_SIZE;
    let scratch = tempfile::Builder::new()
        .prefix("fsconverter-freeblock-")
        .tempdir()?;
    // Resident values cannot stay in the MFT. Materialize them into a scratch
    // file so the template can carry their new bytes; those blocks become part
    // of the change list instead of being protected source payload.
    let original_payload = blocks.payload.clone();
    let materialized = scratch.path().join("resident");
    let resident_file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&materialized)?;
    resident_file.set_len(size)?;
    ntfs::resident::materialize(root, &resident_file, &mut blocks, &source_free, size)?;
    streams.materialize(&resident_file, &mut blocks, &source_free, size)?;
    let path = scratch.path().join("ext4");
    // Ext4's metadata occupies fixed blocks. Any file payload that lands there
    // is copied into common free space and its extent map is rewritten so the
    // original data is not overwritten by the new filesystem.
    let reader = File::open(read_source)?;
    let mut reloc = ext4::extent_writer::Relocator::new(&reader, &source_free)
        .with_materialized(&resident_file);
    ext4::extent_writer::build_with_streams(
        root,
        &mut blocks,
        &path,
        size,
        &label,
        false,
        final_ext4,
        &streams,
        if crate::engine::mixed::enabled() {
            Some(&mut reloc)
        } else {
            None
        },
    )?;
    if reloc.relocations.runs != 0 {
        println!(
            "Relocated {} bytes in {} runs out of ext4 metadata positions.",
            reloc.relocations.bytes, reloc.relocations.runs
        );
    }
    // Relocated source blocks no longer hold file data, so the redo log may
    // overwrite them with ext4 metadata.
    let mut protected = original_payload;
    for range in reloc.relocations.moved_from.set_ranges() {
        protected.clear_range(range.start, range.end - range.start);
    }
    let template = File::options().read(true).write(true).open(&path)?;
    let mut buffer = vec![0; BLOCK_SIZE as usize];
    for block in 0..blocks.payload.len() {
        if !blocks.payload.get(block)
            || protected.get(block)
            || reloc.relocations.moved_to.get(block)
        {
            continue;
        }
        // Newly materialized file data: copy it into the template so replay can
        // publish it like any other changed block.
        resident_file.read_exact_at(&mut buffer, block * BLOCK_SIZE)?;
        template.write_all_at(&buffer, block * BLOCK_SIZE)?;
    }
    // Preserve timestamps and DOS attributes, and verify sizes and directory
    // entries. Content comparison is impossible here because payload blocks are
    // holes in the sparse template; the extents are checked structurally and by
    // the loop test, and the destination check runs after replay.
    crate::engine::verification::with_content_verification(false, || {
        ntfs::linux_metadata::restore_and_verify_with_store(root, &template, &path, None)
    })?;
    template.sync_all()?;
    let scan = ext4::open(&template, size)?.scan()?;
    let destination_free = scan.ext4_free_map;
    let total = blocks.payload.len();
    let mut changes = Vec::new();
    for block in 0..total {
        // Matches extent_writer::stage_metadata for ordinary payload, but a
        // materialized resident block is a destination change even though the
        // running payload map now marks it as file data.
        if block == 0 || (!destination_free.get(block) && !protected.get(block)) {
            changes.push(Change {
                destination_block: block,
                image_block: block,
            });
        }
    }
    Ok(StagedTemplate {
        _scratch: scratch,
        path,
        size,
        payload: blocks.payload,
        protected,
        source_free,
        destination_free,
        changes,
    })
}
