#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::bitmap::BitSet;
use crate::ext4::{Ext4ScanResult, ExtentRun, FsNodeKind, BLOCK_SIZE};
use crate::ntfs_format::{
    align8, apply_usa_fixups, assemble_mft_record, build_attrlist_entry, build_file_name_value,
    build_i30_index, build_non_resident_attr, build_resident_attr, build_standard_info,
    decode_runlist, encode_runlist, get_u16, get_u32, make_mft_ref, parse_mft_attrs, put_u64,
    resident_attr_size, rewrite_attr_mapping_pairs, sanitize_dir_names, split_runlist_chunks, str_to_utf16,
    unix_to_ntfs_time, DirIndexItem, ATTR_IS_SPARSE, AT_ATTRIBUTE_LIST, AT_BITMAP, AT_DATA,
    AT_FILE_NAME, AT_INDEX_ALLOCATION, AT_INDEX_ROOT, AT_STANDARD_INFORMATION, CLUSTER_SIZE,
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FILE_ATTR_DUP_FILE_NAME_INDEX_PRESENT,
    FILE_ATTR_SPARSE_FILE,
    MFT_ATTRS_OFFSET, MFT_END_ATTR_SIZE, MFT_RECORD_SIZE, MFT_REC_IN_USE, MFT_REC_IS_DIRECTORY,
    STANDARD_INFO_SIZE,
};
use crate::ntfs_template::NtfsTemplate;

const EXT4_ROOT_INO: u32 = 2;
const NTFS_ROOT_MFT: u64 = 5;
const NTFS_ROOT_SEQ: u16 = 5;

pub struct ConversionReport {
    pub files_converted: usize,
    pub dirs_converted: usize,
    pub hardlinks_preserved: usize,
    pub symlinks_skipped: usize,
    pub fragmented_attrlist_files: usize,
    pub sparse_files: usize,
    pub evacuated_clusters: usize,
    pub total_mft_records: usize,
    pub ntfs_meta_clusters: u64,
    pub user_data_clusters: u64,
    pub free_clusters_after: u64,
    pub total_clusters: u64,
    pub pre_commit_bytes_written: u64,
    pub renames: Vec<(String, String)>,
    pub committed: bool,
}

fn write_all_at(file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
    let mut done = 0usize;
    while done < data.len() {
        let n = file.write_at(&data[done..], offset + done as u64)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("short write at offset {}", offset + done as u64),
            ));
        }
        done += n;
    }
    Ok(())
}

fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = file.read_at(&mut buf[done..], offset + done as u64)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("unexpected EOF at offset {}", offset + done as u64),
            ));
        }
        done += n;
    }
    Ok(())
}

/// Sandbox writer that enforces the Algorithm 1 crash-safety invariant:
/// EVERY pre-commit write MUST land strictly inside clusters that were FREE in ext4.
struct SafeDiskWriter<'a> {
    file: &'a File,
    dry_run: bool,
    volume_clusters: u64,
    /// Mutable allocator bitmap of remaining free ext4 clusters (< volume_clusters).
    alloc_free: BitSet,
    /// Immutable snapshot of clusters originally free in ext4 (for hard safety assertions).
    orig_ext4_free: BitSet,
    /// Clusters allocated & written for NTFS metadata.
    ntfs_meta_map: BitSet,
    alloc_hint: u64,
    bytes_written: u64,
}

impl<'a> SafeDiskWriter<'a> {
    fn new(file: &'a File, dry_run: bool, volume_clusters: u64, mut ext4_free_map: BitSet) -> Self {
        // Restrict allocations strictly to [2 .. volume_clusters)
        ext4_free_map.clear(0);
        ext4_free_map.clear(1);
        if ext4_free_map.len() > volume_clusters {
            ext4_free_map.clear_range(volume_clusters, ext4_free_map.len() - volume_clusters);
        }
        let orig_ext4_free = ext4_free_map.clone();
        Self {
            file,
            dry_run,
            volume_clusters,
            alloc_free: ext4_free_map,
            orig_ext4_free,
            ntfs_meta_map: BitSet::new(volume_clusters),
            alloc_hint: 2,
            bytes_written: 0,
        }
    }

    fn alloc_runs(&mut self, needed: u64, mark_meta: bool) -> io::Result<Vec<ExtentRun>> {
        if needed == 0 {
            return Ok(Vec::new());
        }
        let raw = self
            .alloc_free
            .alloc_runs(needed, &mut self.alloc_hint)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::StorageFull,
                    format!(
                        "insufficient free ext4 clusters for NTFS metadata (needed {needed}, remaining {})",
                        self.alloc_free.count_ones()
                    ),
                )
            })?;
        let mut out = Vec::with_capacity(raw.len());
        for (lcn, len) in raw {
            assert!(
                lcn >= 2 && lcn + len <= self.volume_clusters,
                "SAFETY VIOLATION: allocated out-of-bounds LCN [{lcn}..{})",
                lcn + len
            );
            for c in lcn..lcn + len {
                assert!(
                    self.orig_ext4_free.get(c),
                    "SAFETY VIOLATION: cluster {c} was NOT free in ext4!"
                );
            }
            if mark_meta {
                self.ntfs_meta_map.set_range(lcn, len);
            }
            out.push(ExtentRun {
                lcn: Some(lcn),
                len,
            });
        }
        Ok(out)
    }

    fn write_runs(&mut self, runs: &[ExtentRun], data: &[u8]) -> io::Result<()> {
        let mut pos = 0usize;
        let mut pad_blk = [0u8; CLUSTER_SIZE];
        for run in runs {
            let lcn = run.lcn.expect("write_runs cannot write to sparse hole");
            for i in 0..run.len {
                let c = lcn + i;
                assert!(
                    self.orig_ext4_free.get(c),
                    "SAFETY VIOLATION: pre-commit write attempted to non-free ext4 cluster {c}!"
                );
                let byte_ofs = c * BLOCK_SIZE;
                if pos + CLUSTER_SIZE <= data.len() {
                    if !self.dry_run {
                        write_all_at(self.file, byte_ofs, &data[pos..pos + CLUSTER_SIZE])?;
                    }
                    pos += CLUSTER_SIZE;
                } else {
                    pad_blk.fill(0);
                    if pos < data.len() {
                        let rem = data.len() - pos;
                        pad_blk[..rem].copy_from_slice(&data[pos..]);
                        pos = data.len();
                    }
                    if !self.dry_run {
                        write_all_at(self.file, byte_ofs, &pad_blk)?;
                    }
                }
                self.bytes_written += BLOCK_SIZE;
            }
        }
        Ok(())
    }

    fn alloc_and_write(&mut self, data: &[u8]) -> io::Result<Vec<ExtentRun>> {
        let needed = ((data.len() + CLUSTER_SIZE - 1) / CLUSTER_SIZE) as u64;
        let runs = self.alloc_runs(needed, true)?;
        self.write_runs(&runs, data)?;
        Ok(runs)
    }

    /// Stream cluster contents from `tmpl_file` at `src_runs` into freshly allocated free ext4 clusters.
    fn alloc_and_stream_from(
        &mut self,
        tmpl_file: &File,
        src_runs: &[ExtentRun],
    ) -> io::Result<Vec<ExtentRun>> {
        let mut new_runs: Vec<ExtentRun> = Vec::new();
        let mut blk = [0u8; CLUSTER_SIZE];

        for sr in src_runs {
            match sr.lcn {
                None => new_runs.push(*sr),
                Some(src_lcn) => {
                    let dst_runs = self.alloc_runs(sr.len, true)?;
                    let mut src_cur = src_lcn;
                    for dr in &dst_runs {
                        let dst_lcn = dr.lcn.unwrap();
                        for i in 0..dr.len {
                            let c = dst_lcn + i;
                            assert!(
                                self.orig_ext4_free.get(c),
                                "SAFETY VIOLATION: template write to non-free ext4 cluster {c}!"
                            );
                            if !self.dry_run {
                                read_exact_at(tmpl_file, src_cur * BLOCK_SIZE, &mut blk)?;
                                write_all_at(self.file, c * BLOCK_SIZE, &blk)?;
                            }
                            self.bytes_written += BLOCK_SIZE;
                            src_cur += 1;
                        }
                    }
                    new_runs.extend(dst_runs);
                }
            }
        }
        Ok(new_runs)
    }
}

/// Evacuate any user data cluster sitting at reserved NTFS boot clusters (`0`, `1`, or `>= volume_clusters`).
fn evacuate_reserved_clusters(
    scan: &mut Ext4ScanResult,
    writer: &mut SafeDiskWriter<'_>,
    volume_clusters: u64,
) -> io::Result<usize> {
    let mut evacuated = 0usize;
    let mut blk = [0u8; CLUSTER_SIZE];

    for node in scan.nodes.values_mut() {
        let FsNodeKind::File { extents, .. } = &mut node.kind else {
            continue;
        };
        let needs_evac = extents.iter().any(|r| {
            r.lcn
                .map(|l| l < 2 || l + r.len > volume_clusters)
                .unwrap_or(false)
        });
        if !needs_evac {
            continue;
        }
        let mut updated = Vec::with_capacity(extents.len() + 2);
        for &run in extents.iter() {
            let Some(lcn) = run.lcn else {
                updated.push(run);
                continue;
            };
            if lcn >= 2 && lcn + run.len <= volume_clusters {
                updated.push(run);
                continue;
            }
            // Split run cluster-by-cluster around colliding boundary
            for i in 0..run.len {
                let c = lcn + i;
                if c >= 2 && c < volume_clusters {
                    updated.push(ExtentRun {
                        lcn: Some(c),
                        len: 1,
                    });
                } else {
                    let dst = writer.alloc_runs(1, false)?;
                    let new_c = dst[0].lcn.unwrap();
                    if !writer.dry_run {
                        read_exact_at(writer.file, c * BLOCK_SIZE, &mut blk)?;
                        write_all_at(writer.file, new_c * BLOCK_SIZE, &blk)?;
                    }
                    writer.bytes_written += BLOCK_SIZE;
                    scan.data_map.clear(c);
                    scan.data_map.set(new_c);
                    updated.push(ExtentRun {
                        lcn: Some(new_c),
                        len: 1,
                    });
                    evacuated += 1;
                }
            }
        }
        // Coalesce adjacent runs
        let mut coalesced: Vec<ExtentRun> = Vec::with_capacity(updated.len());
        for r in updated {
            if let Some(last) = coalesced.last_mut() {
                if let (Some(a), Some(b)) = (last.lcn, r.lcn) {
                    if a + last.len == b {
                        last.len += r.len;
                        continue;
                    }
                }
            }
            coalesced.push(r);
        }
        *extents = coalesced;
    }

    Ok(evacuated)
}

pub fn convert_ext4_to_ntfs(
    target_file: &File,
    mut scan: Ext4ScanResult,
    label: &str,
    part_start_sector: u64,
    temp_dir: &Path,
    dry_run: bool,
) -> io::Result<ConversionReport> {
    let effective_label = if !label.is_empty() {
        label.to_string()
    } else if !scan.superblock.volume_label.is_empty() {
        scan.superblock.volume_label.clone()
    } else {
        "NTFS".to_string()
    };

    // 1. Generate canonical NTFS 3.1 system template in sparse temp file
    let mut tmpl = NtfsTemplate::generate(scan.dev_bytes, &effective_label, part_start_sector, temp_dir)?;
    let volume_clusters = tmpl.volume_clusters;

    let mut writer = SafeDiskWriter::new(
        target_file,
        dry_run,
        volume_clusters,
        scan.ext4_free_map.clone(),
    );

    // 2. Evacuate any user file clusters colliding with $Boot (0..1) or Backup $Boot (>= volume_clusters)
    let evacuated_clusters = evacuate_reserved_clusters(&mut scan, &mut writer, volume_clusters)?;

    // 3. Relocate all template non-resident system attributes into free ext4 space
    //    Skip MFT 0 ($MFT), 1 ($MFTMirr), 6 ($Bitmap), 7 ($Boot), 8 ($BadClust)
    let nr_tmpl = tmpl.mft_records.len();
    let mut mft_records: Vec<[u8; MFT_RECORD_SIZE]> = tmpl.mft_records.clone();
    let mut root_base_attrs: Vec<Vec<u8>> = Vec::new();

    for rec_idx in 0..nr_tmpl {
        if matches!(rec_idx, 0 | 1 | 6 | 7 | 8) {
            continue;
        }
        if &mft_records[rec_idx][0..4] != b"FILE" {
            continue;
        }
        let attrs = parse_mft_attrs(&mft_records[rec_idx]);
        let mut new_attrs = Vec::with_capacity(attrs.len());
        for a in attrs {
            let atype = get_u32(&a, 0);
            if rec_idx == 5 && matches!(atype, AT_INDEX_ROOT | AT_INDEX_ALLOCATION | AT_BITMAP) {
                // Root directory's $I30 index will be rebuilt with merged system + user entries
                continue;
            }
            if a[8] == 1 {
                // Non-resident attribute -> relocate its clusters into free ext4 space
                let mp_ofs = get_u16(&a, 32) as usize;
                let src_runs = decode_runlist(&a[mp_ofs..])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let dst_runs = writer.alloc_and_stream_from(&tmpl.file, &src_runs)?;
                let new_mp = encode_runlist(&dst_runs);
                new_attrs.push(rewrite_attr_mapping_pairs(&a, &new_mp));
            } else {
                new_attrs.push(a);
            }
        }
        if rec_idx == 5 {
            root_base_attrs = new_attrs;
        } else {
            let seq = get_u16(&mft_records[rec_idx], 0x10);
            let links = get_u16(&mft_records[rec_idx], 0x12);
            let flags = get_u16(&mft_records[rec_idx], 0x16);
            let next_aid = get_u16(&mft_records[rec_idx], 0x28);
            mft_records[rec_idx] = assemble_mft_record(
                rec_idx as u64,
                seq,
                links,
                flags,
                0,
                next_aid,
                &new_attrs,
            )
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        }
    }

    // 4. Assign NTFS MFT numbers to every ext4 directory and regular file
    let mut ext4_to_mft: HashMap<u32, (u64, u16)> = HashMap::new();
    ext4_to_mft.insert(EXT4_ROOT_INO, (NTFS_ROOT_MFT, NTFS_ROOT_SEQ));

    let mut ordered_ext4_inos: Vec<u32> = scan.nodes.keys().copied().collect();
    ordered_ext4_inos.sort_unstable();

    let mut symlinks_skipped = 0usize;
    let mut next_mft_no = nr_tmpl as u64;
    for &ino in &ordered_ext4_inos {
        if ino == EXT4_ROOT_INO {
            continue;
        }
        match scan.nodes[&ino].kind {
            FsNodeKind::Dir { .. } | FsNodeKind::File { .. } => {
                ext4_to_mft.insert(ino, (next_mft_no, 1));
                next_mft_no += 1;
            }
            FsNodeKind::Symlink => {
                symlinks_skipped += 1;
            }
        }
    }
    // Pre-size mft_records to hold all base records
    mft_records.resize(next_mft_no as usize, [0u8; MFT_RECORD_SIZE]);

    // 5. Sanitize directory filenames and construct `$FILE_NAME` values for every edge
    let mut root_reserved: HashSet<Vec<u16>> = HashSet::new();
    for sys_item in &tmpl.root_system_entries {
        root_reserved.insert(tmpl.upcase.fold_utf16(&sys_item.name_utf16));
    }

    let mut all_renames: Vec<(String, String)> = Vec::new();
    // Map: ext4_ino -> Vec<fn_value> (supports hard links: multiple $FILE_NAME attrs!)
    let mut inode_fn_values: HashMap<u32, Vec<Vec<u8>>> = HashMap::new();
    // Map: dir_ext4_ino -> Vec<DirIndexItem>
    let mut dir_index_items: HashMap<u32, Vec<DirIndexItem>> = HashMap::new();

    for &dir_ino in &ordered_ext4_inos {
        let FsNodeKind::Dir { ref children } = scan.nodes[&dir_ino].kind else {
            continue;
        };
        let (parent_mft, parent_seq) = ext4_to_mft[&dir_ino];
        let parent_ref = make_mft_ref(parent_mft, parent_seq);

        // Filter to convertible children (dirs & files)
        let valid_children: Vec<(String, u32)> = children
            .iter()
            .filter(|(_, cino)| ext4_to_mft.contains_key(cino))
            .cloned()
            .collect();

        let raw_names: Vec<String> = valid_children.iter().map(|(n, _)| n.clone()).collect();
        let empty_set = HashSet::new();
        let reserved = if dir_ino == EXT4_ROOT_INO {
            &root_reserved
        } else {
            &empty_set
        };
        let (clean_names, renames) = sanitize_dir_names(&raw_names, &tmpl.upcase, reserved);
        all_renames.extend(renames);

        let mut items = Vec::with_capacity(valid_children.len() + if dir_ino == EXT4_ROOT_INO { tmpl.root_system_entries.len() } else { 0 });
        if dir_ino == EXT4_ROOT_INO {
            items.extend(tmpl.root_system_entries.clone());
        }

        for ((_, child_ino), clean_name) in valid_children.iter().zip(clean_names.iter()) {
            let child_node = &scan.nodes[child_ino];
            let (child_mft, child_seq) = ext4_to_mft[child_ino];
            let child_ref = make_mft_ref(child_mft, child_seq);

            let cr = unix_to_ntfs_time(child_node.crtime);
            let mt = unix_to_ntfs_time(child_node.mtime);
            let ct = unix_to_ntfs_time(child_node.ctime);
            let at = unix_to_ntfs_time(child_node.atime);

            let (alloc_sz, data_sz, fattrs) = match &child_node.kind {
                FsNodeKind::Dir { .. } => (
                    0,
                    0,
                    FILE_ATTR_DIRECTORY | FILE_ATTR_DUP_FILE_NAME_INDEX_PRESENT,
                ),
                FsNodeKind::File {
                    size,
                    inline_data,
                    extents,
                } => {
                    if inline_data.is_some() {
                        (align8(*size as usize) as u64, *size, FILE_ATTR_ARCHIVE)
                    } else {
                        let has_holes = extents.iter().any(|e| e.lcn.is_none());
                        let phys_clusters: u64 =
                            extents.iter().filter(|e| e.lcn.is_some()).map(|e| e.len).sum();
                        let tot_clusters: u64 = extents.iter().map(|e| e.len).sum();
                        let fa = if has_holes {
                            FILE_ATTR_ARCHIVE | FILE_ATTR_SPARSE_FILE
                        } else {
                            FILE_ATTR_ARCHIVE
                        };
                        let asz = if has_holes {
                            phys_clusters * BLOCK_SIZE
                        } else {
                            tot_clusters * BLOCK_SIZE
                        };
                        (asz, *size, fa)
                    }
                }
                FsNodeKind::Symlink => unreachable!(),
            };

            let name_utf16 = str_to_utf16(clean_name);
            let fn_val =
                build_file_name_value(parent_ref, cr, mt, ct, at, alloc_sz, data_sz, fattrs, &name_utf16);

            inode_fn_values
                .entry(*child_ino)
                .or_default()
                .push(fn_val.clone());

            items.push(DirIndexItem {
                child_ref,
                fn_value: fn_val,
                name_utf16,
            });
        }
        dir_index_items.insert(dir_ino, items);
    }

    // Move small-file data to clusters when its resident value and all names
    // would exceed a base record. Update both copies of the filename metadata.
    let mut promoted_files = HashMap::new();
    for &ino in &ordered_ext4_inos {
        let node = scan.nodes.get_mut(&ino).unwrap();
        let FsNodeKind::File { inline_data, extents, .. } = &mut node.kind else {
            continue;
        };
        let Some(bytes) = inline_data.as_ref() else {
            continue;
        };
        let fn_vals = inode_fn_values.get_mut(&ino).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, format!("ext4 file inode {ino} has no name"))
        })?;
        let name_attrs_size: usize = fn_vals.iter().map(|value| resident_attr_size(0, value.len())).sum();
        let record_size = MFT_ATTRS_OFFSET + resident_attr_size(0, STANDARD_INFO_SIZE) + name_attrs_size
            + resident_attr_size(0, bytes.len()) + MFT_END_ATTR_SIZE;
        if record_size <= MFT_RECORD_SIZE || bytes.is_empty() {
            continue;
        }

        let cluster_count = bytes.len().div_ceil(CLUSTER_SIZE) as u64;
        let runs = writer.alloc_runs(cluster_count, false)?;
        writer.write_runs(&runs, bytes)?;
        for run in &runs {
            scan.data_map.set_range(run.lcn.unwrap(), run.len);
        }
        *inline_data = None;
        *extents = runs;

        let allocated_size = cluster_count * BLOCK_SIZE;
        for value in fn_vals {
            put_u64(value, 0x28, allocated_size);
        }
        let (mft_no, seq) = ext4_to_mft[&ino];
        promoted_files.insert(make_mft_ref(mft_no, seq), allocated_size);
    }
    for item in dir_index_items.values_mut().flatten() {
        if let Some(&allocated_size) = promoted_files.get(&item.child_ref) {
            put_u64(&mut item.fn_value, 0x28, allocated_size);
        }
    }

    // 6. Build MFT records for all user files (with zero-copy runlists & $ATTRIBUTE_LIST when fragmented)
    let mut files_converted = 0usize;
    let mut dirs_converted = 0usize;
    let mut hardlinks_preserved = 0usize;
    let mut fragmented_attrlist_files = 0usize;
    let mut sparse_files = 0usize;

    let i30_name = str_to_utf16("$I30");

    for &ino in &ordered_ext4_inos {
        let Some(&(mft_no, seq)) = ext4_to_mft.get(&ino) else {
            continue;
        };
        let node = &scan.nodes[&ino];
        let cr = unix_to_ntfs_time(node.crtime);
        let mt = unix_to_ntfs_time(node.mtime);
        let ct = unix_to_ntfs_time(node.ctime);
        let at = unix_to_ntfs_time(node.atime);

        match &node.kind {
            FsNodeKind::File {
                size,
                inline_data,
                extents,
            } => {
                files_converted += 1;
                let fn_vals = inode_fn_values.get(&ino).cloned().unwrap_or_default();
                if fn_vals.len() > 1 {
                    hardlinks_preserved += fn_vals.len() - 1;
                }
                let link_count = fn_vals.len().max(1) as u16;

                let has_holes = inline_data.is_none() && extents.iter().any(|e| e.lcn.is_none());
                if has_holes {
                    sparse_files += 1;
                }
                let si_fattrs = if has_holes {
                    FILE_ATTR_ARCHIVE | FILE_ATTR_SPARSE_FILE
                } else {
                    FILE_ATTR_ARCHIVE
                };
                let si_attr = build_resident_attr(
                    AT_STANDARD_INFORMATION,
                    &[],
                    0,
                    0,
                    &build_standard_info(cr, mt, ct, at, si_fattrs),
                );
                let mut fn_attrs = Vec::with_capacity(fn_vals.len());
                let mut next_aid = 1u16;
                for fv in &fn_vals {
                    fn_attrs.push(build_resident_attr(AT_FILE_NAME, &[], 0, next_aid, fv));
                    next_aid += 1;
                }

                let base_overhead = MFT_ATTRS_OFFSET
                    + si_attr.len()
                    + fn_attrs.iter().map(|a| a.len()).sum::<usize>()
                    + MFT_END_ATTR_SIZE;

                if let Some(bytes) = inline_data {
                    let data_attr = build_resident_attr(AT_DATA, &[], 0, next_aid, bytes);
                    next_aid += 1;
                    let mut attrs = vec![si_attr];
                    attrs.extend(fn_attrs);
                    attrs.push(data_attr);
                    mft_records[mft_no as usize] = assemble_mft_record(
                        mft_no,
                        seq,
                        link_count,
                        MFT_REC_IN_USE,
                        0,
                        next_aid,
                        &attrs,
                    )
                    .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
                } else {
                    let tot_clusters: u64 = extents.iter().map(|e| e.len).sum();
                    let phys_clusters: u64 =
                        extents.iter().filter(|e| e.lcn.is_some()).map(|e| e.len).sum();
                    let allocated_size = tot_clusters * BLOCK_SIZE;
                    let aflags = if has_holes { ATTR_IS_SPARSE } else { 0 };
                    let comp_sz = if has_holes {
                        Some(phys_clusters * BLOCK_SIZE)
                    } else {
                        None
                    };
                    let mp = encode_runlist(extents);
                    let data_attr = build_non_resident_attr(
                        AT_DATA,
                        &[],
                        aflags,
                        next_aid,
                        0,
                        (tot_clusters as i64) - 1,
                        allocated_size,
                        *size,
                        *size,
                        comp_sz,
                        &mp,
                    );

                    if base_overhead + data_attr.len() <= MFT_RECORD_SIZE {
                        // Fast path: fits directly in base MFT record!
                        next_aid += 1;
                        let mut attrs = vec![si_attr];
                        attrs.extend(fn_attrs);
                        attrs.push(data_attr);
                        mft_records[mft_no as usize] = assemble_mft_record(
                            mft_no,
                            seq,
                            link_count,
                            MFT_REC_IN_USE,
                            0,
                            next_aid,
                            &attrs,
                        )
                        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
                    } else {
                        // Fragmented file: split $DATA across extension MFT records + $ATTRIBUTE_LIST
                        fragmented_attrlist_files += 1;
                        let base_ref = make_mft_ref(mft_no, seq);
                        let chunks = split_runlist_chunks(extents, 520);

                        let mut attrlist_val = Vec::new();
                        // 0x10 $STANDARD_INFORMATION in base record
                        attrlist_val.extend_from_slice(&build_attrlist_entry(
                            AT_STANDARD_INFORMATION,
                            &[],
                            0,
                            base_ref,
                            0,
                        ));
                        // 0x30 $FILE_NAME(s) in base record
                        for (idx, _) in fn_attrs.iter().enumerate() {
                            attrlist_val.extend_from_slice(&build_attrlist_entry(
                                AT_FILE_NAME,
                                &[],
                                0,
                                base_ref,
                                (1 + idx) as u16,
                            ));
                        }

                        // Allocate an extension MFT record for each $DATA chunk
                        for (chunk_vcn, chunk_runs) in chunks {
                            let ext_mft_no = mft_records.len() as u64;
                            let ext_ref = make_mft_ref(ext_mft_no, 1);
                            let chunk_clusters: u64 = chunk_runs.iter().map(|r| r.len).sum();
                            let chunk_mp = encode_runlist(&chunk_runs);

                            let ext_data_attr = build_non_resident_attr(
                                AT_DATA,
                                &[],
                                aflags,
                                0,
                                chunk_vcn,
                                (chunk_vcn + chunk_clusters) as i64 - 1,
                                if chunk_vcn == 0 { allocated_size } else { 0 },
                                if chunk_vcn == 0 { *size } else { 0 },
                                if chunk_vcn == 0 { *size } else { 0 },
                                if chunk_vcn == 0 { comp_sz } else { None },
                                &chunk_mp,
                            );
                            let ext_rec = assemble_mft_record(
                                ext_mft_no,
                                1,
                                0,
                                MFT_REC_IN_USE,
                                base_ref,
                                1,
                                &[ext_data_attr],
                            )
                            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
                            mft_records.push(ext_rec);

                            attrlist_val.extend_from_slice(&build_attrlist_entry(
                                AT_DATA,
                                &[],
                                chunk_vcn,
                                ext_ref,
                                0,
                            ));
                        }

                        // Attach $ATTRIBUTE_LIST (resident if fits, else non-resident in free clusters)
                        let al_aid = next_aid;
                        next_aid += 1;
                        let al_attr = if base_overhead + 32 + align8(attrlist_val.len()) <= MFT_RECORD_SIZE {
                            build_resident_attr(AT_ATTRIBUTE_LIST, &[], 0, al_aid, &attrlist_val)
                        } else {
                            let al_runs = writer.alloc_and_write(&attrlist_val)?;
                            let al_clusters: u64 = al_runs.iter().map(|r| r.len).sum();
                            let al_mp = encode_runlist(&al_runs);
                            build_non_resident_attr(
                                AT_ATTRIBUTE_LIST,
                                &[],
                                0,
                                al_aid,
                                0,
                                al_clusters as i64 - 1,
                                al_clusters * BLOCK_SIZE,
                                attrlist_val.len() as u64,
                                attrlist_val.len() as u64,
                                None,
                                &al_mp,
                            )
                        };

                        let mut attrs = vec![si_attr, al_attr];
                        attrs.extend(fn_attrs);
                        mft_records[mft_no as usize] = assemble_mft_record(
                            mft_no,
                            seq,
                            link_count,
                            MFT_REC_IN_USE,
                            0,
                            next_aid,
                            &attrs,
                        )
                        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
                    }
                }
            }

            FsNodeKind::Dir { .. } => {
                dirs_converted += 1;
                let items = dir_index_items.remove(&ino).unwrap_or_default();

                let (mut attrs, mut next_aid, link_count) = if ino == EXT4_ROOT_INO {
                    let max_id = root_base_attrs
                        .iter()
                        .map(|a| get_u16(a, 14))
                        .max()
                        .unwrap_or(2);
                    (root_base_attrs.clone(), max_id + 1, 1u16)
                } else {
                    let si_attr = build_resident_attr(
                        AT_STANDARD_INFORMATION,
                        &[],
                        0,
                        0,
                        &build_standard_info(cr, mt, ct, at, FILE_ATTR_DIRECTORY),
                    );
                    let fn_vals = inode_fn_values.get(&ino).cloned().unwrap_or_default();
                    let mut a = vec![si_attr];
                    let mut nid = 1u16;
                    for fv in &fn_vals {
                        a.push(build_resident_attr(AT_FILE_NAME, &[], 0, nid, fv));
                        nid += 1;
                    }
                    (a, nid, fn_vals.len().max(1) as u16)
                };

                let base_used = MFT_ATTRS_OFFSET + attrs.iter().map(|a| a.len()).sum::<usize>();
                // Reserve generous room for $INDEX_ALLOCATION + $BITMAP + AT_END
                let max_root_bytes = MFT_RECORD_SIZE
                    .saturating_sub(base_used + 32 + 32 + 128 + 64 + 16)
                    .max(96);

                let built = build_i30_index(items, &tmpl.upcase, max_root_bytes);

                let ir_attr =
                    build_resident_attr(AT_INDEX_ROOT, &i30_name, 0, next_aid, &built.index_root_val);
                next_aid += 1;
                attrs.push(ir_attr);

                if !built.indx_blocks.is_empty() {
                    let mut ia_flat = Vec::with_capacity(built.indx_blocks.len() * CLUSTER_SIZE);
                    for blk in &built.indx_blocks {
                        ia_flat.extend_from_slice(blk);
                    }
                    let ia_runs = writer.alloc_and_write(&ia_flat)?;
                    let ia_clusters = built.indx_blocks.len() as u64;
                    let ia_mp = encode_runlist(&ia_runs);
                    let ia_attr = build_non_resident_attr(
                        AT_INDEX_ALLOCATION,
                        &i30_name,
                        0,
                        next_aid,
                        0,
                        ia_clusters as i64 - 1,
                        ia_clusters * BLOCK_SIZE,
                        ia_clusters * BLOCK_SIZE,
                        ia_clusters * BLOCK_SIZE,
                        None,
                        &ia_mp,
                    );
                    next_aid += 1;
                    attrs.push(ia_attr);

                    let bmp_attr = if built.bitmap_bytes.len() <= 64 {
                        build_resident_attr(AT_BITMAP, &i30_name, 0, next_aid, &built.bitmap_bytes)
                    } else {
                        let bmp_runs = writer.alloc_and_write(&built.bitmap_bytes)?;
                        let bmp_clusters: u64 = bmp_runs.iter().map(|r| r.len).sum();
                        let bmp_mp = encode_runlist(&bmp_runs);
                        build_non_resident_attr(
                            AT_BITMAP,
                            &i30_name,
                            0,
                            next_aid,
                            0,
                            bmp_clusters as i64 - 1,
                            bmp_clusters * BLOCK_SIZE,
                            built.bitmap_bytes.len() as u64,
                            built.bitmap_bytes.len() as u64,
                            None,
                            &bmp_mp,
                        )
                    };
                    next_aid += 1;
                    attrs.push(bmp_attr);
                }

                // Sort attributes by ascending attribute type (required by NTFS!)
                attrs.sort_by_key(|a| get_u32(a, 0));

                mft_records[mft_no as usize] = assemble_mft_record(
                    mft_no,
                    seq,
                    link_count,
                    MFT_REC_IN_USE | MFT_REC_IS_DIRECTORY,
                    0,
                    next_aid,
                    &attrs,
                )
                .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
            }

            FsNodeKind::Symlink => {}
        }
    }

    // 7. Finalize $MFT (0), $MFTMirr (1), and $Bitmap (6)
    // Pad MFT record count to multiple of 4 (exact cluster boundary = 4096 B)
    while mft_records.len() % 4 != 0 {
        // The initialized MFT range includes these free records.
        let record = assemble_mft_record(mft_records.len() as u64, 0, 0, 0, 0, 0, &[])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        mft_records.push(record);
    }
    let total_mft_recs = mft_records.len();
    let mft_data_bytes = (total_mft_recs * MFT_RECORD_SIZE) as u64;
    let mft_clusters_needed = (total_mft_recs / 4) as u64;

    // Allocate $MFT clusters
    let mft_runs = writer.alloc_runs(mft_clusters_needed, true)?;
    let mft_lcn = mft_runs[0].lcn.unwrap();

    // Build and allocate $MFT:$BITMAP
    let mft_bmp_data_len = align8((total_mft_recs + 7) / 8).max(8);
    let mut mft_bmp = vec![0u8; mft_bmp_data_len];
    for (idx, rec) in mft_records.iter().enumerate() {
        let in_use = &rec[0..4] == b"FILE" && (get_u16(rec, 0x16) & MFT_REC_IN_USE) != 0;
        if in_use {
            mft_bmp[idx >> 3] |= 1u8 << (idx & 7);
        }
    }
    let mft_bmp_runs = writer.alloc_and_write(&mft_bmp)?;
    let mft_bmp_clusters: u64 = mft_bmp_runs.iter().map(|r| r.len).sum();

    // Allocate 1 cluster for $MFTMirr
    let mftmirr_runs = writer.alloc_runs(1, true)?;
    let mftmirr_lcn = mftmirr_runs[0].lcn.unwrap();

    // Allocate clusters for volume $Bitmap (MFT 6)
    let vol_bmp_data_len = align8(((volume_clusters + 7) / 8) as usize);
    let vol_bmp_clusters = ((vol_bmp_data_len + CLUSTER_SIZE - 1) / CLUSTER_SIZE) as u64;
    let vol_bmp_runs = writer.alloc_runs(vol_bmp_clusters, true)?;

    // Rewrite MFT record 0 ($MFT)
    {
        let old_attrs = parse_mft_attrs(&mft_records[0]);
        let mut new_attrs = Vec::new();
        for a in old_attrs {
            let atype = get_u32(&a, 0);
            if atype == AT_DATA && a[9] == 0 {
                let mp = encode_runlist(&mft_runs);
                let aid = get_u16(&a, 14);
                new_attrs.push(build_non_resident_attr(
                    AT_DATA,
                    &[],
                    0,
                    aid,
                    0,
                    mft_clusters_needed as i64 - 1,
                    mft_data_bytes,
                    mft_data_bytes,
                    mft_data_bytes,
                    None,
                    &mp,
                ));
            } else if atype == AT_BITMAP && a[9] == 0 {
                let mp = encode_runlist(&mft_bmp_runs);
                let aid = get_u16(&a, 14);
                new_attrs.push(build_non_resident_attr(
                    AT_BITMAP,
                    &[],
                    0,
                    aid,
                    0,
                    mft_bmp_clusters as i64 - 1,
                    mft_bmp_clusters * BLOCK_SIZE,
                    mft_bmp_data_len as u64,
                    mft_bmp_data_len as u64,
                    None,
                    &mp,
                ));
            } else {
                new_attrs.push(a);
            }
        }
        let next_aid = get_u16(&mft_records[0], 0x28);
        mft_records[0] = assemble_mft_record(0, 1, 1, MFT_REC_IN_USE, 0, next_aid, &new_attrs)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    }

    // Rewrite MFT record 1 ($MFTMirr)
    {
        let old_attrs = parse_mft_attrs(&mft_records[1]);
        let mut new_attrs = Vec::new();
        for a in old_attrs {
            if get_u32(&a, 0) == AT_DATA && a[9] == 0 {
                let mp = encode_runlist(&mftmirr_runs);
                let aid = get_u16(&a, 14);
                new_attrs.push(build_non_resident_attr(
                    AT_DATA,
                    &[],
                    0,
                    aid,
                    0,
                    0,
                    BLOCK_SIZE,
                    BLOCK_SIZE,
                    BLOCK_SIZE,
                    None,
                    &mp,
                ));
            } else {
                new_attrs.push(a);
            }
        }
        let next_aid = get_u16(&mft_records[1], 0x28);
        mft_records[1] = assemble_mft_record(1, 1, 1, MFT_REC_IN_USE, 0, next_aid, &new_attrs)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    }

    // Rewrite MFT record 6 ($Bitmap)
    {
        let old_attrs = parse_mft_attrs(&mft_records[6]);
        let mut new_attrs = Vec::new();
        for a in old_attrs {
            if get_u32(&a, 0) == AT_DATA && a[9] == 0 {
                let mp = encode_runlist(&vol_bmp_runs);
                let aid = get_u16(&a, 14);
                new_attrs.push(build_non_resident_attr(
                    AT_DATA,
                    &[],
                    0,
                    aid,
                    0,
                    vol_bmp_clusters as i64 - 1,
                    vol_bmp_clusters * BLOCK_SIZE,
                    vol_bmp_data_len as u64,
                    vol_bmp_data_len as u64,
                    None,
                    &mp,
                ));
            } else {
                new_attrs.push(a);
            }
        }
        let seq = get_u16(&mft_records[6], 0x10);
        let next_aid = get_u16(&mft_records[6], 0x28);
        mft_records[6] = assemble_mft_record(6, seq, 1, MFT_REC_IN_USE, 0, next_aid, &new_attrs)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    }

    // 8. Build final volume $Bitmap: ONLY (user data + NTFS metadata + $Boot clusters 0..1) = 1;
    //    all old ext4 metadata becomes FREE (0)!
    let mut final_bmp = BitSet::new(volume_clusters);
    final_bmp.set(0);
    final_bmp.set(1);
    let mut user_data_clusters = 0u64;
    for c in 0..volume_clusters {
        if scan.data_map.get(c) {
            final_bmp.set(c);
            user_data_clusters += 1;
        }
        if writer.ntfs_meta_map.get(c) {
            final_bmp.set(c);
        }
    }
    let vol_bmp_bytes = final_bmp.to_ntfs_bitmap_bytes((vol_bmp_clusters * BLOCK_SIZE) as usize);
    writer.write_runs(&vol_bmp_runs, &vol_bmp_bytes)?;

    // 9. Apply USA fixups to all MFT records, then write $MFT and $MFTMirr
    let mut mft_flat = Vec::with_capacity(mft_data_bytes as usize);
    for rec in &mut mft_records {
        if &rec[0..4] == b"FILE" {
            apply_usa_fixups(rec, 1);
        }
        mft_flat.extend_from_slice(rec);
    }
    writer.write_runs(&mft_runs, &mft_flat)?;
    writer.write_runs(&mftmirr_runs, &mft_flat[0..CLUSTER_SIZE])?;

    // Update shadow $Boot with final MFT & MFTMirr LCNs
    put_u64(&mut tmpl.boot_clusters, 0x30, mft_lcn);
    put_u64(&mut tmpl.boot_clusters, 0x38, mftmirr_lcn);

    if !dry_run {
        // Flush the staged NTFS data and metadata before writing either boot record.
        target_file.sync_all()?;

        // Both boot records are separate writes and an interruption can leave an incomplete conversion.
        // 1. Write Backup Boot Sector at very last 512 bytes of partition
        write_all_at(
            target_file,
            scan.dev_bytes - 512,
            &tmpl.boot_clusters[0..512],
        )?;
        // 2. Write Primary $Boot (8 KiB) at offset 0
        write_all_at(target_file, 0, &tmpl.boot_clusters)?;

        // 3. Scrub ext4 backup superblock magic (0xEF53 at +0x38) strictly on FREE clusters
        let zero2 = [0u8; 2];
        for &sb_blk in &scan.backup_superblocks {
            if sb_blk >= 2 && sb_blk < volume_clusters && !final_bmp.get(sb_blk) {
                let _ = write_all_at(target_file, sb_blk * BLOCK_SIZE + 0x38, &zero2);
            }
        }
        target_file.sync_all()?;
    }

    let used_after = final_bmp.count_ones();
    let ntfs_meta_clusters = writer.ntfs_meta_map.count_ones();

    Ok(ConversionReport {
        files_converted,
        dirs_converted,
        hardlinks_preserved,
        symlinks_skipped,
        fragmented_attrlist_files,
        sparse_files,
        evacuated_clusters,
        total_mft_records: total_mft_recs,
        ntfs_meta_clusters,
        user_data_clusters,
        free_clusters_after: volume_clusters.saturating_sub(used_after),
        total_clusters: volume_clusters,
        pre_commit_bytes_written: writer.bytes_written,
        renames: all_renames,
        committed: !dry_run,
    })
}
