//! Populate an ext4 metadata template using source block addresses.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::filesystems::ext4::{ExtentRun, FsNodeKind, BLOCK_SIZE};
use crate::image::bitmap::BitSet;
use crate::image::file_blocks::{FileBlocks, SourceBlocks};
use crate::image::io::{capture, run_tool};

const ROOT_INODE: u32 = 2;
const MAX_EXTENT: u64 = 32768;

pub(crate) fn build(
    root: &Path,
    source: &SourceBlocks,
    path: &Path,
    bytes: u64,
    label: &str,
    mapped: bool,
    journal: bool,
) -> io::Result<()> {
    build_with_streams(root, source, path, bytes, label, mapped, journal, &crate::adapters::ntfs::streams::Plan::default())
}

pub(crate) fn build_with_streams(
    root: &Path, source: &SourceBlocks, path: &Path, bytes: u64,
    label: &str, mapped: bool, journal: bool,
    streams: &crate::adapters::ntfs::streams::Plan,
) -> io::Result<()> {
    let scaffold = tempfile::tempdir_in(path.parent().ok_or_else(invalid)?)?;
    let entries = scaffold_tree(root, scaffold.path())? + streams.streams.len() as u64 + u64::from(streams.store.is_some());
    streams.scaffold(scaffold.path())?;
    let image = format_compatible(path, scaffold.path(), source, bytes, label, entries, mapped)?;
    let reader = super::open(&image, bytes)?;
    let mut bindings = inode_bindings(root, &reader, &source.files)?;
    for stream in &streams.streams {
        let mut inode = ROOT_INODE;
        for part in &stream.relative {
            inode = reader.directory_entries(inode)?.into_iter().find(|(name,_)|Some(name.as_str())==part.to_str()).ok_or_else(invalid)?.1;
        }
        if bindings.insert(inode,&stream.blocks).is_some() { return Err(invalid()); }
    }
    let mut script =
        tempfile::NamedTempFile::new_in(scaffold.path().parent().ok_or_else(invalid)?)?;
    for blocks in source.files.values().chain(streams.streams.iter().map(|stream| &stream.blocks)) {
        for run in &blocks.runs {
            if let Some(disk) = run.disk_cluster {
                writeln!(script, "setb {disk} {}", run.clusters)?;
            }
        }
    }
    // Reserve every file block before allocating any extent tree nodes.
    for (&inode, blocks) in &bindings {
        write_binding(&mut script, inode, blocks)?;
    }
    script.flush()?;
    let result = capture(
        Command::new("debugfs")
            .arg("-w")
            .arg("-f")
            .arg(script.path())
            .arg(path),
    )?;
    let diagnostics = String::from_utf8_lossy(&result.stderr);
    if diagnostics
        .lines()
        .any(|line| !line.starts_with("debugfs "))
    {
        return Err(io::Error::other(format!(
            "ext4 extent binding failed: {diagnostics}"
        )));
    }

    // debugfs does not reconcile the free-block or inode block counts.
    // This checker runs only against the metadata template.
    let status = Command::new("e2fsck")
        .args(["-f", "-y"])
        .arg(path)
        .status()?;
    if !matches!(status.code(), Some(0 | 1)) {
        return Err(io::Error::other(format!(
            "ext4 template check failed ({status})"
        )));
    }
    if journal {
        run_tool(
            Command::new("tune2fs")
                .args(["-j", "-J", "size=4"])
                .arg(path),
        )?;
    }
    super::check(path)?;
    verify_bindings(&super::open(&image, bytes)?.scan()?, bindings)
}

fn format_compatible(
    path: &Path,
    scaffold: &Path,
    source: &SourceBlocks,
    bytes: u64,
    label: &str,
    entries: u64,
    mapped: bool,
) -> io::Result<File> {
    let image = File::create_new(path)?;
    let mut collision = 0;
    for group in [None, Some(16384), Some(8192)] {
        image.set_len(0)?;
        image.set_len(bytes)?;
        format_skeleton(path, scaffold, bytes, label, entries, mapped, group)?;
        let scan = super::open(&image, bytes)?.scan()?;
        if let Some(block) = source
            .payload
            .set_ranges()
            .flatten()
            .find(|&block| !scan.ext4_free_map.get(block))
        {
            collision = block;
        } else {
            return Ok(image);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("ext4 metadata overlaps a source file extent at block {collision}"),
    ))
}

fn format_skeleton(
    path: &Path,
    scaffold: &Path,
    bytes: u64,
    label: &str,
    entries: u64,
    mapped: bool,
    blocks_per_group: Option<u64>,
) -> io::Result<()> {
    let mut format = Command::new("mkfs.ext4");
    format.args(["-q", "-F", "-b", "4096", "-I", "256", "-m", "0", "-O"]);
    // Create the journal after the existing data blocks are reserved, so
    // mke2fs cannot place the journal on a file's original extent.
    format.arg(if mapped {
        "^inline_data,^has_journal,^resize_inode,ea_inode"
    } else {
        "^inline_data,^has_journal,^resize_inode"
    });
    if let Some(groups) = blocks_per_group {
        format.args(["-g", &groups.to_string()]);
    }
    format
        .args([
            "-E",
            "nodiscard,no_copy_xattrs,lazy_itable_init=0,lazy_journal_init=0",
        ])
        .args([
            "-N",
            &entries.saturating_add(128).max(bytes / 65536).to_string(),
        ])
        .args(["-L", label])
        .arg("-d")
        .arg(scaffold)
        .arg(path);
    run_tool(&mut format)
}

fn scaffold_tree(source: &Path, target: &Path) -> io::Result<u64> {
    let mut entries = 1u64;
    let mut files = HashMap::<u64, PathBuf>::new();
    let mut pending = vec![(source.to_path_buf(), target.to_path_buf())];
    while let Some((from, to)) = pending.pop() {
        // Substitute an empty inode for each regular file. The formatter sees
        // only these placeholders and never opens a source data stream.
        fs::set_permissions(&to, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            entries += 1;
            let metadata = entry.path().symlink_metadata()?;
            let out = to.join(entry.file_name());
            if metadata.is_dir() {
                fs::create_dir(&out)?;
                pending.push((entry.path(), out));
            } else if metadata.is_file() {
                if let Some(prior) = files.get(&metadata.ino()) {
                    fs::hard_link(prior, out)?;
                } else {
                    File::create_new(&out)?;
                    fs::set_permissions(&out, fs::Permissions::from_mode(0o600))?;
                    files.insert(metadata.ino(), out);
                }
            } else if metadata.is_symlink() {
                let target = entry.path().read_link()?;
                if target.as_os_str().as_bytes().len() >= 60 {
                    return Err(invalid());
                }
                symlink(target, out)?;
            } else {
                return Err(invalid());
            }
        }
    }
    Ok(entries)
}

fn inode_bindings<'a>(
    source: &Path,
    reader: &crate::filesystems::ext4::Ext4Reader<'_>,
    files: &'a HashMap<u64, FileBlocks>,
) -> io::Result<HashMap<u32, &'a FileBlocks>> {
    let mut bindings = HashMap::new();
    let mut source_nodes = HashMap::new();
    let mut visited_directories = HashSet::new();
    let mut pending = vec![(source.to_path_buf(), ROOT_INODE)];
    while let Some((path, inode)) = pending.pop() {
        let metadata = path.symlink_metadata()?;
        if metadata.is_dir() {
            if !visited_directories.insert(inode) {
                return Err(invalid());
            }
            let entries: HashMap<_, _> = reader.directory_entries(inode)?.into_iter().collect();
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let name = entry.file_name();
                let child = entries
                    .get(name.to_str().ok_or_else(invalid)?)
                    .ok_or_else(invalid)?;
                pending.push((entry.path(), *child));
            }
        } else if metadata.is_file() {
            let source_inode = metadata.ino();
            if let Some(prior) = source_nodes.insert(source_inode, inode) {
                if prior != inode {
                    return Err(invalid());
                }
            } else if bindings
                .insert(inode, files.get(&source_inode).ok_or_else(invalid)?)
                .is_some()
            {
                return Err(invalid());
            }
        } else if !metadata.is_symlink() {
            return Err(invalid());
        }
    }
    if bindings.len() != files.len() {
        return Err(invalid());
    }
    Ok(bindings)
}

fn write_binding(script: &mut impl Write, inode: u32, blocks: &FileBlocks) -> io::Result<()> {
    writeln!(script, "extent_open <{inode}>")?;
    let mut insert = "insert";
    for run in &blocks.runs {
        if let Some(disk) = run.disk_cluster {
            for offset in (0..run.clusters).step_by(MAX_EXTENT as usize) {
                let count = (run.clusters - offset).min(MAX_EXTENT);
                writeln!(
                    script,
                    "{insert} {} {count} {}",
                    run.logical_cluster + offset,
                    disk + offset
                )?;
                insert = "insert --after";
            }
        }
    }
    writeln!(script, "extent_close")?;
    writeln!(script, "set_inode_field <{inode}> size {}", blocks.bytes)
}

fn verify_bindings(
    scan: &crate::filesystems::ext4::Ext4ScanResult,
    bindings: HashMap<u32, &FileBlocks>,
) -> io::Result<()> {
    for (inode, blocks) in bindings {
        let Some(FsNodeKind::File {
            size,
            inline_data: None,
            extents,
        }) = scan.nodes.get(&inode).map(|node| &node.kind)
        else {
            return Err(invalid());
        };
        let expected = blocks.runs.iter().map(|run| ExtentRun {
            lcn: run.disk_cluster,
            len: run.clusters,
        });
        if *size != blocks.bytes || coalesce(extents.iter().cloned()) != coalesce(expected) {
            return Err(invalid());
        }
    }
    Ok(())
}

fn coalesce(runs: impl Iterator<Item = ExtentRun>) -> Vec<(Option<u64>, u64)> {
    let mut result: Vec<(Option<u64>, u64)> = Vec::new();
    for run in runs {
        if let Some((prior, len)) = result.last_mut() {
            if prior.map(|disk| disk + *len) == run.lcn {
                *len += run.len;
                continue;
            }
        }
        result.push((run.lcn, run.len));
    }
    result
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid {}-byte ext4 extent layout", BLOCK_SIZE),
    )
}

pub(crate) fn stage_metadata(
    template: &File,
    snapshot: &File,
    free: &BitSet,
    payload: &BitSet,
) -> io::Result<()> {
    if free.len() > payload.len()
        || payload.get(0)
        || (free.len()..payload.len()).any(|block| payload.get(block))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ext4 metadata layout is incompatible with source file blocks",
        ));
    }
    let mut buffer = vec![0; 1024 * 1024];
    let needs_write = |block| block == 0 || (!free.get(block) && !payload.get(block));
    let mut block = 0;
    while block < free.len() {
        if !needs_write(block) {
            block += 1;
            continue;
        }
        let start = block;
        let limit = (start + buffer.len() as u64 / BLOCK_SIZE).min(free.len());
        while block < limit && needs_write(block) {
            block += 1;
        }
        let offset = start * BLOCK_SIZE;
        let data = &mut buffer[..((block - start) * BLOCK_SIZE) as usize];
        template.read_exact_at(data, offset)?;
        snapshot.write_all_at(data, offset)?;
    }
    Ok(())
}
