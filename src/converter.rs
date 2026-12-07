#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::Path;

use crate::ext4::{Ext4ScanResult, FsNodeKind};
use crate::ntfs_format::{
    assemble_mft_record, decode_runlist, encode_runlist, get_u16, get_u32, parse_mft_attrs,
    rewrite_attr_mapping_pairs, AT_BITMAP, AT_INDEX_ALLOCATION, AT_INDEX_ROOT, MFT_RECORD_SIZE,
};
use crate::ntfs_template::NtfsTemplate;

mod directory;
mod disk;
mod file_record;
mod names;
mod volume;

use disk::{evacuate_reserved_clusters, SafeDiskWriter};

const EXT4_ROOT_INO: u32 = 2;
const NTFS_ROOT_MFT: u64 = 5;
const NTFS_ROOT_SEQ: u16 = 5;

pub struct ConversionReport {
    pub verification: HashMap<u32, Vec<(String, u32)>>,
    pub files_converted: usize,
    pub dirs_converted: usize,
    pub hardlinks_preserved: usize,
    pub symlinks_skipped: usize,
    pub special_files_skipped: usize,
    pub fragmented_attrlist_files: usize,
    pub sparse_files: usize,
    pub evacuated_clusters: usize,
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
    mut scan: Ext4ScanResult,
    label: &str,
    part_start_sector: u64,
    temp_dir: &Path,
    dry_run: bool,
    verify: bool,
) -> io::Result<ConversionReport> {
    let effective_label = if !label.is_empty() {
        label.to_string()
    } else if !scan.superblock.volume_label.is_empty() {
        scan.superblock.volume_label.clone()
    } else {
        "NTFS".to_string()
    };

    // 1. Generate canonical NTFS 3.1 system template in sparse temp file
    let mut tmpl = NtfsTemplate::generate(
        scan.dev_bytes,
        &effective_label,
        part_start_sector,
        temp_dir,
    )?;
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
            mft_records[rec_idx] =
                assemble_mft_record(rec_idx as u64, seq, links, flags, 0, next_aid, &new_attrs)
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

    let mut entries =
        names::build_directory_entries(&scan, &ordered_ext4_inos, &ext4_to_mft, &tmpl, verify)?;
    let windows_long_paths = names::audit_path_lengths(&entries, &ext4_to_mft)?;
    names::promote_small_files(
        &mut scan,
        &ordered_ext4_inos,
        &ext4_to_mft,
        &mut entries,
        &mut writer,
    )?;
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
        evacuated_clusters,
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
