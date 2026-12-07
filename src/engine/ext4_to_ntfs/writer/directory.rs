use std::io;

use crate::filesystems::ext4::{FsNode, BLOCK_SIZE};
use super::super::format::{
    assemble_mft_record, build_i30_index, build_non_resident_attr, build_resident_attr,
    build_standard_info, encode_runlist, get_u16, get_u32, put_u32, put_u64, str_to_utf16,
    unix_to_ntfs_time, DirIndexItem, UpCaseTable, AT_BITMAP, AT_FILE_NAME, AT_INDEX_ALLOCATION,
    AT_INDEX_ROOT, AT_STANDARD_INFORMATION, CLUSTER_SIZE, FILE_ATTR_DIRECTORY, MFT_ATTRS_OFFSET,
    MFT_RECORD_SIZE, MFT_REC_IN_USE, MFT_REC_IS_DIRECTORY,
};

use super::disk::SafeDiskWriter;

pub(super) fn build_record(
    writer: &mut SafeDiskWriter<'_>,
    reference: (u64, u16),
    node: &FsNode,
    root_attrs: Option<&[Vec<u8>]>,
    fn_vals: &[Vec<u8>],
    items: Vec<DirIndexItem>,
    upcase: &UpCaseTable,
) -> io::Result<[u8; MFT_RECORD_SIZE]> {
    let (mft_no, seq) = reference;
    let cr = unix_to_ntfs_time(node.crtime);
    let mt = unix_to_ntfs_time(node.mtime);
    let ct = unix_to_ntfs_time(node.ctime);
    let at = unix_to_ntfs_time(node.atime);
    let i30_name = str_to_utf16("$I30");
    let (mut attrs, mut next_aid, link_count) = if let Some(root_base_attrs) = root_attrs {
        let max_id = root_base_attrs
            .iter()
            .map(|a| get_u16(a, 14))
            .max()
            .unwrap_or(2);
        let mut attrs = root_base_attrs.to_vec();
        for attr in &mut attrs {
            let times_offset = match get_u32(attr, 0) {
                AT_STANDARD_INFORMATION => 0,
                AT_FILE_NAME => 8,
                _ => continue,
            };
            let value = usize::from(get_u16(attr, 20));
            let flags = get_u32(attr, value + times_offset + 32);
            put_u32(attr, value + times_offset + 32, flags | node.dos_attributes);
            for (i, ticks) in [cr, mt, ct, at].into_iter().enumerate() {
                put_u64(attr, value + times_offset + 8 * i, ticks);
            }
        }
        (attrs, max_id + 1, 1u16)
    } else {
        let si_attr = build_resident_attr(
            AT_STANDARD_INFORMATION,
            &[],
            0,
            0,
            &build_standard_info(cr, mt, ct, at, FILE_ATTR_DIRECTORY | node.dos_attributes),
        );
        let mut a = vec![si_attr];
        let mut nid = 1u16;
        for fv in fn_vals {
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

    let built = build_i30_index(items, upcase, max_root_bytes);

    let ir_attr = build_resident_attr(AT_INDEX_ROOT, &i30_name, 0, next_aid, &built.index_root_val);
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

    assemble_mft_record(
        mft_no,
        seq,
        link_count,
        MFT_REC_IN_USE | MFT_REC_IS_DIRECTORY,
        0,
        next_aid,
        &attrs,
    )
    .map_err(io::Error::other)
}
