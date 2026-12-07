#![forbid(unsafe_code)]

mod converter;
mod forward_image;
mod ntfs_format;
mod ntfs_template;
mod windows_names;

use std::env;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process;
use std::time::Instant;

use crate::converter::{convert_ext4_to_ntfs, ConversionReport};
use ext4_to_ntfs::timestamp_manifest::{self, TimestampManifest};
use ext4_to_ntfs::{bitmap, ext4};

use crate::ext4::{Ext4Reader, FsNodeKind};

enum ConversionMode {
    DryRun,
    Commit {
        allow_skipped: bool,
        allow_lossy_metadata: bool,
        verify_data: bool,
    },
}

fn usage() {
    eprintln!(
        "ext4-to-ntfs: ext4 to NTFS 3.1 image converter\n\
         \n\
         USAGE:\n\
           ext4-to-ntfs <ext4_image_or_device> [--label NAME] [--temp-dir DIR] [--commit]\n\
         \n\
         OPTIONS:\n\
           --label NAME     NTFS volume label (defaults to existing ext4 label)\n\
           --temp-dir DIR   Directory for temporary sparse mkfs.ntfs template (default: /tmp)\n\
           --commit         Validate a staged copy and replace an offline regular image file\n\
           --verify-data    Compare file contents before replacing the original image\n\
           --allow-skipped  Permit committing when symlinks or special files would be omitted\n\
           --allow-lossy-metadata  Permit discarding preallocation, extended attributes, and non-default POSIX metadata\n\
                            (Without --commit, the source is opened read-only.)\n"
    );
}

fn detect_part_start_sector(target_path: &PathBuf) -> u64 {
    if let Ok(canon) = std::fs::canonicalize(target_path) {
        if let Some(name) = canon.file_name().and_then(|s| s.to_str()) {
            let sysfs = format!("/sys/class/block/{name}/start");
            if let Ok(txt) = std::fs::read_to_string(&sysfs) {
                if let Ok(v) = txt.trim().parse::<u64>() {
                    return v;
                }
            }
        }
    }
    0
}

fn format_mib(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1).peekable();
    if args.peek().is_none() {
        usage();
        process::exit(1);
    }

    let mut target_path: Option<PathBuf> = None;
    let mut label = String::new();
    let mut temp_dir = PathBuf::from("/tmp");
    let mut commit = false;
    let mut allow_skipped = false;
    let mut allow_lossy_metadata = false;
    let mut verify_data = false;
    let mut manifest_path = None;

    let mut parse_flags = true;
    while let Some(arg) = args.next() {
        match (parse_flags, arg.to_str()) {
            (true, Some("-h" | "--help")) => {
                usage();
                return Ok(());
            }
            (true, Some("--")) => parse_flags = false,
            (true, Some("--commit")) => commit = true,
            (true, Some("--allow-skipped")) => allow_skipped = true,
            (true, Some("--allow-lossy-metadata")) => allow_lossy_metadata = true,
            (true, Some("--verify-data")) => verify_data = true,
            (true, Some("--dry-run")) => commit = false,
            (true, Some("--source-timestamps")) if manifest_path.is_none() => {
                manifest_path = Some(PathBuf::from(args.next().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "missing source timestamp manifest path",
                    )
                })?));
            }
            (true, Some("--label")) => {
                label = args
                    .next()
                    .and_then(|value| value.into_string().ok())
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--label requires a UTF-8 value",
                        )
                    })?;
            }
            (true, Some("--temp-dir")) => {
                temp_dir = PathBuf::from(args.next().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "--temp-dir requires a value")
                })?);
            }
            (true, _) if arg.as_bytes().starts_with(b"-") => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown option: {arg:?}"),
                ));
            }
            _ if target_path.is_none() => target_path = Some(PathBuf::from(arg)),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "only one target image/device path may be specified",
                ));
            }
        }
    }

    let target_path = target_path
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing target path"))?;
    if verify_data && !commit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--verify-data requires --commit",
        ));
    }
    if manifest_path.is_some() && (!commit || !verify_data) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source timestamps require --commit and --verify-data",
        ));
    }
    let timestamps = manifest_path
        .as_deref()
        .map(timestamp_manifest::read)
        .transpose()?;
    let t0 = Instant::now();
    let report = if commit {
        forward_image::commit(&target_path, timestamps.as_ref(), |file, size| {
            convert_image(
                file,
                size,
                &target_path,
                &label,
                &temp_dir,
                ConversionMode::Commit {
                    allow_skipped,
                    allow_lossy_metadata,
                    verify_data,
                },
                timestamps.as_ref(),
            )
        })?
    } else {
        let mut file = File::open(&target_path)?;
        let dev_bytes = file.seek(SeekFrom::End(0))?;
        convert_image(
            &file,
            dev_bytes,
            &target_path,
            &label,
            &temp_dir,
            ConversionMode::DryRun,
            None,
        )?
    };
    print_report(report, t0);
    Ok(())
}

fn convert_image(
    file: &File,
    dev_bytes: u64,
    target_path: &PathBuf,
    label: &str,
    temp_dir: &std::path::Path,
    mode: ConversionMode,
    timestamps: Option<&TimestampManifest>,
) -> io::Result<ConversionReport> {
    let dry_run = matches!(mode, ConversionMode::DryRun);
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
        let reader = Ext4Reader::open(file, dev_bytes)?;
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

    if let ConversionMode::Commit {
        allow_skipped: false,
        ..
    } = mode
    {
        let symlinks = scan
            .nodes
            .values()
            .filter(|node| matches!(node.kind, FsNodeKind::Symlink))
            .count();
        if symlinks > 0 || scan.skipped_special > 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "conversion would omit {symlinks} symlinks and {} special files. Pass --allow-skipped to permit this",
                    scan.skipped_special
                ),
            ));
        }
    }
    let mut losses = Vec::new();
    if let Some(features) =
        ext4_to_ntfs::filesystem_checks::ext4_quota_features(scan.superblock.feature_ro_compat)
    {
        losses.push(format!("{features} cannot be retained"));
    }
    if scan.metadata_loss > 0 {
        losses.push(format!(
            "{} inodes have extended attributes or non-default POSIX ownership, modes, or inode protection flags",
            scan.metadata_loss
        ));
    }
    if scan.preallocated_files > 0 {
        losses.push(format!(
            "{} files have preallocated ranges",
            scan.preallocated_files
        ));
    }
    if scan.verity_files > 0 {
        losses.push(format!(
            "{} files have fs-verity integrity protection",
            scan.verity_files
        ));
    }
    if !losses.is_empty() {
        let message = losses.join(". ");
        if matches!(
            mode,
            ConversionMode::Commit {
                allow_lossy_metadata: false,
                ..
            }
        ) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{message}. Pass --allow-lossy-metadata to permit conversion"),
            ));
        }
        eprintln!("WARNING: {message}. NTFS output will omit those metadata");
    }

    let free_ext4_clusters = scan.ext4_free_map.count_ones();
    let data_clusters = scan.data_map.count_ones();
    println!(
        "      Found {} nodes, user data = {}, ext4 free = {} (skipped special={})",
        scan.nodes.len(),
        format_mib(data_clusters * 4096),
        format_mib(free_ext4_clusters * 4096),
        scan.skipped_special
    );

    let part_start_sector = if file.metadata()?.is_file() {
        0
    } else {
        detect_part_start_sector(target_path)
    };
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
        label,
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

fn main() {
    if let Err(e) = run() {
        eprintln!("ERROR: {e}");
        process::exit(1);
    }
}
