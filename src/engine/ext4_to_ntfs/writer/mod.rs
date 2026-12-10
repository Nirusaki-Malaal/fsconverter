#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::Path;

use super::format::{
    assemble_mft_record, build_non_resident_attr, decode_runlist, encode_runlist, get_u16, get_u32,
    get_u64, parse_mft_attrs, put_u64, rewrite_attr_mapping_pairs, AT_BITMAP, AT_DATA,
    AT_FILE_NAME, AT_INDEX_ALLOCATION, AT_INDEX_ROOT, MFT_RECORD_SIZE,
};
use super::template::NtfsTemplate;
use crate::filesystems::ext4::{Ext4ScanResult, FsNodeKind, BLOCK_SIZE};

mod directory;
mod disk;
mod file_record;
mod names;
mod volume;
mod streams;

use disk::SafeDiskWriter;

const EXT4_ROOT_INO: u32 = 2;
const NTFS_ROOT_MFT: u64 = 5;
const NTFS_ROOT_SEQ: u16 = 5;
const NTFS_LOG_MFT: usize = 2;

fn minimum_log_bytes(volume_bytes: u64) -> u64 {
    const MIB: u64 = 1024 * 1024;
    // A conservative minimum based on Windows 11 chkdsk measurements. The
    // one-percent rule for small volumes tapers off on larger volumes.
    (volume_bytes.div_ceil(100))
        .min(4 * MIB + volume_bytes.div_ceil(800))
        .clamp(2 * MIB, 64 * MIB)
        .next_multiple_of(8192)
}

fn resize_logfile_name(value: &mut [u8], size: u64) {
    put_u64(value, 0x28, size);
    put_u64(value, 0x30, size);
}

pub struct ConversionReport {
    pub verification: HashMap<u32, Vec<(String, u32)>>,
    pub files_converted: usize,
    pub dirs_converted: usize,
    pub hardlinks_preserved: usize,
    pub symlinks_skipped: usize,
    pub special_files_skipped: usize,
    pub fragmented_attrlist_files: usize,
    pub sparse_files: usize,
    pub total_mft_records: usize,
    pub ntfs_meta_clusters: u64,
    pub user_data_clusters: u64,
    pub free_clusters_after: u64,
    pub total_clusters: u64,
    pub pre_commit_bytes_written: u64,
    pub rename_count: usize,
    pub renames: Vec<(String, String)>,
    pub windows_long_paths: usize,
    pub committed: bool,
}

pub fn convert_ext4_to_ntfs(
    target_file: &File,
    scan: Ext4ScanResult,
    label: &str,
    part_start_sector: u64,
    temp_dir: &Path,
    dry_run: bool,
    verify: bool,
) -> io::Result<ConversionReport> {
    // 1. Generate canonical NTFS 3.1 system template in sparse temp file
    let mut tmpl = NtfsTemplate::generate(scan.dev_bytes, label, part_start_sector, temp_dir)?;
    let stream_layout = crate::metadata::streams::Layout::scan(&scan)?;
    let volume_clusters = tmpl.volume_clusters;
    super::check_payload_locations(&scan, volume_clusters)?;

    let mut writer = SafeDiskWriter::new(
        target_file,
        dry_run,
        volume_clusters,
        scan.ext4_free_map.clone(),
    );

    // Relocate all template non-resident system attributes into free ext4 space
    //    Skip MFT 0 ($MFT), 1 ($MFTMirr), 6 ($Bitmap), 7 ($Boot), 8 ($BadClust)
    let nr_tmpl = tmpl.mft_records.len();
    let mut mft_records: Vec<[u8; MFT_RECORD_SIZE]> = tmpl.mft_records.clone();
    let mut root_base_attrs: Vec<Vec<u8>> = Vec::new();
    let log_bytes = minimum_log_bytes(volume_clusters * BLOCK_SIZE);

    for rec_idx in 0..nr_tmpl {
        if matches!(rec_idx, 0 | 1 | 6 | 7 | 8) {
            continue;
        }
        if &mft_records[rec_idx][0..4] != b"FILE" {
            continue;
        }
        let attrs = parse_mft_attrs(&mft_records[rec_idx]);
        let grow_log = rec_idx == NTFS_LOG_MFT
            && attrs.iter().any(|attr| {
                get_u32(attr, 0) == AT_DATA
                    && attr[8] == 1
                    && attr[9] == 0
                    && get_u64(attr, 48) < log_bytes
            });
        let mut new_attrs = Vec::with_capacity(attrs.len());
        for mut a in attrs {
            let atype = get_u32(&a, 0);
            if rec_idx == 5 && matches!(atype, AT_INDEX_ROOT | AT_INDEX_ALLOCATION | AT_BITMAP) {
                // Root directory's $I30 index will be rebuilt with merged system + user entries
                continue;
            }
            if grow_log && atype == AT_DATA && a[9] == 0 {
                let clusters = log_bytes / BLOCK_SIZE;
                let runs = writer.alloc_filled(clusters, 0xff)?;
                new_attrs.push(build_non_resident_attr(
                    AT_DATA,
                    &[],
                    0,
                    get_u16(&a, 14),
                    0,
                    clusters as i64 - 1,
                    log_bytes,
                    log_bytes,
                    log_bytes,
                    None,
                    &encode_runlist(&runs),
                ));
            } else if a[8] == 1 {
                // Non-resident attribute -> relocate its clusters into free ext4 space
                let mp_ofs = get_u16(&a, 32) as usize;
                let src_runs = decode_runlist(&a[mp_ofs..])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let dst_runs = writer.alloc_and_stream_from(&tmpl.file, &src_runs)?;
                let new_mp = encode_runlist(&dst_runs);
                new_attrs.push(rewrite_attr_mapping_pairs(&a, &new_mp));
            } else {
                if grow_log && atype == AT_FILE_NAME {
                    let offset = usize::from(get_u16(&a, 20));
                    resize_logfile_name(&mut a[offset..], log_bytes);
                }
                new_attrs.push(a);
            }
        }
        if grow_log {
            for entry in &mut tmpl.root_system_entries {
                if entry.child_ref & 0x0000_ffff_ffff_ffff == NTFS_LOG_MFT as u64 {
                    resize_logfile_name(&mut entry.fn_value, log_bytes);
                }
            }
        }
        if rec_idx == 5 {
            root_base_attrs = new_attrs;
        } else {
            let seq = get_u16(&mft_records[rec_idx], 0x10);
            let links = get_u16(&mft_records[rec_idx], 0x12);
            let flags = get_u16(&mft_records[rec_idx], 0x16);
            let next_aid = get_u16(&mft_records[rec_idx], 0x28);
            mft_records[rec_idx] =
                assemble_mft_record(rec_idx as u64, seq, links, flags, 0, next_aid, &new_attrs)
                    .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        }
    }

    // 4. Assign NTFS MFT numbers to every ext4 directory and regular file
    let mut ext4_to_mft: HashMap<u32, (u64, u16)> = HashMap::new();
    ext4_to_mft.insert(EXT4_ROOT_INO, (NTFS_ROOT_MFT, NTFS_ROOT_SEQ));

    let mut ordered_ext4_inos: Vec<u32> = scan.nodes.keys().filter(|ino| !stream_layout.excluded.contains(ino)).copied().collect();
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

    let entries =
        names::build_directory_entries(&scan, &ordered_ext4_inos, &ext4_to_mft, &tmpl, verify)?;
    let windows_long_paths = names::audit_path_lengths(&entries, &ext4_to_mft)?;
    let names::DirectoryEntries {
        verification,
        rename_count,
        renames: all_renames,
        filenames: inode_fn_values,
        indexes: mut dir_index_items,
    } = entries;

    let mut files_converted = 0;
    let mut dirs_converted = 0;
    let mut hardlinks_preserved = 0;
    let mut fragmented_attrlist_files = 0;
    let mut sparse_files = 0;

    for &ino in &ordered_ext4_inos {
        let Some(&reference) = ext4_to_mft.get(&ino) else {
            continue;
        };
        let node = &scan.nodes[&ino];
        let filenames = inode_fn_values
            .get(&ino)
            .map(Vec::as_slice)
            .unwrap_or_default();
        match &node.kind {
            FsNodeKind::File {
                size,
                inline_data,
                extents,
            } => {
                let file = file_record::FileData {
                    size: *size,
                    inline: inline_data.as_deref(),
                    extents,
                };
                if let Some(named) = stream_layout.streams.get(&ino) {
                    if !crate::adapters::ntfs::accepts_link_count(filenames.len() as u64) { return Err(crate::metadata::streams::invalid()); }
                    let attrs = streams::file_attributes(node,filenames,file);
                    streams::write(&mut writer,&mut mft_records,reference,filenames.len() as u16,super::format::MFT_REC_IN_USE,attrs,named,&scan,&tmpl.upcase)?;
                    files_converted += 1;
                    hardlinks_preserved += filenames.len().saturating_sub(1);
                    continue;
                }
                let result = file_record::write_record(
                    &mut writer,
                    &mut mft_records,
                    reference,
                    node,
                    filenames,
                    file,
                )?;
                files_converted += 1;
                hardlinks_preserved += filenames.len().saturating_sub(1);
                fragmented_attrlist_files += usize::from(result.split_data);
                sparse_files += usize::from(result.sparse);
            }
            FsNodeKind::Dir { .. } => {
                let root_attrs = (ino == EXT4_ROOT_INO).then_some(root_base_attrs.as_slice());
                let items = dir_index_items.remove(&ino).unwrap_or_default();
                mft_records[reference.0 as usize] = directory::build_record(
                    &mut writer,
                    reference,
                    node,
                    root_attrs,
                    filenames,
                    items,
                    &tmpl.upcase,
                )?;
                if let Some(named) = stream_layout.streams.get(&ino) {
                    let record = &mft_records[reference.0 as usize];
                    let attrs = parse_mft_attrs(record);
                    let links = get_u16(record,0x12);
                    let flags = get_u16(record,0x16);
                    streams::write(&mut writer,&mut mft_records,reference,links,flags,attrs,named,&scan,&tmpl.upcase)?;
                }
                dirs_converted += 1;
            }
            FsNodeKind::Symlink => {}
        }
    }

    let stats = volume::finish_volume(
        target_file,
        &scan,
        &mut tmpl,
        &mut mft_records,
        &mut writer,
        dry_run,
    )?;

    Ok(ConversionReport {
        verification,
        files_converted,
        dirs_converted,
        hardlinks_preserved,
        symlinks_skipped,
        special_files_skipped: scan.skipped_special,
        fragmented_attrlist_files,
        sparse_files,
        total_mft_records: stats.mft_records,
        ntfs_meta_clusters: stats.metadata_clusters,
        user_data_clusters: stats.user_clusters,
        free_clusters_after: stats.free_clusters,
        total_clusters: volume_clusters,
        pre_commit_bytes_written: writer.bytes_written,
        rename_count,
        renames: all_renames,
        windows_long_paths,
        committed: !dry_run,
    })
}

#[cfg(test)]
mod tests {
    use super::minimum_log_bytes;

    #[test]
    fn sizes_log_at_windows_small_volume_boundaries() {
        const MIB: u64 = 1024 * 1024;
        assert_eq!(minimum_log_bytes(128 * MIB - 4096), 2 * MIB);
        assert_eq!(minimum_log_bytes(201 * MIB - 4096), 2064 * 1024);
        assert_eq!(minimum_log_bytes(384 * MIB - 4096), 3936 * 1024);
        assert_eq!(minimum_log_bytes(64 * 1024 * MIB - 4096), 64 * MIB);
    }
}
