use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use crate::adapters::{ext4, Filesystem};
use crate::image::bitmap::BitSet;
use crate::image::checks::read_label;
use crate::image::io::{capture, run_tool};

use super::invalid;
use super::mount::DeviceMount;

fn check_native_recovery_name(root: &Path) -> io::Result<()> {
    match root.join("ext2_saved").symlink_metadata() {
        Ok(_) => Err(invalid(
            "the source root already contains ext2_saved, reserved by btrfs-convert",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(super) fn run_native_conversion(target: &Path, label: &str) -> io::Result<()> {
    let mut convert = Command::new("btrfs-convert");
    convert.args(["--no-progress", "--no-inline"]);
    if !crate::engine::verification::btrfs_data_checksums_enabled() {
        convert.arg("--no-datasum");
    }
    if !label.is_empty() {
        convert.arg("--label").arg(label);
    }
    run_tool(convert.arg(target))
}

fn check_symlinks(root: &Path) -> io::Result<()> {
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let metadata = entry.path().symlink_metadata()?;
            if metadata.is_dir() {
                directories.push(entry.path());
            } else if metadata.is_symlink() && (metadata.size() >= 60 || metadata.blocks() != 0) {
                return Err(invalid(format!(
                    "the source symlink {:?} would require moving stored data",
                    entry.file_name()
                )));
            }
        }
    }
    Ok(())
}

fn verify_native_conversion(original: &Path, converted: &Path, label: &str) -> io::Result<()> {
    super::protection::clear_write_protection(converted)?;
    finish_native_conversion(converted, label)?;
    super::reservations::transfer(original, Some(converted))?;
    super::tree_metadata::restore(original, converted, |path, output, input| {
        super::tree_metadata::restore_posix(path, output, input)?;
        super::tree_metadata::restore_posix_times(path, output, input)
    })?;
    verify_tree(original, converted)?;
    super::protection::preserve(original, converted)
}

pub(super) fn finish_native_conversion(converted: &Path, label: &str) -> io::Result<()> {
    // The original filesystem remains available until the verified snapshot is merged.
    // Remove the tool-created rollback subvolume so the result can convert back
    // using its current files, including edits made after conversion.
    run_tool(
        Command::new("btrfs")
            .args(["subvolume", "delete"])
            .arg(converted.join("ext2_saved")),
    )?;
    run_tool(
        Command::new("btrfs")
            .args(["filesystem", "label"])
            .arg(converted)
            .arg(label),
    )
}

/// Convert and verify a bounded, writable snapshot. The source block device
/// must remain unchanged and the caller owns both mappings for the full call.
pub fn stage_ext4_partition(source: &Path, snapshot: &Path) -> io::Result<()> {
    let readonly = capture(Command::new("blockdev").arg("--getro").arg(source))?;
    if readonly.stdout != b"1\n" {
        return Err(invalid(
            "direct conversion requires a read-only source mapping",
        ));
    }
    let label = read_label(source)?;
    Filesystem::Btrfs.validate_label(&label)?;
    ext4::check(source)?;
    let mut file = File::open(source)?;
    let size = file.seek(SeekFrom::End(0))?;
    let scan = ext4::open(&file, size)?.scan()?;
    check_payload_locations(&scan.data_map)?;
    let mut original = DeviceMount::open(source, Filesystem::Ext4, false)?;
    super::protection::check_ext4_flags(original.path())?;
    check_native_recovery_name(original.path())?;
    check_symlinks(original.path())?;
    run_native_conversion(snapshot, &label)?;
    let mut converted = DeviceMount::open(snapshot, Filesystem::Btrfs, true)?;
    verify_native_conversion(original.path(), converted.path(), &label)?;
    super::block_locations::verify(original.path(), converted.path(), snapshot)?;
    converted.close()?;
    original.close()?;
    Filesystem::Btrfs.check_output_label(snapshot, &label)?;
    Filesystem::Btrfs.check(snapshot)
}

pub(crate) fn check_payload_locations(payload: &BitSet) -> io::Result<()> {
    const BLOCK: u64 = crate::filesystems::ext4::BLOCK_SIZE;
    for (start, size) in [(0, 1 << 20), (64 << 20, 64 << 10), (256 << 30, 64 << 10)] {
        if (start / BLOCK..(start + size) / BLOCK).any(|block| payload.get(block)) {
            return Err(invalid(format!(
                "ext4 file data overlaps a reserved Btrfs area at byte {start} and would require copying"
            )));
        }
    }
    Ok(())
}

fn trailing_slash(path: &Path) -> OsString {
    let mut str = path.as_os_str().to_os_string();
    str.push("/");
    str
}

fn verify_tree(source: &Path, destination: &Path) -> io::Result<()> {
    verify(
        source,
        destination,
        &["-aHAXS", "--atimes", "--modify-window=-1"],
    )
}

pub(super) fn verify_file_tree(source: &Path, destination: &Path) -> io::Result<()> {
    verify(source, destination, &["-rlH"])
}

pub(super) fn verify_file_tree_with_store(
    source: &Path,
    destination: &Path,
    store: Option<&str>,
) -> io::Result<()> {
    verify_with_store(source, destination, &["-rlH"], store)
}
fn verify(source: &Path, destination: &Path, options: &[&str]) -> io::Result<()> {
    verify_with_store(source, destination, options, None)
}
fn verify_with_store(
    source: &Path,
    destination: &Path,
    options: &[&str],
    store: Option<&str>,
) -> io::Result<()> {
    let mut command = Command::new("rsync");
    if let Some(store) = store {
        let mut escaped = String::new();
        for ch in store.chars() {
            if matches!(ch, '\\' | '*' | '?' | '[') {
                escaped.push('\\');
            }
            escaped.push(ch);
        }
        command.arg(format!("--exclude=/{escaped}/***"));
    }
    if crate::engine::verification::content_enabled() {
        command.arg("--checksum");
    } else {
        command.arg("--size-only");
    }
    let result = capture(
        command
            .args(options)
            .args([
                "--numeric-ids",
                "--open-noatime",
                "--dry-run",
                "--delete",
                "--itemize-changes",
                "--",
            ])
            .arg(trailing_slash(source))
            .arg(trailing_slash(destination)),
    )?;
    if !result.stdout.is_empty() {
        let differences = String::from_utf8_lossy(&result.stdout);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "staged filesystem differs from source: {}",
                differences.lines().take(8).collect::<Vec<_>>().join(", ")
            ),
        ));
    }
    Ok(())
}
