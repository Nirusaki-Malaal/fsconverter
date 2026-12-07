#![forbid(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;

use crate::filesystems::ext4::ExtentRun;
use super::format::{
    decode_runlist, extract_fn_utf16, get_u16, get_u32, get_u64, parse_mft_attrs, undo_usa_fixups,
    DirIndexItem, UpCaseTable, AT_DATA, AT_INDEX_ALLOCATION, AT_INDEX_ROOT, CLUSTER_SIZE,
    MFT_RECORD_SIZE,
};

pub struct NtfsTemplate {
    _temp_dir: tempfile::TempDir,
    pub file: File,
    /// First 8192 bytes ($Boot: clusters 0 and 1).
    pub boot_clusters: [u8; 8192],
    pub volume_clusters: u64,
    /// Un-fixupped initial MFT records (0..nr_recs, typically 27).
    pub mft_records: Vec<[u8; MFT_RECORD_SIZE]>,
    /// Canonical 128 KiB `$UpCase` table.
    pub upcase: UpCaseTable,
    /// The 11 system entries in root directory (MFT 5): `$MFT`, `$LogFile`, etc.
    pub root_system_entries: Vec<DirIndexItem>,
}

fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = file.read_at(&mut buf[done..], offset + done as u64)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("template EOF at offset {}", offset + done as u64),
            ));
        }
        done += n;
    }
    Ok(())
}

fn read_runs_to_vec(file: &File, runs: &[ExtentRun], data_size: usize) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; data_size];
    let mut pos = 0usize;
    let mut blk = [0u8; CLUSTER_SIZE];
    for run in runs {
        for i in 0..run.len {
            if pos >= data_size {
                return Ok(out);
            }
            let take = (data_size - pos).min(CLUSTER_SIZE);
            if let Some(lcn) = run.lcn {
                read_exact_at(file, (lcn + i) * CLUSTER_SIZE as u64, &mut blk)?;
                out[pos..pos + take].copy_from_slice(&blk[..take]);
            }
            pos += take;
        }
    }
    Ok(out)
}

fn parse_index_entries_from_slice(slice: &[u8], out: &mut Vec<DirIndexItem>) {
    let mut ofs = 0usize;
    while ofs + 16 <= slice.len() {
        let child_ref = get_u64(slice, ofs);
        let entry_len = get_u16(slice, ofs + 8) as usize;
        let key_len = get_u16(slice, ofs + 10) as usize;
        let flags = get_u16(slice, ofs + 12);
        if entry_len < 16 || ofs + entry_len > slice.len() {
            break;
        }
        if (flags & 0x0002) != 0 {
            // INDEX_ENTRY_END
            break;
        }
        if key_len >= 66 && ofs + 16 + key_len <= slice.len() {
            let fn_value = slice[ofs + 16..ofs + 16 + key_len].to_vec();
            let name_utf16 = extract_fn_utf16(&fn_value);
            out.push(DirIndexItem {
                child_ref,
                fn_value,
                name_utf16,
            });
        }
        ofs += entry_len;
    }
}

impl NtfsTemplate {
    /// Generate a sparse `mkfs.ntfs` template of exact byte size `dev_bytes` in `temp_dir`
    /// and parse its canonical NTFS 3.1 system structures.
    pub fn generate(
        dev_bytes: u64,
        label: &str,
        part_start_sector: u64,
        temp_dir: &Path,
    ) -> io::Result<Self> {
        let temp_dir = tempfile::Builder::new()
            .prefix("ext4-to-ntfs-")
            .tempdir_in(temp_dir.canonicalize()?)?;
        let path = temp_dir.path().join("template.img");
        File::create(&path)?.set_len(dev_bytes)?;

        let mut cmd = Command::new("mkfs.ntfs");
        cmd.arg("-Q")
            .arg("-F")
            .arg("-c")
            .arg("4096")
            .arg("-p")
            .arg(part_start_sector.to_string())
            .arg("-S")
            .arg("63")
            .arg("-H")
            .arg("255");
        if !label.is_empty() {
            cmd.arg("-L").arg(label);
        }
        cmd.arg(&path);
        let status = cmd.output()?;
        if !status.status.success() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!(
                    "mkfs.ntfs failed: {}",
                    String::from_utf8_lossy(&status.stderr)
                ),
            ));
        }

        let file = File::open(&path)?;
        let mut boot_clusters = [0u8; 8192];
        read_exact_at(&file, 0, &mut boot_clusters)?;

        let bps = get_u16(&boot_clusters, 0x0B) as u64;
        let spc = boot_clusters[0x0D] as u64;
        if bps * spc != CLUSTER_SIZE as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected template cluster size {}", bps * spc),
            ));
        }
        let total_sectors = get_u64(&boot_clusters, 0x28);
        let volume_clusters = total_sectors / spc;
        let mft_lcn = get_u64(&boot_clusters, 0x30);

        // Read MFT record 0 to determine how many initial MFT records exist
        let mut rec0 = [0u8; MFT_RECORD_SIZE];
        read_exact_at(&file, mft_lcn * CLUSTER_SIZE as u64, &mut rec0)?;
        undo_usa_fixups(&mut rec0)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        let rec0_attrs = parse_mft_attrs(&rec0);
        let mft_data_attr = rec0_attrs
            .iter()
            .find(|a| get_u32(a, 0) == AT_DATA && a[9] == 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "template $MFT has no $DATA"))?;
        let mft_data_size = get_u64(mft_data_attr, 48) as usize;
        let mft_mp_ofs = get_u16(mft_data_attr, 32) as usize;
        let mft_runs = decode_runlist(&mft_data_attr[mft_mp_ofs..])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        let mft_raw = read_runs_to_vec(&file, &mft_runs, mft_data_size)?;
        let nr_recs = mft_data_size / MFT_RECORD_SIZE;
        let mut mft_records = Vec::with_capacity(nr_recs);
        for i in 0..nr_recs {
            let mut rec = [0u8; MFT_RECORD_SIZE];
            rec.copy_from_slice(&mft_raw[i * MFT_RECORD_SIZE..(i + 1) * MFT_RECORD_SIZE]);
            if &rec[0..4] == b"FILE" {
                undo_usa_fixups(&mut rec)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            }
            mft_records.push(rec);
        }

        // Extract $UpCase from MFT record 10
        let upcase_attrs = parse_mft_attrs(&mft_records[10]);
        let upcase_attr = upcase_attrs
            .iter()
            .find(|a| get_u32(a, 0) == AT_DATA && a[9] == 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "template $UpCase has no $DATA"))?;
        let upcase_bytes = if upcase_attr[8] == 1 {
            let dsz = get_u64(upcase_attr, 48) as usize;
            let mp_ofs = get_u16(upcase_attr, 32) as usize;
            let runs = decode_runlist(&upcase_attr[mp_ofs..])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            read_runs_to_vec(&file, &runs, dsz)?
        } else {
            let vlen = get_u32(upcase_attr, 16) as usize;
            let vofs = get_u16(upcase_attr, 20) as usize;
            upcase_attr[vofs..vofs + vlen].to_vec()
        };
        let upcase = UpCaseTable::from_bytes(&upcase_bytes);

        // Extract all system directory entries from MFT record 5 (root `.`)
        let mut root_system_entries = Vec::new();
        let root_attrs = parse_mft_attrs(&mft_records[5]);
        for a in &root_attrs {
            let atype = get_u32(a, 0);
            if atype == AT_INDEX_ROOT {
                let vlen = get_u32(a, 16) as usize;
                let vofs = get_u16(a, 20) as usize;
                let ir_val = &a[vofs..vofs + vlen];
                if ir_val.len() >= 32 {
                    let entries_ofs = get_u32(ir_val, 16) as usize;
                    let idx_len = get_u32(ir_val, 20) as usize;
                    let start = 16 + entries_ofs;
                    let end = (16 + idx_len).min(ir_val.len());
                    if start < end {
                        parse_index_entries_from_slice(&ir_val[start..end], &mut root_system_entries);
                    }
                }
            } else if atype == AT_INDEX_ALLOCATION && a[8] == 1 {
                let dsz = get_u64(a, 48) as usize;
                let mp_ofs = get_u16(a, 32) as usize;
                let runs = decode_runlist(&a[mp_ofs..])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let ia_bytes = read_runs_to_vec(&file, &runs, dsz)?;
                let nblks = ia_bytes.len() / CLUSTER_SIZE;
                for b in 0..nblks {
                    let mut blk = [0u8; CLUSTER_SIZE];
                    blk.copy_from_slice(&ia_bytes[b * CLUSTER_SIZE..(b + 1) * CLUSTER_SIZE]);
                    if &blk[0..4] != b"INDX" {
                        continue;
                    }
                    undo_usa_fixups(&mut blk)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    let entries_ofs = get_u32(&blk, 24) as usize;
                    let idx_len = get_u32(&blk, 28) as usize;
                    let start = 24 + entries_ofs;
                    let end = (24 + idx_len).min(CLUSTER_SIZE);
                    if start < end {
                        parse_index_entries_from_slice(&blk[start..end], &mut root_system_entries);
                    }
                }
            }
        }

        Ok(Self {
            _temp_dir: temp_dir,
            file,
            boot_clusters,
            volume_clusters,
            mft_records,
            upcase,
            root_system_entries,
        })
    }
}
