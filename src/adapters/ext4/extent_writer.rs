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
use crate::image::file_blocks::{DataRun, FileBlocks, SourceBlocks};
use crate::image::io::{capture, run_tool};

const ROOT_INODE: u32 = 2;
const MAX_EXTENT: u64 = 32768;

pub(crate) fn build(
    root: &Path,
    source: &mut SourceBlocks,
    path: &Path,
    bytes: u64,
    label: &str,
    mapped: bool,
    journal: bool,
) -> io::Result<()> {
    build_with_streams(
        root,
        source,
        path,
        bytes,
        label,
        mapped,
        journal,
        &crate::adapters::ntfs::streams::Plan::default(),
        None,
    )
}

pub(crate) fn build_with_streams(
    root: &Path,
    source: &mut SourceBlocks,
    path: &Path,
    bytes: u64,
    label: &str,
    mapped: bool,
    journal: bool,
    streams: &crate::adapters::ntfs::streams::Plan,
    reloc: Option<&mut Relocator<'_>>,
) -> io::Result<()> {
    let scaffold = tempfile::tempdir_in(path.parent().ok_or_else(invalid)?)?;
    let entries = scaffold_tree(root, scaffold.path())?
        + streams.streams.len() as u64
        + u64::from(streams.store.is_some());
    streams.scaffold(scaffold.path())?;
    let image = format_compatible(
        path,
        scaffold.path(),
        source,
        bytes,
        label,
        entries,
        mapped,
        reloc,
    )?;
    let reader = super::open(&image, bytes)?;
    let mut bindings = inode_bindings(root, &reader, &source.files)?;
    for stream in &streams.streams {
        let mut inode = ROOT_INODE;
        for part in &stream.relative {
            inode = reader
                .directory_entries(inode)?
                .into_iter()
                .find(|(name, _)| Some(name.as_str()) == part.to_str())
                .ok_or_else(invalid)?
                .1;
        }
        if bindings.insert(inode, &stream.blocks).is_some() {
            return Err(invalid());
        }
    }
    let mut script =
        tempfile::NamedTempFile::new_in(scaffold.path().parent().ok_or_else(invalid)?)?;
    for blocks in source
        .files
        .values()
        .chain(streams.streams.iter().map(|stream| &stream.blocks))
    {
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
    source: &mut SourceBlocks,
    bytes: u64,
    label: &str,
    entries: u64,
    mapped: bool,
    reloc: Option<&mut Relocator<'_>>,
) -> io::Result<File> {
    let image = File::create_new(path)?;
    if let Some(reloc) = reloc {
        image.set_len(0)?;
        image.set_len(bytes)?;
        format_skeleton(path, scaffold, bytes, label, entries, mapped, None)?;
        let scan = super::open(&image, bytes)?.scan()?;
        relocate(&image, source, &scan.ext4_free_map, reloc)?;
        if let Some(block) = source
            .payload
            .set_ranges()
            .flatten()
            .find(|&block| !scan.ext4_free_map.get(block))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("ext4 metadata still overlaps a source file extent at block {block}"),
            ));
        }
        return Ok(image);
    }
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

/// Blocks moved out of the fixed ext4 metadata positions, plus the newly
/// allocated locations that now hold that data.
pub(crate) struct Relocations {
    pub moved_from: BitSet,
    pub moved_to: BitSet,
    pub bytes: u64,
    pub runs: u64,
}

/// Reads file payload that must be moved because ext4's metadata owns its
/// original blocks. Destinations are chosen only from space that is free in
/// both the source and the formatted skeleton, so nothing else is displaced.
pub(crate) struct Relocator<'a> {
    reader: &'a File,
    materialized: Option<&'a File>,
    source_free: &'a BitSet,
    pub relocations: Relocations,
}

impl<'a> Relocator<'a> {
    pub(crate) fn with_materialized(mut self, file: &'a File) -> Self {
        self.materialized = Some(file);
        self
    }

    pub(crate) fn new(reader: &'a File, source_free: &'a BitSet) -> Self {
        Self {
            reader,
            materialized: None,
            source_free,
            relocations: Relocations {
                moved_from: BitSet::new(source_free.len()),
                moved_to: BitSet::new(source_free.len()),
                bytes: 0,
                runs: 0,
            },
        }
    }
}

/// Move only the payload sub-runs that fall on ext4 metadata. Everything else
/// keeps its original disk location. Colliding chunks are copied from the
/// source view into the template at free locations and the file's extent map
/// is rewritten to point there.
fn relocate(
    image: &File,
    source: &mut SourceBlocks,
    ext4_free: &BitSet,
    reloc: &mut Relocator<'_>,
) -> io::Result<()> {
    if ext4_free.len() != source.payload.len() || reloc.source_free.len() != source.payload.len() {
        return Err(invalid());
    }
    let mut candidates = reloc.source_free.clone();
    candidates.intersect_with(ext4_free);
    // Materialized resident values already occupy some originally free blocks.
    // They are not available as relocation destinations.
    for range in source.payload.set_ranges() {
        candidates.clear_range(range.start, range.end - range.start);
    }
    let mut hint = 0;
    let mut inodes: Vec<u64> = source.files.keys().copied().collect();
    inodes.sort_unstable();
    let mut replacements = Vec::new();
    let mut buffer = vec![0; 1024 * 1024];
    for inode in inodes {
        let file = &source.files[&inode];
        let mut runs = Vec::with_capacity(file.runs.len());
        for run in &file.runs {
            let Some(disk) = run.disk_cluster else {
                runs.push(DataRun {
                    logical_cluster: run.logical_cluster,
                    disk_cluster: None,
                    clusters: run.clusters,
                });
                continue;
            };
            let mut offset = 0;
            while offset < run.clusters {
                let collides = !ext4_free.get(disk + offset);
                let mut length = 1;
                while offset + length < run.clusters
                    && !ext4_free.get(disk + offset + length) == collides
                {
                    length += 1;
                }
                if collides {
                    let pieces = candidates.alloc_runs(length, &mut hint).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::StorageFull,
                            "no common free blocks to relocate ext4 metadata collisions",
                        )
                    })?;
                    let mut moved = 0;
                    for (start, count) in pieces {
                        copy_blocks(
                            if reloc.source_free.get(disk + offset + moved) {
                                reloc.materialized.ok_or_else(invalid)?
                            } else {
                                reloc.reader
                            },
                            image,
                            disk + offset + moved,
                            start,
                            count,
                            &mut buffer,
                        )?;
                        runs.push(DataRun {
                            logical_cluster: run.logical_cluster + offset + moved,
                            disk_cluster: Some(start),
                            clusters: count,
                        });
                        reloc
                            .relocations
                            .moved_from
                            .set_range(disk + offset + moved, count);
                        reloc.relocations.moved_to.set_range(start, count);
                        reloc.relocations.bytes += count * BLOCK_SIZE;
                        reloc.relocations.runs += 1;
                        moved += count;
                    }
                } else {
                    runs.push(DataRun {
                        logical_cluster: run.logical_cluster + offset,
                        disk_cluster: Some(disk + offset),
                        clusters: length,
                    });
                }
                offset += length;
            }
        }
        let mut coalesced: Vec<DataRun> = Vec::with_capacity(runs.len());
        for run in runs {
            if let Some(previous) = coalesced.last_mut() {
                if previous.logical_cluster + previous.clusters == run.logical_cluster
                    && previous.disk_cluster.map(|disk| disk + previous.clusters)
                        == run.disk_cluster
                {
                    previous.clusters += run.clusters;
                    continue;
                }
            }
            coalesced.push(run);
        }
        replacements.push((
            inode,
            FileBlocks {
                bytes: file.bytes,
                runs: coalesced,
            },
        ));
    }
    for (inode, blocks) in replacements {
        source.files.insert(inode, blocks);
    }
    for range in reloc.relocations.moved_from.set_ranges() {
        source
            .payload
            .clear_range(range.start, range.end - range.start);
    }
    for range in reloc.relocations.moved_to.set_ranges() {
        source
            .payload
            .set_range(range.start, range.end - range.start);
    }
    Ok(())
}

fn copy_blocks(
    reader: &File,
    image: &File,
    from: u64,
    to: u64,
    clusters: u64,
    buffer: &mut [u8],
) -> io::Result<()> {
    let per_read = buffer.len() as u64 / BLOCK_SIZE;
    let mut done = 0;
    while done < clusters {
        let count = (clusters - done).min(per_read);
        let length = (count * BLOCK_SIZE) as usize;
        reader.read_exact_at(&mut buffer[..length], (from + done) * BLOCK_SIZE)?;
        image.write_all_at(&buffer[..length], (to + done) * BLOCK_SIZE)?;
        done += count;
    }
    Ok(())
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
            // Cover the entries that exist plus one inode per MiB of volume for
            // future growth. A denser table costs gigabytes on large disks and,
            // during in-place reuse, those inode blocks would displace far more
            // source data than necessary.
            &entries
                .saturating_add(1024)
                .max(bytes / (1024 * 1024))
                .to_string(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn relocates_only_colliding_subruns_from_common_free_space() {
        let dir = tempfile::tempdir().unwrap();
        let image = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("image"))
            .unwrap();
        image.set_len(64 * BLOCK_SIZE).unwrap();
        let reader = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("source"))
            .unwrap();
        reader.set_len(64 * BLOCK_SIZE).unwrap();
        for block in 0..64u8 {
            reader
                .write_all_at(&[block; BLOCK_SIZE as usize], block as u64 * BLOCK_SIZE)
                .unwrap();
        }

        let mut payload = BitSet::new(64);
        payload.set_range(8, 4);
        payload.set_range(20, 4);
        let mut source_free = BitSet::new(64);
        source_free.set_range(32, 32);
        let mut ext4_free = BitSet::new(64);
        ext4_free.set_range(0, 64);
        // The second half of the first run lands on ext4 metadata.
        ext4_free.clear_range(10, 2);
        let mut source = SourceBlocks {
            payload,
            files: HashMap::from([(
                7,
                FileBlocks {
                    bytes: 8 * BLOCK_SIZE,
                    runs: vec![
                        DataRun {
                            logical_cluster: 0,
                            disk_cluster: Some(8),
                            clusters: 4,
                        },
                        DataRun {
                            logical_cluster: 4,
                            disk_cluster: Some(20),
                            clusters: 4,
                        },
                    ],
                },
            )]),
        };

        let mut reloc = Relocator::new(&reader, &source_free);
        relocate(&image, &mut source, &ext4_free, &mut reloc).unwrap();

        let runs = &source.files[&7].runs;
        assert_eq!(
            runs.iter()
                .map(|run| run.logical_cluster)
                .collect::<Vec<_>>(),
            [0, 2, 4]
        );
        assert_eq!(runs[0].disk_cluster, Some(8));
        assert_eq!(runs[0].clusters, 2);
        assert_eq!(runs[2].disk_cluster, Some(20));
        assert_eq!(runs[2].clusters, 4);
        let moved = runs[1].disk_cluster.unwrap();
        assert!(moved >= 32);
        assert_eq!(reloc.relocations.moved_from.count_ones(), 2);
        assert_eq!(reloc.relocations.moved_to.count_ones(), 2);

        let mut observed = [0; BLOCK_SIZE as usize];
        let mut expected = [0; BLOCK_SIZE as usize];
        image
            .read_exact_at(&mut observed, moved * BLOCK_SIZE)
            .unwrap();
        reader
            .read_exact_at(&mut expected, 10 * BLOCK_SIZE)
            .unwrap();
        assert_eq!(observed, expected);
        assert!(source.payload.get(moved));
        assert!(!source.payload.get(10));
    }

    #[test]
    fn resident_relocation_uses_staged_bytes_and_excludes_occupied_free_blocks() {
        let temp = tempfile::tempdir().unwrap();
        let open = |name: &str| {
            let file = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(temp.path().join(name))
                .unwrap();
            file.set_len(64 * BLOCK_SIZE).unwrap();
            file
        };
        let reader = open("source");
        let resident = open("resident");
        let image = open("image");
        reader.write_all_at(&[0x11; 4096], 32 * BLOCK_SIZE).unwrap();
        resident
            .write_all_at(&[0x99; 4096], 32 * BLOCK_SIZE)
            .unwrap();
        let mut payload = BitSet::new(64);
        payload.set_range(32, 2);
        let mut source_free = BitSet::new(64);
        source_free.set_range(32, 32);
        let mut ext4_free = BitSet::new(64);
        ext4_free.set_range(0, 64);
        ext4_free.clear(32);
        let mut source = SourceBlocks {
            payload,
            files: HashMap::from([
                (
                    1,
                    FileBlocks {
                        bytes: BLOCK_SIZE,
                        runs: vec![DataRun {
                            logical_cluster: 0,
                            disk_cluster: Some(32),
                            clusters: 1,
                        }],
                    },
                ),
                (
                    2,
                    FileBlocks {
                        bytes: BLOCK_SIZE,
                        runs: vec![DataRun {
                            logical_cluster: 0,
                            disk_cluster: Some(33),
                            clusters: 1,
                        }],
                    },
                ),
            ]),
        };
        let mut reloc = Relocator::new(&reader, &source_free).with_materialized(&resident);
        relocate(&image, &mut source, &ext4_free, &mut reloc).unwrap();
        assert_eq!(source.files[&1].runs[0].disk_cluster, Some(34));
        assert_eq!(source.files[&2].runs[0].disk_cluster, Some(33));
        let mut observed = [0; 4096];
        image.read_exact_at(&mut observed, 34 * BLOCK_SIZE).unwrap();
        assert_eq!(observed, [0x99; 4096]);
    }

    #[test]
    fn build_relocates_payload_that_lands_on_ext4_metadata() {
        if std::process::Command::new("mkfs.ext4")
            .arg("-V")
            .output()
            .is_err()
        {
            return;
        }
        const SIZE: u64 = 64 * 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir(&tree).unwrap();
        let mut data = vec![0; 3 * BLOCK_SIZE as usize];
        for (block, chunk) in data.chunks_mut(BLOCK_SIZE as usize).enumerate() {
            chunk.fill(0x40 + block as u8);
        }
        fs::write(tree.join("payload"), &data).unwrap();
        let inode = fs::metadata(tree.join("payload")).unwrap().ino();

        let reader = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("source"))
            .unwrap();
        reader.set_len(SIZE).unwrap();
        // Blocks 2..5 are group 0's bitmaps and the start of its inode table.
        reader.write_all_at(&data, 2 * BLOCK_SIZE).unwrap();

        let mut payload = BitSet::new(SIZE / BLOCK_SIZE);
        payload.set_range(2, 3);
        let mut source_free = BitSet::new(SIZE / BLOCK_SIZE);
        source_free.set_range(2000, 4000);
        let mut source = SourceBlocks {
            payload,
            files: HashMap::from([(
                inode,
                FileBlocks {
                    bytes: data.len() as u64,
                    runs: vec![DataRun {
                        logical_cluster: 0,
                        disk_cluster: Some(2),
                        clusters: 3,
                    }],
                },
            )]),
        };
        let template = dir.path().join("template");
        let mut reloc = Relocator::new(&reader, &source_free);
        build_with_streams(
            &tree,
            &mut source,
            &template,
            SIZE,
            "reloc",
            false,
            false,
            &crate::adapters::ntfs::streams::Plan::default(),
            Some(&mut reloc),
        )
        .unwrap();

        assert_eq!(reloc.relocations.moved_from.count_ones(), 3);
        assert_eq!(reloc.relocations.moved_to.count_ones(), 3);
        let runs = &source.files[&inode].runs;
        assert_ne!(runs[0].disk_cluster, Some(2));
        let mut observed = vec![0; data.len()];
        File::open(&template)
            .unwrap()
            .read_exact_at(&mut observed, runs[0].disk_cluster.unwrap() * BLOCK_SIZE)
            .unwrap();
        assert_eq!(observed, data);
    }
}
