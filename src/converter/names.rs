use std::collections::{HashMap, HashSet};
use std::io;

use crate::ext4::{Ext4ScanResult, FsNodeKind, BLOCK_SIZE};
use crate::ntfs_format::{
    align8, build_file_name_value, make_mft_ref, put_u64, resident_attr_size, str_to_utf16,
    unix_to_ntfs_time, DirIndexItem, CLUSTER_SIZE, FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY,
    FILE_ATTR_DUP_FILE_NAME_INDEX_PRESENT, FILE_ATTR_SPARSE_FILE, MFT_ATTRS_OFFSET,
    MFT_END_ATTR_SIZE, MFT_RECORD_SIZE, STANDARD_INFO_SIZE,
};
use crate::ntfs_template::NtfsTemplate;
use crate::windows_names::sanitize_dir_names;

use super::{disk::SafeDiskWriter, EXT4_ROOT_INO};

pub(super) struct DirectoryEntries {
    pub(super) renames: Vec<(String, String)>,
    pub(super) filenames: HashMap<u32, Vec<Vec<u8>>>,
    pub(super) indexes: HashMap<u32, Vec<DirIndexItem>>,
}

pub(super) fn build_directory_entries(
    scan: &Ext4ScanResult,
    ordered_ext4_inos: &[u32],
    ext4_to_mft: &HashMap<u32, (u64, u16)>,
    tmpl: &NtfsTemplate,
) -> DirectoryEntries {
    let mut root_reserved: HashSet<Vec<u16>> = HashSet::new();
    for sys_item in &tmpl.root_system_entries {
        root_reserved.insert(tmpl.upcase.fold_utf16(&sys_item.name_utf16));
    }

    let mut all_renames: Vec<(String, String)> = Vec::new();
    // Map: ext4_ino -> Vec<fn_value> (supports hard links: multiple $FILE_NAME attrs!)
    let mut inode_fn_values: HashMap<u32, Vec<Vec<u8>>> = HashMap::new();
    // Map: dir_ext4_ino -> Vec<DirIndexItem>
    let mut dir_index_items: HashMap<u32, Vec<DirIndexItem>> = HashMap::new();

    for &dir_ino in ordered_ext4_inos {
        let FsNodeKind::Dir { ref children } = scan.nodes[&dir_ino].kind else {
            continue;
        };
        let (parent_mft, parent_seq) = ext4_to_mft[&dir_ino];
        let parent_ref = make_mft_ref(parent_mft, parent_seq);

        // Filter to convertible children (dirs & files)
        let mut valid_children: Vec<(String, u32)> = children
            .iter()
            .filter(|(_, cino)| ext4_to_mft.contains_key(cino))
            .cloned()
            .collect();

        valid_children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let raw_names: Vec<String> = valid_children.iter().map(|(n, _)| n.clone()).collect();
        let empty_set = HashSet::new();
        let reserved = if dir_ino == EXT4_ROOT_INO {
            &root_reserved
        } else {
            &empty_set
        };
        let (clean_names, renames) = sanitize_dir_names(&raw_names, &tmpl.upcase, reserved);
        all_renames.extend(renames);

        let mut items = Vec::with_capacity(
            valid_children.len()
                + if dir_ino == EXT4_ROOT_INO {
                    tmpl.root_system_entries.len()
                } else {
                    0
                },
        );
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
                        let phys_clusters: u64 = extents
                            .iter()
                            .filter(|e| e.lcn.is_some())
                            .map(|e| e.len)
                            .sum();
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
            let fn_val = build_file_name_value(
                parent_ref,
                cr,
                mt,
                ct,
                at,
                alloc_sz,
                data_sz,
                fattrs,
                &name_utf16,
            );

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

    DirectoryEntries {
        renames: all_renames,
        filenames: inode_fn_values,
        indexes: dir_index_items,
    }
}

pub(super) fn promote_small_files(
    scan: &mut Ext4ScanResult,
    ordered_ext4_inos: &[u32],
    ext4_to_mft: &HashMap<u32, (u64, u16)>,
    entries: &mut DirectoryEntries,
    writer: &mut SafeDiskWriter<'_>,
) -> io::Result<()> {
    // Move small-file data to clusters when its resident value and all names
    // would exceed a base record. Update both copies of the filename metadata.
    let mut promoted_files = HashMap::new();
    for &ino in ordered_ext4_inos {
        let node = scan.nodes.get_mut(&ino).unwrap();
        let FsNodeKind::File {
            inline_data,
            extents,
            ..
        } = &mut node.kind
        else {
            continue;
        };
        let Some(bytes) = inline_data.as_ref() else {
            continue;
        };
        let fn_vals = entries.filenames.get_mut(&ino).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ext4 file inode {ino} has no name"),
            )
        })?;
        let name_attrs_size: usize = fn_vals
            .iter()
            .map(|value| resident_attr_size(0, value.len()))
            .sum();
        let record_size = MFT_ATTRS_OFFSET
            + resident_attr_size(0, STANDARD_INFO_SIZE)
            + name_attrs_size
            + resident_attr_size(0, bytes.len())
            + MFT_END_ATTR_SIZE;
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
    for item in entries.indexes.values_mut().flatten() {
        if let Some(&allocated_size) = promoted_files.get(&item.child_ref) {
            put_u64(&mut item.fn_value, 0x28, allocated_size);
        }
    }

    Ok(())
}
