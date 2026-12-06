#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::collections::HashSet;

use crate::ext4::ExtentRun;

pub const CLUSTER_SIZE: usize = 4096;
pub const MFT_RECORD_SIZE: usize = 1024;
pub const MFT_ATTRS_OFFSET: usize = 56;
pub const MFT_END_ATTR_SIZE: usize = 8;
pub const STANDARD_INFO_SIZE: usize = 48;
pub const SECTOR_SIZE: usize = 512;

pub const AT_STANDARD_INFORMATION: u32 = 0x10;
pub const AT_ATTRIBUTE_LIST: u32 = 0x20;
pub const AT_FILE_NAME: u32 = 0x30;
pub const AT_DATA: u32 = 0x80;
pub const AT_INDEX_ROOT: u32 = 0x90;
pub const AT_INDEX_ALLOCATION: u32 = 0xA0;
pub const AT_BITMAP: u32 = 0xB0;
pub const AT_END: u32 = 0xFFFF_FFFF;

pub const ATTR_IS_SPARSE: u16 = 0x8000;

#[allow(dead_code)]
pub const FILE_ATTR_READONLY: u32 = 0x0000_0001;
#[allow(dead_code)]
pub const FILE_ATTR_HIDDEN: u32 = 0x0000_0002;
#[allow(dead_code)]
pub const FILE_ATTR_SYSTEM: u32 = 0x0000_0004;
pub const FILE_ATTR_DIRECTORY: u32 = 0x0000_0010;
pub const FILE_ATTR_ARCHIVE: u32 = 0x0000_0020;
pub const FILE_ATTR_SPARSE_FILE: u32 = 0x0000_0200;
pub const FILE_ATTR_DUP_FILE_NAME_INDEX_PRESENT: u32 = 0x1000_0000;
const FILE_NAME_POSIX: u8 = 0;

pub const MFT_REC_IN_USE: u16 = 0x0001;
pub const MFT_REC_IS_DIRECTORY: u16 = 0x0002;

#[inline]
pub fn align8(n: usize) -> usize {
    (n + 7) & !7
}

#[inline]
pub fn make_mft_ref(mft_no: u64, seq: u16) -> u64 {
    (mft_no & 0x0000_FFFF_FFFF_FFFF) | ((seq as u64) << 48)
}

#[inline]
pub fn unix_to_ntfs_time(unix_secs: i64) -> u64 {
    let secs = unix_secs.max(0) as u64;
    secs.saturating_add(11_644_473_600u64)
        .saturating_mul(10_000_000u64)
}

#[inline]
pub fn put_u16(buf: &mut [u8], ofs: usize, v: u16) {
    buf[ofs..ofs + 2].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn put_u32(buf: &mut [u8], ofs: usize, v: u32) {
    buf[ofs..ofs + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn put_u64(buf: &mut [u8], ofs: usize, v: u64) {
    buf[ofs..ofs + 8].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn put_i64(buf: &mut [u8], ofs: usize, v: i64) {
    buf[ofs..ofs + 8].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn get_u16(buf: &[u8], ofs: usize) -> u16 {
    u16::from_le_bytes([buf[ofs], buf[ofs + 1]])
}

#[inline]
pub fn get_u32(buf: &[u8], ofs: usize) -> u32 {
    u32::from_le_bytes([buf[ofs], buf[ofs + 1], buf[ofs + 2], buf[ofs + 3]])
}

#[inline]
pub fn get_u64(buf: &[u8], ofs: usize) -> u64 {
    u64::from_le_bytes([
        buf[ofs],
        buf[ofs + 1],
        buf[ofs + 2],
        buf[ofs + 3],
        buf[ofs + 4],
        buf[ofs + 5],
        buf[ofs + 6],
        buf[ofs + 7],
    ])
}

/// Undo NTFS Update Sequence Array (USA) fixups in-place on a `FILE` or `INDX` block.
pub fn undo_usa_fixups(block: &mut [u8]) -> Result<(), String> {
    if block.len() < SECTOR_SIZE || block.len() % SECTOR_SIZE != 0 {
        return Err("block size is not a multiple of 512".into());
    }
    let usa_ofs = get_u16(block, 4) as usize;
    let usa_cnt = get_u16(block, 6) as usize;
    let num_sectors = block.len() / SECTOR_SIZE;
    if usa_cnt != num_sectors + 1 || usa_ofs + usa_cnt * 2 > block.len() {
        return Err(format!("invalid USA header: ofs={usa_ofs} cnt={usa_cnt}"));
    }
    let usn = get_u16(block, usa_ofs);
    for s in 1..usa_cnt {
        let sec_end = s * SECTOR_SIZE - 2;
        let found = get_u16(block, sec_end);
        if found != usn {
            return Err(format!("USA mismatch at sector {s}: expected 0x{usn:04x}, got 0x{found:04x}"));
        }
        let orig = get_u16(block, usa_ofs + s * 2);
        put_u16(block, sec_end, orig);
    }
    Ok(())
}

/// Apply NTFS Update Sequence Array (USA) fixups in-place on a `FILE` (1024 B) or `INDX` (4096 B) block.
pub fn apply_usa_fixups(block: &mut [u8], usn: u16) {
    let usa_ofs = get_u16(block, 4) as usize;
    let usa_cnt = get_u16(block, 6) as usize;
    let usn = if usn == 0 || usn == 0xFFFF { 1 } else { usn };
    put_u16(block, usa_ofs, usn);
    for s in 1..usa_cnt {
        let sec_end = s * SECTOR_SIZE - 2;
        let orig = get_u16(block, sec_end);
        put_u16(block, usa_ofs + s * 2, orig);
        put_u16(block, sec_end, usn);
    }
}

/// Encode a positive unsigned length into minimal little-endian bytes whose MSB has bit 7 == 0.
fn encode_unsigned_len(val: u64) -> Vec<u8> {
    let le = val.to_le_bytes();
    let mut n = 8usize;
    while n > 1 && le[n - 1] == 0 {
        n -= 1;
    }
    let mut out = le[..n].to_vec();
    if (out[out.len() - 1] & 0x80) != 0 {
        out.push(0x00);
    }
    out
}

/// Encode a signed delta LCN into minimal little-endian two's-complement bytes.
fn encode_signed_delta(delta: i64) -> Vec<u8> {
    let le = delta.to_le_bytes();
    let mut n = 8usize;
    if delta >= 0 {
        while n > 1 && le[n - 1] == 0 && (le[n - 2] & 0x80) == 0 {
            n -= 1;
        }
    } else {
        while n > 1 && le[n - 1] == 0xFF && (le[n - 2] & 0x80) != 0 {
            n -= 1;
        }
    }
    le[..n].to_vec()
}

/// Encode a list of `ExtentRun`s into NTFS mapping pairs bytes (including terminating `0x00`).
pub fn encode_runlist(runs: &[ExtentRun]) -> Vec<u8> {
    let mut out = Vec::with_capacity(runs.len() * 6 + 1);
    let mut prev_lcn: i64 = 0;
    for run in runs {
        if run.len == 0 {
            continue;
        }
        let len_b = encode_unsigned_len(run.len);
        match run.lcn {
            Some(lcn) => {
                let delta = (lcn as i64) - prev_lcn;
                let lcn_b = encode_signed_delta(delta);
                prev_lcn = lcn as i64;
                let hdr = ((lcn_b.len() as u8) << 4) | (len_b.len() as u8);
                out.push(hdr);
                out.extend_from_slice(&len_b);
                out.extend_from_slice(&lcn_b);
            }
            None => {
                // Sparse hole: offset byte length is 0, prev_lcn unchanged
                let hdr = len_b.len() as u8;
                out.push(hdr);
                out.extend_from_slice(&len_b);
            }
        }
    }
    out.push(0x00);
    out
}

/// Decode NTFS mapping pairs bytes into `Vec<ExtentRun>`.
pub fn decode_runlist(mp: &[u8]) -> Result<Vec<ExtentRun>, String> {
    let mut runs = Vec::new();
    let mut ofs = 0usize;
    let mut prev_lcn: i64 = 0;

    while ofs < mp.len() {
        let hdr = mp[ofs];
        ofs += 1;
        if hdr == 0 {
            break;
        }
        let len_n = (hdr & 0x0F) as usize;
        let lcn_n = (hdr >> 4) as usize;
        if len_n == 0 || len_n > 8 || lcn_n > 8 || ofs + len_n + lcn_n > mp.len() {
            return Err(format!("corrupt runlist header 0x{hdr:02x} at ofs {}", ofs - 1));
        }
        let mut len_val = 0u64;
        for i in 0..len_n {
            len_val |= (mp[ofs + i] as u64) << (i * 8);
        }
        ofs += len_n;

        if lcn_n == 0 {
            runs.push(ExtentRun {
                lcn: None,
                len: len_val,
            });
        } else {
            let mut delta = 0i64;
            for i in 0..lcn_n {
                delta |= (mp[ofs + i] as i64) << (i * 8);
            }
            // Sign-extend
            if (mp[ofs + lcn_n - 1] & 0x80) != 0 && lcn_n < 8 {
                delta |= !0i64 << (lcn_n * 8);
            }
            ofs += lcn_n;
            prev_lcn += delta;
            if prev_lcn < 0 {
                return Err(format!("negative LCN {prev_lcn} in runlist"));
            }
            runs.push(ExtentRun {
                lcn: Some(prev_lcn as u64),
                len: len_val,
            });
        }
    }
    Ok(runs)
}

/// NTFS case-folding table loaded from `$UpCase` (65,536 UTF-16 entries).
#[derive(Clone)]
pub struct UpCaseTable {
    table: Vec<u16>,
}

impl UpCaseTable {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut table = vec![0u16; 65536];
        for i in 0..65536 {
            let ofs = i * 2;
            if ofs + 2 <= bytes.len() {
                table[i] = u16::from_le_bytes([bytes[ofs], bytes[ofs + 1]]);
            } else {
                table[i] = i as u16;
            }
        }
        Self { table }
    }

    pub fn cmp_utf16(&self, a: &[u16], b: &[u16]) -> Ordering {
        let min_len = a.len().min(b.len());
        for i in 0..min_len {
            let ua = self.table[a[i] as usize];
            let ub = self.table[b[i] as usize];
            match ua.cmp(&ub) {
                Ordering::Equal => continue,
                ord => return ord,
            }
        }
        match a.len().cmp(&b.len()) {
            Ordering::Equal => a.cmp(b),
            ord => ord,
        }
    }

    pub fn fold_utf16(&self, s: &[u16]) -> Vec<u16> {
        s.iter().map(|&c| self.table[c as usize]).collect()
    }
}

pub fn str_to_utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

pub fn utf16_to_le_bytes(u: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(u.len() * 2);
    for &c in u {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn append_collision_suffix(clean: &str, suffix: u32) -> String {
    if let Some(dot) = clean.rfind('.') {
        if dot > 0 && dot + 1 < clean.len() {
            return format!("{}_{}{}", &clean[..dot], suffix, &clean[dot..]);
        }
    }
    format!("{clean}_{suffix}")
}

/// Sanitize an ext4 filename for NTFS/Windows safety and resolve case-insensitive
/// collisions within a directory using the volume's `$UpCase` table.
pub fn sanitize_dir_names(
    names: &[String],
    upcase: &UpCaseTable,
    reserved_folded: &HashSet<Vec<u16>>,
) -> (Vec<String>, Vec<(String, String)>) {
    let mut used = reserved_folded.clone();
    let mut out = Vec::with_capacity(names.len());
    let mut renames = Vec::new();

    for orig in names {
        let mut clean: String = orig
            .chars()
            .map(|c| match c {
                ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\\' | '/' | '\0' => '_',
                c if (c as u32) < 0x20 => '_',
                _ => c,
            })
            .collect();
        // Avoid trailing dots/spaces (Windows dislikes them)
        while clean.ends_with('.') || clean.ends_with(' ') {
            clean.pop();
        }
        if clean.is_empty() || clean == "." || clean == ".." {
            clean = "_unnamed".to_string();
        }
        if is_windows_reserved_name(&clean) {
            clean = format!("_{clean}");
        }
        // NTFS max filename length is 255 UTF-16 code units
        while clean.encode_utf16().count() > 240 {
            clean.pop();
        }

        let mut candidate = clean.clone();
        let mut suffix = 1u32;
        while used.contains(&upcase.fold_utf16(&str_to_utf16(&candidate))) {
            candidate = append_collision_suffix(&clean, suffix);
            suffix += 1;
        }
        used.insert(upcase.fold_utf16(&str_to_utf16(&candidate)));
        if candidate != *orig {
            renames.push((orig.clone(), candidate.clone()));
        }
        out.push(candidate);
    }

    (out, renames)
}

pub fn resident_attr_size(name_len: usize, value_len: usize) -> usize {
    align8(align8(24 + name_len * 2) + value_len)
}

/// Build a resident NTFS attribute record (8-byte aligned).
pub fn build_resident_attr(
    attr_type: u32,
    name_utf16: &[u16],
    flags: u16,
    attr_id: u16,
    value: &[u8],
) -> Vec<u8> {
    let name_bytes = name_utf16.len() * 2;
    let name_ofs = 24usize;
    let val_ofs = align8(name_ofs + name_bytes);
    let total_len = resident_attr_size(name_utf16.len(), value.len());

    let mut buf = vec![0u8; total_len];
    put_u32(&mut buf, 0, attr_type);
    put_u32(&mut buf, 4, total_len as u32);
    buf[8] = 0; // resident
    buf[9] = name_utf16.len() as u8;
    put_u16(&mut buf, 10, if name_bytes > 0 { name_ofs as u16 } else { 0 });
    put_u16(&mut buf, 12, flags);
    put_u16(&mut buf, 14, attr_id);
    put_u32(&mut buf, 16, value.len() as u32);
    put_u16(&mut buf, 20, val_ofs as u16);
    buf[22] = if attr_type == AT_FILE_NAME { 1 } else { 0 }; // indexed flag

    if name_bytes > 0 {
        let nb = utf16_to_le_bytes(name_utf16);
        buf[name_ofs..name_ofs + name_bytes].copy_from_slice(&nb);
    }
    buf[val_ofs..val_ofs + value.len()].copy_from_slice(value);
    buf
}

/// Build a non-resident NTFS attribute record (8-byte aligned).
#[allow(clippy::too_many_arguments)]
pub fn build_non_resident_attr(
    attr_type: u32,
    name_utf16: &[u16],
    flags: u16,
    attr_id: u16,
    lowest_vcn: u64,
    highest_vcn: i64,
    allocated_size: u64,
    data_size: u64,
    initialized_size: u64,
    compressed_size: Option<u64>,
    mapping_pairs: &[u8],
) -> Vec<u8> {
    let name_bytes = name_utf16.len() * 2;
    let has_comp_size = lowest_vcn == 0 && compressed_size.is_some();
    let base_hdr = if has_comp_size { 72usize } else { 64usize };
    let name_ofs = base_hdr;
    let mp_ofs = align8(name_ofs + name_bytes);
    let total_len = align8(mp_ofs + mapping_pairs.len());

    let mut buf = vec![0u8; total_len];
    put_u32(&mut buf, 0, attr_type);
    put_u32(&mut buf, 4, total_len as u32);
    buf[8] = 1; // non-resident
    buf[9] = name_utf16.len() as u8;
    put_u16(&mut buf, 10, if name_bytes > 0 { name_ofs as u16 } else { 0 });
    put_u16(&mut buf, 12, flags);
    put_u16(&mut buf, 14, attr_id);
    put_u64(&mut buf, 16, lowest_vcn);
    put_i64(&mut buf, 24, highest_vcn);
    put_u16(&mut buf, 32, mp_ofs as u16);
    put_u16(&mut buf, 34, 0); // compression_unit = 0
    if lowest_vcn == 0 {
        put_u64(&mut buf, 40, allocated_size);
        put_u64(&mut buf, 48, data_size);
        put_u64(&mut buf, 56, initialized_size);
        if let Some(csz) = compressed_size {
            put_u64(&mut buf, 64, csz);
        }
    }
    if name_bytes > 0 {
        let nb = utf16_to_le_bytes(name_utf16);
        buf[name_ofs..name_ofs + name_bytes].copy_from_slice(&nb);
    }
    buf[mp_ofs..mp_ofs + mapping_pairs.len()].copy_from_slice(mapping_pairs);
    buf
}

/// Build `$STANDARD_INFORMATION` value (48 bytes).
pub fn build_standard_info(
    crtime: u64,
    mtime: u64,
    ctime: u64,
    atime: u64,
    file_attrs: u32,
) -> Vec<u8> {
    let mut v = vec![0u8; STANDARD_INFO_SIZE];
    put_u64(&mut v, 0x00, crtime);
    put_u64(&mut v, 0x08, mtime);
    put_u64(&mut v, 0x10, ctime);
    put_u64(&mut v, 0x18, atime);
    put_u32(&mut v, 0x20, file_attrs);
    v
}

/// Build `$FILE_NAME` attribute value (`66 + 2 * name.len()` bytes).
#[allow(clippy::too_many_arguments)]
pub fn build_file_name_value(
    parent_ref: u64,
    crtime: u64,
    mtime: u64,
    ctime: u64,
    atime: u64,
    allocated_size: u64,
    data_size: u64,
    file_attrs: u32,
    name_utf16: &[u16],
) -> Vec<u8> {
    let nb = utf16_to_le_bytes(name_utf16);
    let mut v = vec![0u8; 66 + nb.len()];
    put_u64(&mut v, 0x00, parent_ref);
    put_u64(&mut v, 0x08, crtime);
    put_u64(&mut v, 0x10, mtime);
    put_u64(&mut v, 0x18, ctime);
    put_u64(&mut v, 0x20, atime);
    put_u64(&mut v, 0x28, allocated_size);
    put_u64(&mut v, 0x30, data_size);
    put_u32(&mut v, 0x38, file_attrs);
    put_u32(&mut v, 0x3C, 0);
    v[0x40] = name_utf16.len() as u8;
    // POSIX represents a single name without a separate DOS alias.
    v[0x41] = FILE_NAME_POSIX;
    v[0x42..].copy_from_slice(&nb);
    v
}

/// Extract UTF-16 name from a raw `$FILE_NAME` value slice.
pub fn extract_fn_utf16(fn_val: &[u8]) -> Vec<u16> {
    let nlen = fn_val[0x40] as usize;
    let mut out = Vec::with_capacity(nlen);
    for i in 0..nlen {
        let ofs = 0x42 + i * 2;
        if ofs + 2 <= fn_val.len() {
            out.push(get_u16(fn_val, ofs));
        }
    }
    out
}

/// Assemble a complete 1024-byte un-fixupped MFT `FILE` record from sorted attributes.
pub fn assemble_mft_record(
    mft_no: u64,
    seq: u16,
    link_count: u16,
    flags: u16,
    base_mft_ref: u64,
    next_attr_id: u16,
    attrs: &[Vec<u8>],
) -> Result<[u8; MFT_RECORD_SIZE], String> {
    let mut rec = [0u8; MFT_RECORD_SIZE];
    rec[0..4].copy_from_slice(b"FILE");
    put_u16(&mut rec, 0x04, 48); // usa_ofs
    put_u16(&mut rec, 0x06, 3); // usa_count (1 USN + 2 sectors)
    put_u64(&mut rec, 0x08, 0); // lsn
    put_u16(&mut rec, 0x10, seq);
    put_u16(&mut rec, 0x12, link_count);
    put_u16(&mut rec, 0x14, MFT_ATTRS_OFFSET as u16);
    put_u16(&mut rec, 0x16, flags);
    put_u32(&mut rec, 0x1C, MFT_RECORD_SIZE as u32); // bytes_allocated
    put_u64(&mut rec, 0x20, base_mft_ref);
    put_u16(&mut rec, 0x28, next_attr_id);
    put_u32(&mut rec, 0x2C, mft_no as u32); // NTFS 3.1 self mft_record_number

    let mut ofs = MFT_ATTRS_OFFSET;
    for a in attrs {
        if ofs + a.len() + MFT_END_ATTR_SIZE > MFT_RECORD_SIZE {
            return Err(format!(
                "MFT record {mft_no} overflow: need {} bytes (max {})",
                ofs + a.len() + MFT_END_ATTR_SIZE,
                MFT_RECORD_SIZE
            ));
        }
        rec[ofs..ofs + a.len()].copy_from_slice(a);
        ofs += a.len();
    }
    put_u32(&mut rec, ofs, AT_END);
    ofs += MFT_END_ATTR_SIZE;
    put_u32(&mut rec, 0x18, ofs as u32); // bytes_in_use
    Ok(rec)
}

/// Entry to insert into a directory's `$I30` B-tree index.
#[derive(Clone)]
pub struct DirIndexItem {
    pub child_ref: u64,
    pub fn_value: Vec<u8>,
    pub name_utf16: Vec<u16>,
}

/// Serialized `$I30` index: always an `$INDEX_ROOT` value, plus optional 4 KiB `INDX`
/// blocks (already USA-fixupped) and `$BITMAP` bytes for large directories.
pub struct BuiltI30Index {
    pub index_root_val: Vec<u8>,
    pub indx_blocks: Vec<[u8; CLUSTER_SIZE]>,
    pub bitmap_bytes: Vec<u8>,
}

fn build_index_entry(item: &DirIndexItem, child_vcn: Option<u64>) -> Vec<u8> {
    let base_len = align8(16 + item.fn_value.len());
    let total_len = if child_vcn.is_some() { base_len + 8 } else { base_len };
    let mut e = vec![0u8; total_len];
    put_u64(&mut e, 0, item.child_ref);
    put_u16(&mut e, 8, total_len as u16);
    put_u16(&mut e, 10, item.fn_value.len() as u16);
    put_u16(&mut e, 12, if child_vcn.is_some() { 0x0001 } else { 0x0000 });
    e[16..16 + item.fn_value.len()].copy_from_slice(&item.fn_value);
    if let Some(vcn) = child_vcn {
        put_u64(&mut e, total_len - 8, vcn);
    }
    e
}

fn build_end_entry(child_vcn: Option<u64>) -> Vec<u8> {
    if let Some(vcn) = child_vcn {
        let mut e = vec![0u8; 24];
        put_u16(&mut e, 8, 24);
        put_u16(&mut e, 12, 0x0003); // INDEX_ENTRY_NODE | INDEX_ENTRY_END
        put_u64(&mut e, 16, vcn);
        e
    } else {
        let mut e = vec![0u8; 16];
        put_u16(&mut e, 8, 16);
        put_u16(&mut e, 12, 0x0002); // INDEX_ENTRY_END
        e
    }
}

fn build_indx_block(vcn: u64, entries_bytes: &[u8], is_node: bool) -> [u8; CLUSTER_SIZE] {
    let mut blk = [0u8; CLUSTER_SIZE];
    blk[0..4].copy_from_slice(b"INDX");
    put_u16(&mut blk, 0x04, 40); // usa_ofs
    put_u16(&mut blk, 0x06, 9); // usa_count (1 USN + 8 sectors)
    put_u64(&mut blk, 0x08, 0); // lsn
    put_u64(&mut blk, 0x10, vcn); // index_block_vcn

    // INDEX_HEADER starts at 0x18 (24); USA occupies 40..58; entries start at 64 (0x40) -> entries_offset = 64 - 24 = 40
    let entries_start = 64usize;
    let ih_ofs = 24usize;
    let entries_rel = (entries_start - ih_ofs) as u32; // 40
    let index_length = entries_rel + entries_bytes.len() as u32;
    let allocated_size = (CLUSTER_SIZE - ih_ofs) as u32; // 4072

    put_u32(&mut blk, ih_ofs + 0, entries_rel);
    put_u32(&mut blk, ih_ofs + 4, index_length);
    put_u32(&mut blk, ih_ofs + 8, allocated_size);
    blk[ih_ofs + 12] = if is_node { 1 } else { 0 };

    blk[entries_start..entries_start + entries_bytes.len()].copy_from_slice(entries_bytes);
    apply_usa_fixups(&mut blk, 1);
    blk
}

fn wrap_index_root(entries_bytes: &[u8], is_large: bool) -> Vec<u8> {
    // INDEX_ROOT header (16 B) + INDEX_HEADER (16 B) + entries
    let mut v = vec![0u8; 32 + entries_bytes.len()];
    put_u32(&mut v, 0, AT_FILE_NAME); // indexed attr type
    put_u32(&mut v, 4, 1); // COLLATION_FILE_NAME
    put_u32(&mut v, 8, CLUSTER_SIZE as u32); // index_block_size = 4096
    v[12] = 1; // clusters_per_index_block = 1

    // INDEX_HEADER at offset 16
    let index_length = 16u32 + entries_bytes.len() as u32;
    put_u32(&mut v, 16, 16); // entries_offset relative to INDEX_HEADER
    put_u32(&mut v, 20, index_length);
    put_u32(&mut v, 24, index_length);
    v[28] = if is_large { 1 } else { 0 }; // SMALL_INDEX vs LARGE_INDEX
    v[32..].copy_from_slice(entries_bytes);
    v
}

/// Build a valid, multi-level NTFS `$I30` B-tree from arbitrary directory entries.
/// `max_root_bytes`: max serialized bytes allowed in `$INDEX_ROOT`'s entry list.
pub fn build_i30_index(
    mut items: Vec<DirIndexItem>,
    upcase: &UpCaseTable,
    max_root_bytes: usize,
) -> BuiltI30Index {
    items.sort_by(|a, b| upcase.cmp_utf16(&a.name_utf16, &b.name_utf16));

    // Fast path: small directory fits completely in $INDEX_ROOT
    let mut small_bytes = Vec::new();
    for it in &items {
        small_bytes.extend_from_slice(&build_index_entry(it, None));
    }
    small_bytes.extend_from_slice(&build_end_entry(None));

    if small_bytes.len() <= max_root_bytes {
        return BuiltI30Index {
            index_root_val: wrap_index_root(&small_bytes, false),
            indx_blocks: Vec::new(),
            bitmap_bytes: Vec::new(),
        };
    }

    // Large directory: construct bottom-up NTFS B-tree (every key lives in exactly one node!)
    const MAX_INDX_PAYLOAD: usize = 3600; // safely below 4096 - 64 - 24 = 4008
    let mut indx_blocks: Vec<[u8; CLUSTER_SIZE]> = Vec::new();

    // Level 0: pack items into leaf INDX blocks, promoting separators to parent level.
    // A level is represented as (entries: Vec<(DirIndexItem, Option<u64>)>, tail_vcn: Option<u64>).
    let mut cur_entries: Vec<(DirIndexItem, Option<u64>)> =
        items.into_iter().map(|it| (it, None)).collect();
    let mut cur_tail_vcn: Option<u64> = None;
    let mut cur_is_node = false;

    loop {
        // Check if current level fits inside $INDEX_ROOT
        let mut level_bytes = Vec::new();
        for (it, cvcn) in &cur_entries {
            level_bytes.extend_from_slice(&build_index_entry(it, *cvcn));
        }
        level_bytes.extend_from_slice(&build_end_entry(cur_tail_vcn));

        if cur_is_node && level_bytes.len() <= max_root_bytes {
            let num_blocks = indx_blocks.len();
            let bmp_len = align8((num_blocks + 7) / 8).max(8);
            let mut bmp = vec![0u8; bmp_len];
            for i in 0..num_blocks {
                bmp[i >> 3] |= 1u8 << (i & 7);
            }
            return BuiltI30Index {
                index_root_val: wrap_index_root(&level_bytes, true),
                indx_blocks,
                bitmap_bytes: bmp,
            };
        }

        // Split current level into INDX blocks and promote separator keys up one level.
        let mut parent_entries: Vec<(DirIndexItem, Option<u64>)> = Vec::new();
        let mut block_buf = Vec::new();
        let mut items_in_block = 0usize;

        let total = cur_entries.len();
        let mut idx = 0usize;
        while idx < total {
            let (ref it, cvcn) = cur_entries[idx];
            let entry_b = build_index_entry(it, cvcn);

            // If adding this entry would exceed MAX_INDX_PAYLOAD and we have >= 1 entry,
            // promote THIS entry as the separator to the parent level!
            if items_in_block > 0 && block_buf.len() + entry_b.len() + 24 > MAX_INDX_PAYLOAD {
                // Close current INDX block: its END entry points to this promoted entry's left child `cvcn`!
                block_buf.extend_from_slice(&build_end_entry(cvcn));
                let blk_vcn = indx_blocks.len() as u64;
                indx_blocks.push(build_indx_block(blk_vcn, &block_buf, cur_is_node));

                parent_entries.push((it.clone(), Some(blk_vcn)));
                block_buf.clear();
                items_in_block = 0;
                idx += 1;
                continue;
            }

            block_buf.extend_from_slice(&entry_b);
            items_in_block += 1;
            idx += 1;
        }

        // Flush final INDX block of this level with cur_tail_vcn
        block_buf.extend_from_slice(&build_end_entry(cur_tail_vcn));
        let last_vcn = indx_blocks.len() as u64;
        indx_blocks.push(build_indx_block(last_vcn, &block_buf, cur_is_node));

        cur_entries = parent_entries;
        cur_tail_vcn = Some(last_vcn);
        cur_is_node = true;
    }
}

/// Build an `$ATTRIBUTE_LIST` entry (8-byte aligned).
pub fn build_attrlist_entry(
    attr_type: u32,
    name_utf16: &[u16],
    lowest_vcn: u64,
    mft_ref: u64,
    attr_id: u16,
) -> Vec<u8> {
    let nb = utf16_to_le_bytes(name_utf16);
    let len = align8(26 + nb.len());
    let mut e = vec![0u8; len];
    put_u32(&mut e, 0, attr_type);
    put_u16(&mut e, 4, len as u16);
    e[6] = name_utf16.len() as u8;
    e[7] = 26; // name offset
    put_u64(&mut e, 8, lowest_vcn);
    put_u64(&mut e, 16, mft_ref);
    put_u16(&mut e, 24, attr_id);
    if !nb.is_empty() {
        e[26..26 + nb.len()].copy_from_slice(&nb);
    }
    e
}

/// Split a large runlist into chunks where each chunk's encoded mapping pairs fits within `max_mp_bytes`.
pub fn split_runlist_chunks(runs: &[ExtentRun], max_mp_bytes: usize) -> Vec<(u64, Vec<ExtentRun>)> {
    let mut chunks = Vec::new();
    let mut cur_vcn = 0u64;
    let mut chunk_start_vcn = 0u64;
    let mut cur_chunk: Vec<ExtentRun> = Vec::new();

    for &run in runs {
        cur_chunk.push(run);
        if encode_runlist(&cur_chunk).len() > max_mp_bytes && cur_chunk.len() > 1 {
            let popped = cur_chunk.pop().unwrap();
            chunks.push((chunk_start_vcn, cur_chunk));
            chunk_start_vcn = cur_vcn;
            cur_chunk = vec![popped];
        }
        cur_vcn += run.len;
    }
    if !cur_chunk.is_empty() {
        chunks.push((chunk_start_vcn, cur_chunk));
    }
    chunks
}

/// Parse all raw attribute slices from an un-fixupped MFT record.
pub fn parse_mft_attrs(rec: &[u8; MFT_RECORD_SIZE]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut ofs = get_u16(rec, 0x14) as usize;
    while ofs + 4 <= MFT_RECORD_SIZE {
        let atype = get_u32(rec, ofs);
        if atype == AT_END {
            break;
        }
        let alen = get_u32(rec, ofs + 4) as usize;
        if alen < 16 || ofs + alen > MFT_RECORD_SIZE {
            break;
        }
        out.push(rec[ofs..ofs + alen].to_vec());
        ofs += alen;
    }
    out
}

/// Replace the mapping pairs of a non-resident attribute slice with `new_mp`.
pub fn rewrite_attr_mapping_pairs(attr: &[u8], new_mp: &[u8]) -> Vec<u8> {
    let mp_ofs = get_u16(attr, 32) as usize;
    let new_len = align8(mp_ofs + new_mp.len());
    let mut out = vec![0u8; new_len];
    out[..mp_ofs].copy_from_slice(&attr[..mp_ofs]);
    out[mp_ofs..mp_ofs + new_mp.len()].copy_from_slice(new_mp);
    put_u32(&mut out, 4, new_len as u32);
    out
}
