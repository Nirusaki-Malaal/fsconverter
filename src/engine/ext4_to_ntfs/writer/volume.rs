use std::fs::File;
use std::io;

use crate::image::bitmap::BitSet;
use crate::filesystems::ext4::{Ext4ScanResult, BLOCK_SIZE};
use super::super::format::{
    align8, apply_usa_fixups, assemble_mft_record, build_non_resident_attr, encode_runlist,
    get_u16, get_u32, parse_mft_attrs, put_u64, AT_BITMAP, AT_DATA, CLUSTER_SIZE, MFT_RECORD_SIZE,
    MFT_REC_IN_USE,
};
use super::super::template::NtfsTemplate;

use super::disk::{write_all_at, SafeDiskWriter};

pub(super) struct VolumeStats {
    pub(super) mft_records: usize,
    pub(super) user_clusters: u64,
    pub(super) free_clusters: u64,
    pub(super) metadata_clusters: u64,
}

pub(super) fn finish_volume(
    target_file: &File,
    scan: &Ext4ScanResult,
    tmpl: &mut NtfsTemplate,
    mft_records: &mut Vec<[u8; MFT_RECORD_SIZE]>,
    writer: &mut SafeDiskWriter<'_>,
    dry_run: bool,
) -> io::Result<VolumeStats> {
    let volume_clusters = tmpl.volume_clusters;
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
    for rec in &mut *mft_records {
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

        // The public image stays in place while these writes complete on the staged copy.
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
                write_all_at(target_file, sb_blk * BLOCK_SIZE + 0x38, &zero2)?;
            }
        }
        target_file.sync_all()?;
    }

    let used_after = final_bmp.count_ones();
    let ntfs_meta_clusters = writer.ntfs_meta_map.count_ones();

    Ok(VolumeStats {
        mft_records: total_mft_recs,
        user_clusters: user_data_clusters,
        free_clusters: volume_clusters.saturating_sub(used_after),
        metadata_clusters: ntfs_meta_clusters,
    })
}
