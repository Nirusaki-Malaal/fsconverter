#![forbid(unsafe_code)]

mod bitmap;
mod converter;
mod ext4;
mod ntfs_format;
mod ntfs_template;

use std::env;
use std::fs::OpenOptions;
use std::io::{self, Seek, SeekFrom};
use std::path::PathBuf;
use std::process;
use std::time::Instant;

use crate::converter::convert_ext4_to_ntfs;
use crate::ext4::Ext4Reader;

fn usage() {
    eprintln!(
        "ext4-to-ntfs: In-place ext4 to NTFS 3.1 converter\n\
         \n\
         USAGE:\n\
           ext4-to-ntfs <ext4_image_or_device> [--label NAME] [--temp-dir DIR] [--commit]\n\
         \n\
         OPTIONS:\n\
           --label NAME     NTFS volume label (defaults to existing ext4 label)\n\
           --temp-dir DIR   Directory for temporary sparse mkfs.ntfs template (default: /tmp)\n\
           --commit         Overwrite the source image or device. Use an unmounted backup copy\n\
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
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        usage();
        process::exit(if args.is_empty() { 1 } else { 0 });
    }

    let mut target_path: Option<PathBuf> = None;
    let mut label = String::new();
    let mut temp_dir = PathBuf::from("/tmp");
    let mut commit = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--commit" => commit = true,
            "--dry-run" => commit = false,
            "--label" => {
                i += 1;
                if i >= args.len() {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "--label requires a value"));
                }
                label = args[i].clone();
            }
            "--temp-dir" => {
                i += 1;
                if i >= args.len() {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "--temp-dir requires a value"));
                }
                temp_dir = PathBuf::from(&args[i]);
            }
            other if other.starts_with('-') => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown option: {other}"),
                ));
            }
            other => {
                if target_path.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "only one target image/device path may be specified",
                    ));
                }
                target_path = Some(PathBuf::from(other));
            }
        }
        i += 1;
    }

    let target_path = target_path
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing target path"))?;
    let dry_run = !commit;

    let t0 = Instant::now();
    let mut file = OpenOptions::new()
        .read(true)
        .write(commit)
        .open(&target_path)?;

    // SeekFrom::End(0) works for BOTH regular image files AND Linux block devices!
    let dev_bytes = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(0))?;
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
            "COMMIT (zero-copy in-place conversion)"
        }
    );
    println!("Target: {} ({})", target_path.display(), format_mib(dev_bytes));

    println!("[1/3] Scanning ext4 filesystem (read-only)...");
    let scan = {
        let reader = Ext4Reader::open(&file, dev_bytes)?;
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

    let free_ext4_clusters = scan.ext4_free_map.count_ones();
    let data_clusters = scan.data_map.count_ones();
    println!(
        "      Found {} nodes, user data = {}, ext4 free = {} (skipped special={})",
        scan.nodes.len(),
        format_mib(data_clusters * 4096),
        format_mib(free_ext4_clusters * 4096),
        scan.skipped_special
    );

    let part_start_sector = detect_part_start_sector(&target_path);
    println!("[2/3] Synthesizing NTFS 3.1 metadata in free ext4 space (part_start={part_start_sector}s)...");
    let report = convert_ext4_to_ntfs(&file, scan, &label, part_start_sector, &temp_dir, dry_run)?;

    let elapsed = t0.elapsed();
    println!("[3/3] Done in {:.2}s!", elapsed.as_secs_f64());
    println!("------------------------------------------------------------");
    println!("  Committed to disk:       {}", report.committed);
    println!("  Directories converted:   {}", report.dirs_converted);
    println!("  Regular files converted: {}", report.files_converted);
    println!("  Hard links preserved:    {}", report.hardlinks_preserved);
    println!("  Sparse files:            {}", report.sparse_files);
    println!("  Fragmented ($ATTR_LIST): {}", report.fragmented_attrlist_files);
    println!("  Symlinks skipped:        {}", report.symlinks_skipped);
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
    if !report.renames.is_empty() {
        println!("  Sanitized filenames ({}):", report.renames.len());
        for (old, new) in report.renames.iter().take(20) {
            println!("    '{old}' -> '{new}'");
        }
        if report.renames.len() > 20 {
            println!("    ... and {} more", report.renames.len() - 20);
        }
    }
    println!("------------------------------------------------------------");
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("ERROR: {e}");
        process::exit(1);
    }
}
