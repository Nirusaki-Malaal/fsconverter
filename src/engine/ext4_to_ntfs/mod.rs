//! Shared NTFS writing engine used by the ext4 CLI and the Btrfs export.

mod format;
mod staging;
mod template;
mod writer;

use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::path::Path;
use std::time::Instant;

use self::writer::convert_ext4_to_ntfs;
use crate::adapters::{ext4 as ext4_adapter, ntfs, Filesystem};
use crate::filesystems::ext4::FsNodeKind;
use crate::image::block::open_preview;
use crate::image::checks::ext4_quota_features;
use crate::metadata::OmittedEntries;

use crate::filesystems::ntfs::timestamp_manifest::TimestampManifest;

use self::writer::ConversionReport;

pub const DEFAULT_TEMP_DIR: &str = "/tmp";

pub enum ConversionMode {
    DryRun,
    Preflight {
        allow_skipped: bool,
        allow_lossy_metadata: bool,
    },
    Commit {
        allow_skipped: bool,
        allow_lossy_metadata: bool,
        verify_data: bool,
    },
}

pub fn convert(
    target: &Path,
    label: &str,
    temp_dir: &Path,
    mode: ConversionMode,
    timestamps: Option<&TimestampManifest>,
) -> io::Result<()> {
    let started = Instant::now();
    let report = match mode {
        ConversionMode::Commit { .. } => staging::commit(target, timestamps, |file, size| {
            convert_image(file, size, 0, target, label, temp_dir, mode, timestamps)
        }),
        ConversionMode::DryRun | ConversionMode::Preflight { .. } => {
            let (mut file, start_sector) = open_preview(target)?;
            let size = file.seek(SeekFrom::End(0))?;
            convert_image(
                &file,
                size,
                start_sector,
                target,
                label,
                temp_dir,
                mode,
                None,
            )
        }
    }?;
    print_report(report, started);
    Ok(())
}

/// Convert the bounded snapshot and compare its data with the read-only origin.
pub(crate) fn stage_partition(source: &Path, snapshot: &Path, start_sector: u64) -> io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::process::Command;

    let mut original = File::open(source)?;
    let mut staged = OpenOptions::new().read(true).write(true).open(snapshot)?;
    let source_meta = original.metadata()?;
    let staged_meta = staged.metadata()?;
    if !source_meta.file_type().is_block_device()
        || !staged_meta.file_type().is_block_device()
        || source_meta.rdev() == staged_meta.rdev()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected distinct source and snapshot devices",
        ));
    }
    let readonly = crate::image::io::capture(Command::new("blockdev").arg("--getro").arg(source))?;
    if readonly.stdout != b"1\n" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a read-only source mapping",
        ));
    }
    let size = original.seek(SeekFrom::End(0))?;
    if staged.seek(SeekFrom::End(0))? != size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source and snapshot sizes differ",
        ));
    }
    let reader = ext4_adapter::open(&original, size)?;
    let result = convert_partition_snapshot(&staged, size, start_sector, snapshot, "", None)?;
    ntfs::check(snapshot)?;
    staging::verify_ntfs(&reader, snapshot, &result.verification, None)
}

fn convert_partition_snapshot(
    staged: &File,
    size: u64,
    start_sector: u64,
    snapshot: &Path,
    label: &str,
    timestamps: Option<&TimestampManifest>,
) -> io::Result<ConversionReport> {
    let result = convert_image(
        staged,
        size,
        start_sector,
        snapshot,
        label,
        Path::new("/dev/shm"),
        ConversionMode::Commit {
            allow_skipped: false,
            allow_lossy_metadata: false,
            verify_data: true,
        },
        timestamps,
    )?;
    if result.rename_count != 0 {
        let example = result
            .renames
            .first()
            .map_or_else(String::new, |(old, new)| {
                format!(" including {old:?} to {new:?}")
            });
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "direct NTFS conversion would rename {} entries{example}. Rename them in the source first",
                result.rename_count
            ),
        ));
    }
    Ok(result)
}

/// Convert the intermediate ext4 tree that was built inside the snapshot.
pub(crate) fn stage_btrfs_export(
    snapshot: &Path,
    size: u64,
    start_sector: u64,
    label: &str,
    timestamps: &TimestampManifest,
) -> io::Result<()> {
    ext4_adapter::check(snapshot)?;
    let staged = File::options().read(true).write(true).open(snapshot)?;
    convert_partition_snapshot(
        &staged,
        size,
        start_sector,
        snapshot,
        label,
        Some(timestamps),
    )?;
    ntfs::check(snapshot)
}

fn format_mib(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn convert_image(
    file: &File,
    dev_bytes: u64,
    part_start_sector: u64,
    target_path: &Path,
    label: &str,
    temp_dir: &Path,
    mode: ConversionMode,
    timestamps: Option<&TimestampManifest>,
) -> io::Result<ConversionReport> {
    let dry_run = !matches!(mode, ConversionMode::Commit { .. });
    if dev_bytes < 4 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("target too small ({dev_bytes} bytes); minimum 4 MiB"),
        ));
    }

    if dev_bytes % 512 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target size must be a multiple of the 512-byte NTFS sector size",
        ));
    }

    println!(
        "Mode:   {}",
        if dry_run {
            "DRY-RUN (read-only simulation; pass --commit to write)"
        } else {
            "COMMIT (staged image replacement)"
        }
    );
    println!(
        "Target: {} ({})",
        target_path.display(),
        format_mib(dev_bytes)
    );

    println!("[1/3] Scanning ext4 filesystem (read-only)...");
    let mut scan = {
        let reader = ext4_adapter::open(file, dev_bytes)?;
        println!(
            "      ext4 label='{}', blocks={} ({} B/blk), groups={}, inodes={}",
            reader.sb.volume_label,
            reader.sb.blocks_count,
            reader.sb.block_size,
            reader.sb.num_groups,
            reader.sb.inodes_count
        );
        reader.scan()?
    };

    if let Some(timestamps) = timestamps {
        let mut count = 0;
        for (&inode, node) in &mut scan.nodes {
            if matches!(node.kind, FsNodeKind::Symlink) {
                continue;
            }
            let time = timestamps.get(&inode).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("missing source timestamps for inode {inode}"),
                )
            })?;
            if ![time.created, time.modified, time.accessed, time.changed]
                .into_iter()
                .all(|value| Filesystem::Ntfs.accepts_timestamp(value))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("source timestamp outside the NTFS range for inode {inode}"),
                ));
            }
            count += 1;
            node.crtime = time.created;
            node.mtime = time.modified;
            node.atime = time.accessed;
            node.ctime = time.changed;
        }
        if count != timestamps.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "source timestamp manifest contains entries absent from the staged image",
            ));
        }
    }

    let (allow_skipped, allow_lossy_metadata) = match mode {
        ConversionMode::DryRun => (true, true),
        ConversionMode::Commit {
            allow_skipped,
            allow_lossy_metadata,
            ..
        }
        | ConversionMode::Preflight {
            allow_skipped,
            allow_lossy_metadata,
        } => (allow_skipped, allow_lossy_metadata),
    };
    let mut plan = ntfs::ExportPlan::default();
    plan.omitted = OmittedEntries {
        symlinks: scan
            .nodes
            .values()
            .filter(|node| matches!(node.kind, FsNodeKind::Symlink))
            .count(),
        special: scan.skipped_special,
    };
    plan.check_omissions(allow_skipped, io::ErrorKind::Unsupported)?;
    plan.volume_features = ext4_quota_features(scan.superblock.feature_ro_compat);
    plan.preallocated_files = scan.preallocated_files;
    plan.verity_files = scan.verity_files;
    for entry in ext4_adapter::posix_entries(&scan)? {
        plan.record_posix(entry);
    }
    plan.check_metadata(allow_lossy_metadata, io::ErrorKind::Unsupported)?;
    let label = ntfs::export_label(label, &scan.superblock.volume_label).to_owned();
    Filesystem::Ntfs.validate_label(&label)?;

    let free_ext4_clusters = scan.ext4_free_map.count_ones();
    let data_clusters = scan.data_map.count_ones();
    println!(
        "      Found {} nodes, user data = {}, ext4 free = {} (skipped special={})",
        scan.nodes.len(),
        format_mib(data_clusters * 4096),
        format_mib(free_ext4_clusters * 4096),
        scan.skipped_special
    );

    println!("[2/3] Synthesizing NTFS 3.1 metadata in free ext4 space (part_start={part_start_sector}s)...");
    let verify = matches!(
        mode,
        ConversionMode::Commit {
            verify_data: true,
            ..
        }
    );
    convert_ext4_to_ntfs(
        file,
        scan,
        &label,
        part_start_sector,
        temp_dir,
        dry_run,
        verify,
    )
}

fn print_report(report: ConversionReport, started: Instant) {
    let elapsed = started.elapsed();
    println!("[3/3] Done in {:.2}s!", elapsed.as_secs_f64());
    println!("------------------------------------------------------------");
    println!("  Committed to disk:       {}", report.committed);
    println!("  Directories converted:   {}", report.dirs_converted);
    println!("  Regular files converted: {}", report.files_converted);
    println!("  Hard links preserved:    {}", report.hardlinks_preserved);
    println!("  Sparse files:            {}", report.sparse_files);
    println!(
        "  Fragmented ($ATTR_LIST): {}",
        report.fragmented_attrlist_files
    );
    println!("  Symlinks skipped:        {}", report.symlinks_skipped);
    println!(
        "  Special files skipped:   {}",
        report.special_files_skipped
    );
    println!("  Colliding clusters moved:{}", report.evacuated_clusters);
    println!("  Total MFT records:       {}", report.total_mft_records);
    println!(
        "  User data on NTFS:       {}",
        format_mib(report.user_data_clusters * 4096)
    );
    println!(
        "  Pre-commit writes:       {} ({} metadata clusters)",
        format_mib(report.pre_commit_bytes_written),
        report.ntfs_meta_clusters
    );
    println!(
        "  NTFS free after convert: {} / {}",
        format_mib(report.free_clusters_after * 4096),
        format_mib(report.total_clusters * 4096)
    );
    if report.windows_long_paths > 0 {
        eprintln!(
            "WARNING: {} paths need long-path support in Windows applications",
            report.windows_long_paths
        );
    }
    if report.rename_count > 0 {
        println!("  Sanitized filenames ({}):", report.rename_count);
        for (old, new) in &report.renames {
            println!("    {old:?} -> {new:?}");
        }
        let omitted = report.rename_count - report.renames.len();
        if omitted > 0 {
            println!("    ... and {omitted} more");
        }
    }
    println!("------------------------------------------------------------");
}
