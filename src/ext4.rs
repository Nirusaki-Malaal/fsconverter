#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;

use crate::bitmap::BitSet;
use crate::filesystem_checks::require_clean_ext4_superblock;

mod dos_xattr;
mod inode_metadata;
pub mod timestamp_edit;
use inode_metadata::{inode_extra_end, read_posix_metadata, read_times, PosixMetadata};
pub use inode_metadata::{InodeTime, InodeTimes};

pub const BLOCK_SIZE: u64 = 4096;
const EXT4_SUPER_MAGIC: u16 = 0xEF53;
const EXT4_ROOT_INO: u32 = 2;

const EXT4_FEATURE_INCOMPAT_FILETYPE: u32 = 0x0002;
const EXT4_FEATURE_INCOMPAT_EXTENTS: u32 = 0x0040;
const EXT4_FEATURE_INCOMPAT_64BIT: u32 = 0x0080;
const EXT4_FEATURE_INCOMPAT_FLEX_BG: u32 = 0x0200;
pub const EXT4_FEATURE_INCOMPAT_EA_INODE: u32 = 0x0400;
const EXT4_FEATURE_INCOMPAT_CSUM_SEED: u32 = 0x2000;
const EXT4_FEATURE_INCOMPAT_LARGEDIR: u32 = 0x4000;
pub const EXT4_FEATURE_INCOMPAT_INLINE_DATA: u32 = 0x8000;
const EXT4_FEATURE_RO_COMPAT_SPARSE_SUPER: u32 = 0x0001;
pub const EXT4_FEATURE_RO_COMPAT_BIGALLOC: u32 = 0x0200;
const EXT4_FEATURE_COMPAT_SPARSE_SUPER2: u32 = 0x0200;

const EXT4_VERITY_FL: u32 = 0x0010_0000;
const EXT4_EXTENTS_FL: u32 = 0x0008_0000;
const EXT4_INLINE_DATA_FL: u32 = 0x1000_0000;
const EXT4_BG_BLOCK_UNINIT: u16 = 0x0002;
const EXT4_INLINE_DATA_START: usize = 0x28;
const EXT4_INLINE_DATA_END: usize = 0x64;
const EXT4_XATTR_MAGIC: u32 = 0xEA02_0000;
const EXT4_XATTR_INDEX_SYSTEM: u8 = 7;

const S_IFMT: u16 = 0xF000;
const S_IFDIR: u16 = 0x4000;
const S_IFREG: u16 = 0x8000;
const S_IFLNK: u16 = 0xA000;

/// One logical extent in a file: `lcn = Some(phys_block)` or `None` for a sparse hole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtentRun {
    pub lcn: Option<u64>,
    pub len: u64,
}

#[derive(Debug, Clone)]
pub enum FsNodeKind {
    Dir {
        children: Vec<(String, u32)>, // (name, child_ext4_ino)
    },
    File {
        size: u64,
        /// Inline bytes for small files (<= 512 B); otherwise zero-copy extents.
        inline_data: Option<Vec<u8>>,
        extents: Vec<ExtentRun>,
    },
    Symlink,
}

#[derive(Debug, Clone)]
pub struct FsNode {
    pub atime: InodeTime,
    pub mtime: InodeTime,
    pub ctime: InodeTime,
    pub crtime: InodeTime,
    pub kind: FsNodeKind,
    pub dos_attributes: u32,
    metadata: PosixMetadata,
}

#[derive(Debug, Clone)]
pub struct Ext4Superblock {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub first_data_block: u32,
    pub block_size: u64,
    pub blocks_per_group: u32,
    blocks_per_cluster: u64,
    sparse_backup_groups: Option<[u32; 2]>,
    pub inodes_per_group: u32,
    pub inode_size: u16,
    pub desc_size: u16,
    pub reserved_gdt_blocks: u16,
    pub feature_incompat: u32,
    pub feature_ro_compat: u32,
    pub volume_label: String,
    pub num_groups: u32,
}

#[derive(Debug, Clone)]
struct GroupDesc {
    block_bitmap: u64,
    inode_bitmap: u64,
    inode_table: u64,
    flags: u16,
}

pub struct Ext4ScanResult {
    pub superblock: Ext4Superblock,
    pub dev_bytes: u64,
    /// Clusters strictly free in ext4 (safe for writing NTFS metadata before commit).
    pub ext4_free_map: BitSet,
    /// Clusters belonging to regular file data extents.
    pub data_map: BitSet,
    /// All parsed filesystem nodes keyed by ext4 inode number.
    pub nodes: HashMap<u32, FsNode>,
    /// Block numbers of ext4 backup superblocks to scrub after writing the boot record.
    pub backup_superblocks: Vec<u64>,
    pub skipped_special: usize,
    pub metadata_loss: usize,
    pub preallocated_files: usize,
    pub verity_files: usize,
}

#[inline]
fn u16_le(buf: &[u8], ofs: usize) -> u16 {
    u16::from_le_bytes([buf[ofs], buf[ofs + 1]])
}

#[inline]
fn u32_le(buf: &[u8], ofs: usize) -> u32 {
    u32::from_le_bytes([buf[ofs], buf[ofs + 1], buf[ofs + 2], buf[ofs + 3]])
}

#[inline]
fn i32_le(buf: &[u8], ofs: usize) -> i32 {
    i32::from_le_bytes([buf[ofs], buf[ofs + 1], buf[ofs + 2], buf[ofs + 3]])
}

fn has_inline_data(raw_inode: &[u8]) -> bool {
    u32_le(raw_inode, 0x20) & EXT4_INLINE_DATA_FL != 0
}

fn inline_data_tail(raw_inode: &[u8]) -> io::Result<&[u8]> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ext4 inline system.data xattr",
        )
    };
    if raw_inode.len() < 130 {
        return Err(invalid());
    }
    let header = 128 + u16_le(raw_inode, 128) as usize;
    if header + 4 > raw_inode.len() || u32_le(raw_inode, header) != EXT4_XATTR_MAGIC {
        return Err(invalid());
    }

    // In-inode xattr offsets are relative to the first entry after the header.
    let entries = &raw_inode[header + 4..];
    let mut offset = 0;
    while offset + 4 <= entries.len() && u32_le(entries, offset) != 0 {
        let name_len = entries[offset] as usize;
        let name_start = offset + 16;
        let name_end = name_start + name_len;
        let next_entry = (name_end + 3) & !3;
        if next_entry > entries.len() {
            return Err(invalid());
        }
        if entries[offset + 1] == EXT4_XATTR_INDEX_SYSTEM
            && &entries[name_start..name_end] == b"data"
        {
            if u32_le(entries, offset + 4) != 0 {
                return Err(invalid());
            }
            let size = u32_le(entries, offset + 8) as usize;
            if size == 0 {
                return Ok(&[]);
            }
            let start = u16_le(entries, offset + 2) as usize;
            if start < next_entry + 4 {
                return Err(invalid());
            }
            return entries
                .get(start..)
                .and_then(|data| data.get(..size))
                .ok_or_else(invalid);
        }
        offset = next_entry;
    }
    Err(invalid())
}

fn append_dir_entries(data: &[u8], entries: &mut Vec<(String, u32)>) -> io::Result<()> {
    let mut offset = 0;
    while offset < data.len() {
        if data.len() - offset < 8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated ext4 directory entry",
            ));
        }
        let child = u32_le(data, offset);
        let rec_len = u16_le(data, offset + 4) as usize;
        let name_len = data[offset + 6] as usize;
        let file_type = data[offset + 7];
        if rec_len < 8
            || rec_len % 4 != 0
            || rec_len > data.len() - offset
            || name_len > rec_len - 8
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid ext4 directory entry length",
            ));
        }
        // Skip unused entries and ext4 metadata checksum tails.
        if child != 0 && name_len != 0 && file_type != 0xDE {
            let name = &data[offset + 8..offset + 8 + name_len];
            if name != b"." && name != b".." {
                let name = std::str::from_utf8(name).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("ext4 inode {child} has a filename that is not valid UTF-8: {name:02x?}"),
                    )
                })?;
                entries.push((name.to_owned(), child));
            }
        }
        offset += rec_len;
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

fn is_power_of(mut n: u32, base: u32) -> bool {
    if n == 0 {
        return false;
    }
    while n % base == 0 {
        n /= base;
    }
    n == 1
}

fn group_has_superblock(group: u32, sb: &Ext4Superblock) -> bool {
    if let Some(groups) = sb.sparse_backup_groups {
        return group == 0 || groups.contains(&group);
    }
    let ro_compat = sb.feature_ro_compat;
    if (ro_compat & EXT4_FEATURE_RO_COMPAT_SPARSE_SUPER) == 0 {
        return true;
    }
    group == 0
        || group == 1
        || is_power_of(group, 3)
        || is_power_of(group, 5)
        || is_power_of(group, 7)
}

pub struct Ext4Reader<'a> {
    file: &'a File,
    pub sb: Ext4Superblock,
    groups: Vec<GroupDesc>,
    dev_bytes: u64,
}

impl<'a> Ext4Reader<'a> {
    pub fn open(file: &'a File, dev_bytes: u64) -> io::Result<Self> {
        let mut sb_buf = [0u8; 1024];
        read_exact_at(file, 1024, &mut sb_buf)?;

        let magic = u16_le(&sb_buf, 0x38);
        if magic != EXT4_SUPER_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("not an ext4 filesystem (magic=0x{magic:04x}, expected 0xEF53)"),
            ));
        }

        let log_block_size = u32_le(&sb_buf, 0x18);
        let block_size = 1024u64
            .checked_shl(log_block_size)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid block size"))?;
        if block_size != BLOCK_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("ext4 block size is {block_size} bytes; zero-copy conversion requires 4096-byte blocks"),
            ));
        }

        let inodes_count = u32_le(&sb_buf, 0x00);
        let blocks_lo = u32_le(&sb_buf, 0x04) as u64;
        let first_data_block = u32_le(&sb_buf, 0x14);
        let blocks_per_group = u32_le(&sb_buf, 0x20);
        let inodes_per_group = u32_le(&sb_buf, 0x28);
        let inode_size = if u32_le(&sb_buf, 0x4c) == 0 {
            128
        } else {
            u16_le(&sb_buf, 0x58)
        };
        let feature_compat = u32_le(&sb_buf, 0x5c);
        let feature_incompat = u32_le(&sb_buf, 0x60);
        let feature_ro_compat = u32_le(&sb_buf, 0x64);

        require_clean_ext4_superblock(&sb_buf)?;

        let supported_incompat = EXT4_FEATURE_INCOMPAT_FILETYPE
            | EXT4_FEATURE_INCOMPAT_EXTENTS
            | EXT4_FEATURE_INCOMPAT_64BIT
            | EXT4_FEATURE_INCOMPAT_FLEX_BG
            | EXT4_FEATURE_INCOMPAT_EA_INODE
            | EXT4_FEATURE_INCOMPAT_CSUM_SEED
            | EXT4_FEATURE_INCOMPAT_LARGEDIR
            | EXT4_FEATURE_INCOMPAT_INLINE_DATA;
        if feature_incompat & !supported_incompat != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "ext4 uses features unsupported by the in-place converter",
            ));
        }

        // Bigalloc bitmaps use one bit per cluster. Extents themselves
        // still record physical addresses and lengths in filesystem blocks.
        let log_cluster_size = u32_le(&sb_buf, 0x1c);
        let cluster_shift = log_cluster_size.checked_sub(log_block_size);
        let blocks_per_cluster = cluster_shift
            .and_then(|shift| 1u64.checked_shl(shift))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid ext4 cluster size")
            })?;
        let clusters_per_group = u64::from(u32_le(&sb_buf, 0x24));
        let bigalloc = feature_ro_compat & EXT4_FEATURE_RO_COMPAT_BIGALLOC != 0;
        if blocks_per_group == 0
            || clusters_per_group == 0
            || clusters_per_group > BLOCK_SIZE * 8
            || clusters_per_group.checked_mul(blocks_per_cluster)
                != Some(u64::from(blocks_per_group))
            || (!bigalloc && blocks_per_cluster != 1)
            || inodes_per_group == 0
            || u64::from(inodes_per_group) > BLOCK_SIZE * 8
            || inode_size < 128
            || u64::from(inode_size) > BLOCK_SIZE
            || !inode_size.is_power_of_two()
            || first_data_block != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid ext4 group geometry",
            ));
        }

        let is_64bit = (feature_incompat & EXT4_FEATURE_INCOMPAT_64BIT) != 0;
        let blocks_hi = if is_64bit {
            u32_le(&sb_buf, 0x150) as u64
        } else {
            0
        };
        let blocks_count = blocks_lo | (blocks_hi << 32);

        let desc_size = if is_64bit {
            let size = u16_le(&sb_buf, 0xFE);
            if size < 64 || u64::from(size) > BLOCK_SIZE || !size.is_power_of_two() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid ext4 descriptor size",
                ));
            }
            size
        } else {
            32
        };
        if blocks_count < 2 || blocks_count > dev_bytes / BLOCK_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ext4 block count exceeds image bounds or is too small",
            ));
        }

        let label_raw = &sb_buf[0x78..0x88];
        let label_end = label_raw
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(label_raw.len());
        let volume_label = String::from_utf8_lossy(&label_raw[..label_end]).into_owned();

        let num_groups = u32::try_from(blocks_count.div_ceil(u64::from(blocks_per_group)))
            .map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "too many ext4 block groups")
            })?;
        if inodes_count < EXT4_ROOT_INO
            || u64::from(inodes_count) > u64::from(num_groups) * u64::from(inodes_per_group)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid ext4 inode count",
            ));
        }

        let sparse_backup_groups = (feature_compat & EXT4_FEATURE_COMPAT_SPARSE_SUPER2 != 0)
            .then(|| [u32_le(&sb_buf, 0x24c), u32_le(&sb_buf, 0x250)]);
        if sparse_backup_groups.is_some_and(|groups| {
            groups
                .iter()
                .any(|&group| group != u32::MAX && group >= num_groups)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ext4 backup superblock group outside filesystem bounds",
            ));
        }

        let reserved_gdt_blocks = u16_le(&sb_buf, 0xCE);

        let sb = Ext4Superblock {
            inodes_count,
            blocks_count,
            first_data_block,
            block_size,
            blocks_per_group,
            blocks_per_cluster,
            sparse_backup_groups,
            inodes_per_group,
            inode_size,
            desc_size,
            reserved_gdt_blocks,
            feature_incompat,
            feature_ro_compat,
            volume_label,
            num_groups,
        };

        // Read block group descriptor table starting at block 1 (offset 4096)
        let gdt_bytes = u64::from(num_groups) * u64::from(desc_size);
        if gdt_bytes > (blocks_count - 1) * BLOCK_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ext4 descriptor table exceeds filesystem bounds",
            ));
        }
        let gdt_bytes = usize::try_from(gdt_bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "ext4 descriptor table too large",
            )
        })?;
        let inode_table_blocks =
            (u64::from(inodes_per_group) * u64::from(inode_size)).div_ceil(BLOCK_SIZE);
        let mut gdt_buf = vec![0u8; gdt_bytes];
        read_exact_at(file, BLOCK_SIZE, &mut gdt_buf)?;

        let mut groups = Vec::with_capacity(num_groups as usize);
        for g in 0..num_groups as usize {
            let base = g * desc_size as usize;
            let mut block_bitmap = u32_le(&gdt_buf, base + 0x00) as u64;
            let mut inode_bitmap = u32_le(&gdt_buf, base + 0x04) as u64;
            let mut inode_table = u32_le(&gdt_buf, base + 0x08) as u64;
            let flags = u16_le(&gdt_buf, base + 0x12);
            if is_64bit && desc_size >= 64 {
                block_bitmap |= (u32_le(&gdt_buf, base + 0x20) as u64) << 32;
                inode_bitmap |= (u32_le(&gdt_buf, base + 0x24) as u64) << 32;
                inode_table |= (u32_le(&gdt_buf, base + 0x28) as u64) << 32;
            }
            if block_bitmap == 0
                || block_bitmap >= blocks_count
                || inode_bitmap == 0
                || inode_bitmap >= blocks_count
                || inode_table == 0
                || inode_table + inode_table_blocks > blocks_count
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ext4 group metadata outside filesystem bounds",
                ));
            }
            groups.push(GroupDesc {
                block_bitmap,
                inode_bitmap,
                inode_table,
                flags,
            });
        }

        Ok(Self {
            file,
            sb,
            groups,
            dev_bytes,
        })
    }

    fn read_block(&self, blk: u64, buf: &mut [u8; 4096]) -> io::Result<()> {
        if blk == 0 || blk >= self.sb.blocks_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ext4 block outside filesystem bounds",
            ));
        }
        read_exact_at(self.file, blk * BLOCK_SIZE, buf)
    }

    fn read_inode_raw(&self, ino: u32) -> io::Result<Vec<u8>> {
        if ino == 0 || ino > self.sb.inodes_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("inode {ino} out of range (max {})", self.sb.inodes_count),
            ));
        }
        let idx = (ino - 1) as u64;
        let group = (idx / self.sb.inodes_per_group as u64) as usize;
        let local_idx = idx % self.sb.inodes_per_group as u64;
        let table_blk = self.groups[group].inode_table;
        let byte_ofs = table_blk * BLOCK_SIZE + local_idx * self.sb.inode_size as u64;
        let mut raw = vec![0u8; self.sb.inode_size as usize];
        read_exact_at(self.file, byte_ofs, &mut raw)?;
        Ok(raw)
    }

    fn build_ext4_free_map(&self, dev_clusters: u64) -> io::Result<BitSet> {
        let mut free_map = BitSet::new(dev_clusters);
        let mut bmp_blk = [0u8; 4096];

        let inode_table_blocks =
            ((self.sb.inodes_per_group as u64 * self.sb.inode_size as u64) + BLOCK_SIZE - 1)
                / BLOCK_SIZE;

        let cluster_blocks = self.sb.blocks_per_cluster;
        let protect_metadata = |map: &mut BitSet, block: u64, len: u64| {
            let start = block / cluster_blocks * cluster_blocks;
            let end = (block + len).div_ceil(cluster_blocks) * cluster_blocks;
            map.clear_range(start, end.min(self.sb.blocks_count) - start);
        };
        let gdt_blocks =
            (u64::from(self.sb.num_groups) * u64::from(self.sb.desc_size)).div_ceil(BLOCK_SIZE);
        let superblock_blocks = 1 + gdt_blocks + u64::from(self.sb.reserved_gdt_blocks);

        for (g_idx, gd) in self.groups.iter().enumerate() {
            let group_start = g_idx as u64 * u64::from(self.sb.blocks_per_group);
            let group_end =
                (group_start + u64::from(self.sb.blocks_per_group)).min(self.sb.blocks_count);
            let group_len = group_end - group_start;
            if gd.flags & EXT4_BG_BLOCK_UNINIT != 0 {
                free_map.set_range(group_start, group_len);
            } else {
                self.read_block(gd.block_bitmap, &mut bmp_blk)?;
                for cluster in 0..group_len.div_ceil(cluster_blocks) {
                    let byte = bmp_blk[(cluster / 8) as usize];
                    if byte & (1u8 << (cluster % 8)) == 0 {
                        let first = group_start + cluster * cluster_blocks;
                        free_map.set_range(first, cluster_blocks.min(group_end - first));
                    }
                }
            }

            if group_has_superblock(g_idx as u32, &self.sb) {
                protect_metadata(&mut free_map, group_start, superblock_blocks.min(group_len));
            }
        }

        // Also mark any trailing device clusters past ext4's blocks_count (up to dev_clusters - 1) as free
        if dev_clusters > self.sb.blocks_count {
            free_map.set_range(self.sb.blocks_count, dev_clusters - self.sb.blocks_count);
        }

        // Never allocate clusters 0, 1 ($Boot) or dev_clusters - 1 (Backup $Boot)
        free_map.clear(0);
        free_map.clear(1);
        if dev_clusters > 0 {
            free_map.clear(dev_clusters - 1);
        }

        // Extra paranoia: protect every group's bitmaps & inode tables even if a bitmap bit were off
        for gd in &self.groups {
            protect_metadata(&mut free_map, gd.block_bitmap, 1);
            protect_metadata(&mut free_map, gd.inode_bitmap, 1);
            protect_metadata(&mut free_map, gd.inode_table, inode_table_blocks);
        }

        Ok(free_map)
    }

    fn parse_extent_node(
        &self,
        node_bytes: &[u8],
        expected_depth: Option<u16>,
        out: &mut Vec<(u64, Option<u64>, u64)>, // (logical_blk, phys_blk_or_hole, len)
    ) -> io::Result<()> {
        if node_bytes.len() < 12 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated extent header",
            ));
        }
        let magic = u16_le(node_bytes, 0);
        if magic != 0xF30A {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad ext4 extent magic 0x{magic:04x}"),
            ));
        }
        let entries = u16_le(node_bytes, 2) as usize;
        let depth = u16_le(node_bytes, 6);
        if entries > (node_bytes.len() - 12) / 12
            || depth > 5
            || expected_depth.is_some_and(|expected| depth != expected)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid ext4 extent tree",
            ));
        }

        if depth == 0 {
            for i in 0..entries {
                let ofs = 12 + i * 12;
                let ee_block = u32_le(node_bytes, ofs) as u64;
                let ee_len_raw = u16_le(node_bytes, ofs + 4);
                let ee_start_hi = u16_le(node_bytes, ofs + 6) as u64;
                let ee_start_lo = u32_le(node_bytes, ofs + 8) as u64;
                let phys = ee_start_lo | (ee_start_hi << 32);

                if ee_len_raw > 32768 {
                    // Unwritten (preallocated) extent reads as zeroes -> NTFS sparse hole
                    let len = (ee_len_raw - 32768) as u64;
                    out.push((ee_block, None, len));
                } else if ee_len_raw > 0 {
                    out.push((ee_block, Some(phys), ee_len_raw as u64));
                }
            }
        } else {
            let mut child_blk = [0u8; 4096];
            for i in 0..entries {
                let ofs = 12 + i * 12;
                let ei_leaf_lo = u32_le(node_bytes, ofs + 4) as u64;
                let ei_leaf_hi = u16_le(node_bytes, ofs + 8) as u64;
                let child_phys = ei_leaf_lo | (ei_leaf_hi << 32);
                self.read_block(child_phys, &mut child_blk)?;
                self.parse_extent_node(&child_blk, Some(depth - 1), out)?;
            }
        }
        Ok(())
    }

    fn collect_indirect_blocks(
        &self,
        ptr_blk: u64,
        level: u8,
        cur_lblk: &mut u64,
        max_lblks: u64,
        out: &mut Vec<(u64, Option<u64>, u64)>,
    ) -> io::Result<()> {
        if *cur_lblk >= max_lblks {
            return Ok(());
        }
        let entries_per_blk = (BLOCK_SIZE / 4) as u64;
        if ptr_blk == 0 {
            let span = entries_per_blk.pow(level as u32).min(max_lblks - *cur_lblk);
            *cur_lblk += span;
            return Ok(());
        }
        let mut buf = [0u8; 4096];
        self.read_block(ptr_blk, &mut buf)?;
        for i in 0..entries_per_blk as usize {
            if *cur_lblk >= max_lblks {
                break;
            }
            let p = u32_le(&buf, i * 4) as u64;
            if level == 1 {
                if p != 0 {
                    out.push((*cur_lblk, Some(p), 1));
                }
                *cur_lblk += 1;
            } else {
                self.collect_indirect_blocks(p, level - 1, cur_lblk, max_lblks, out)?;
            }
        }
        Ok(())
    }

    /// Return the data runs up to EOF and whether any unwritten extents exist.
    fn get_inode_extents(
        &self,
        raw_inode: &[u8],
        file_size: u64,
    ) -> io::Result<(Vec<ExtentRun>, bool)> {
        let num_clusters = file_size.div_ceil(BLOCK_SIZE);
        let flags = u32_le(raw_inode, 0x20);
        let i_block = &raw_inode[0x28..0x64];

        let mut raw_extents: Vec<(u64, Option<u64>, u64)> = Vec::new();
        if (flags & EXT4_EXTENTS_FL) != 0 {
            self.parse_extent_node(i_block, None, &mut raw_extents)?;
        } else {
            // Classic ext2/ext3 direct + indirect block map
            let mut cur = 0u64;
            for i in 0..12 {
                if cur >= num_clusters {
                    break;
                }
                let p = u32_le(i_block, i * 4) as u64;
                if p != 0 {
                    raw_extents.push((cur, Some(p), 1));
                }
                cur += 1;
            }
            if cur < num_clusters {
                self.collect_indirect_blocks(
                    u32_le(i_block, 12 * 4) as u64,
                    1,
                    &mut cur,
                    num_clusters,
                    &mut raw_extents,
                )?;
            }
            if cur < num_clusters {
                self.collect_indirect_blocks(
                    u32_le(i_block, 13 * 4) as u64,
                    2,
                    &mut cur,
                    num_clusters,
                    &mut raw_extents,
                )?;
            }
            if cur < num_clusters {
                self.collect_indirect_blocks(
                    u32_le(i_block, 14 * 4) as u64,
                    3,
                    &mut cur,
                    num_clusters,
                    &mut raw_extents,
                )?;
            }
        }

        // Explicit holes in this map are unwritten extents. Sparse gaps are
        // added below, after recording reservations, including those past EOF.
        let has_preallocation = raw_extents.iter().any(|(_, phys, _)| phys.is_none());
        raw_extents.sort_by_key(|e| e.0);

        // Fill sparse holes & coalesce contiguous physical runs
        let mut runs: Vec<ExtentRun> = Vec::new();
        let mut vcn = 0u64;

        let push_run = |runs: &mut Vec<ExtentRun>, lcn: Option<u64>, len: u64| {
            if len == 0 {
                return;
            }
            if let Some(last) = runs.last_mut() {
                match (last.lcn, lcn) {
                    (None, None) => {
                        last.len += len;
                        return;
                    }
                    (Some(prev_lcn), Some(cur_lcn)) if prev_lcn + last.len == cur_lcn => {
                        last.len += len;
                        return;
                    }
                    _ => {}
                }
            }
            runs.push(ExtentRun { lcn, len });
        };

        for (lblk, phys, len) in raw_extents {
            if lblk >= num_clusters {
                break;
            }
            if lblk > vcn {
                push_run(&mut runs, None, lblk - vcn);
                vcn = lblk;
            }
            if lblk < vcn
                || phys.is_some_and(|block| block == 0 || block + len > self.sb.blocks_count)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid or overlapping ext4 data extent",
                ));
            }
            let clipped_len = len.min(num_clusters - vcn);
            push_run(&mut runs, phys, clipped_len);
            vcn += clipped_len;
        }
        if vcn < num_clusters {
            push_run(&mut runs, None, num_clusters - vcn);
        }
        Ok((runs, has_preallocation))
    }

    fn read_inode_bytes(&self, raw_inode: &[u8], file_size: u64) -> io::Result<Vec<u8>> {
        if has_inline_data(raw_inode) {
            let head = &raw_inode[EXT4_INLINE_DATA_START..EXT4_INLINE_DATA_END];
            let tail = inline_data_tail(raw_inode)?;
            if file_size > (head.len() + tail.len()) as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated ext4 inline file data",
                ));
            }
            let mut data = head.to_vec();
            data.extend_from_slice(tail);
            data.truncate(file_size as usize);
            return Ok(data);
        }
        let (runs, _) = self.get_inode_extents(raw_inode, file_size)?;
        self.read_runs_bytes(runs, file_size)
    }

    fn read_runs_bytes(&self, runs: Vec<ExtentRun>, file_size: u64) -> io::Result<Vec<u8>> {
        let mut out = vec![0u8; file_size as usize];
        let mut pos = 0usize;
        let mut blk = [0u8; 4096];
        for run in runs {
            for i in 0..run.len {
                let rem = (file_size as usize).saturating_sub(pos);
                if rem == 0 {
                    break;
                }
                let take = rem.min(BLOCK_SIZE as usize);
                if let Some(lcn) = run.lcn {
                    self.read_block(lcn + i, &mut blk)?;
                    out[pos..pos + take].copy_from_slice(&blk[..take]);
                }
                pos += take;
            }
        }
        Ok(out)
    }

    fn read_dir_entries(&self, raw_inode: &[u8], dir_size: u64) -> io::Result<Vec<(String, u32)>> {
        let mut entries = Vec::new();
        if has_inline_data(raw_inode) {
            // The first four inline bytes store the parent inode. The head
            // and the system.data value are separate directory entry areas.
            append_dir_entries(
                &raw_inode[EXT4_INLINE_DATA_START + 4..EXT4_INLINE_DATA_END],
                &mut entries,
            )?;
            append_dir_entries(inline_data_tail(raw_inode)?, &mut entries)?;
            return Ok(entries);
        }

        let (runs, _) = self.get_inode_extents(raw_inode, dir_size)?;
        let mut blk = [0u8; 4096];

        for run in runs {
            for i in 0..run.len {
                let Some(lcn) = run.lcn else { continue };
                self.read_block(lcn + i, &mut blk)?;
                append_dir_entries(&blk, &mut entries)?;
            }
        }
        Ok(entries)
    }

    pub fn directory_entries(&self, inode: u32) -> io::Result<Vec<(String, u32)>> {
        let raw = self.read_inode_raw(inode)?;
        if u16_le(&raw, 0) & S_IFMT != S_IFDIR {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected an ext4 directory",
            ));
        }
        self.read_dir_entries(&raw, u64::from(u32_le(&raw, 4)))
    }

    fn read_dos_attributes(&self, raw: &[u8]) -> io::Result<u32> {
        let inline = dos_xattr::inline(raw, inode_extra_end(raw)?)?;
        let block = u64::from(u32_le(raw, 0x68)) | (u64::from(u16_le(raw, 0x76)) << 32);
        if block == 0 {
            return Ok(inline.unwrap_or(0));
        }
        let mut bytes = [0; 4096];
        self.read_block(block, &mut bytes)?;
        let external = dos_xattr::external(&bytes)?;
        if inline.is_some() && external.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate ext4 DOS attributes",
            ));
        }
        Ok(inline.or(external).unwrap_or(0))
    }

    pub fn inode_dos_attributes(&self, inode: u32) -> io::Result<u32> {
        self.read_dos_attributes(&self.read_inode_raw(inode)?)
    }

    pub fn inode_mode(&self, inode: u32) -> io::Result<u16> {
        Ok(u16_le(&self.read_inode_raw(inode)?, 0))
    }

    pub fn inode_times(&self, inode: u32) -> io::Result<InodeTimes> {
        read_times(&self.read_inode_raw(inode)?)
    }

    pub fn verify_symlink(&self, inode: u32, expected: &[u8]) -> io::Result<()> {
        let raw = self.read_inode_raw(inode)?;
        let size = u64::from(u32_le(&raw, 4));
        let mismatch = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "ext4 symlink differs from source",
            )
        };
        if u16_le(&raw, 0) & S_IFMT != S_IFLNK || size != expected.len() as u64 {
            return Err(mismatch());
        }
        if size < 60 && u32_le(&raw, 0x1c) == 0 && !has_inline_data(&raw) {
            if &raw[0x28..0x28 + size as usize] != expected {
                return Err(mismatch());
            }
        } else if self.read_inode_bytes(&raw, size)? != expected {
            return Err(mismatch());
        }
        Ok(())
    }

    pub fn verify_regular_file_size(&self, inode: u32, source_size: u64) -> io::Result<()> {
        check_regular_file_size(&self.read_inode_raw(inode)?, source_size)
    }

    pub fn verify_regular_file(
        &self,
        inode: u32,
        source_size: u64,
        source: &mut impl Read,
        buffers: &mut [[u8; 65536]; 2],
    ) -> io::Result<()> {
        let raw = self.read_inode_raw(inode)?;
        check_regular_file_size(&raw, source_size)?;
        let size = source_size;
        let mismatch = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "ext4 file content differs from source",
            )
        };
        let [expected, actual] = buffers;
        if has_inline_data(&raw) {
            let bytes = self.read_inode_bytes(&raw, size)?;
            source.read_exact(&mut expected[..bytes.len()])?;
            if expected[..bytes.len()] != bytes {
                return Err(mismatch());
            }
            return Ok(());
        }

        let mut remaining = size;
        for run in self.get_inode_extents(&raw, size)?.0 {
            let mut offset = run.lcn.map(|block| block * BLOCK_SIZE);
            let mut left = remaining.min(run.len * BLOCK_SIZE);
            remaining -= left;
            while left > 0 {
                let length = left.min(actual.len() as u64) as usize;
                source.read_exact(&mut expected[..length])?;
                let matches = if let Some(byte) = offset.as_mut() {
                    read_exact_at(self.file, *byte, &mut actual[..length])?;
                    *byte += length as u64;
                    actual[..length] == expected[..length]
                } else {
                    expected[..length].iter().all(|&byte| byte == 0)
                };
                if !matches {
                    return Err(mismatch());
                }
                left -= length as u64;
            }
        }
        if remaining != 0 {
            return Err(mismatch());
        }
        Ok(())
    }

    pub fn scan(&self) -> io::Result<Ext4ScanResult> {
        let dev_clusters = self.dev_bytes / BLOCK_SIZE;
        let ext4_free_map = self.build_ext4_free_map(dev_clusters)?;
        let mut data_map = BitSet::new(dev_clusters);
        let mut nodes: HashMap<u32, FsNode> = HashMap::new();
        let mut visited: HashSet<u32> = HashSet::new();
        let mut stack: Vec<u32> = vec![EXT4_ROOT_INO];
        let mut skipped_special = 0usize;
        let mut preallocated_files = 0usize;
        let mut verity_files = 0usize;

        while let Some(ino) = stack.pop() {
            if !visited.insert(ino) {
                continue;
            }
            let raw = self.read_inode_raw(ino)?;
            if has_inline_data(&raw)
                && self.sb.feature_incompat & EXT4_FEATURE_INCOMPAT_INLINE_DATA == 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "inline inode without ext4 inline_data feature",
                ));
            }
            let mode = u16_le(&raw, 0x00);
            let ftype = mode & S_IFMT;

            let size_lo = u32_le(&raw, 0x04) as u64;
            let size_hi = if ftype == S_IFREG {
                u32_le(&raw, 0x6C) as u64
            } else {
                0
            };
            let file_size = size_lo | (size_hi << 32);

            let times = read_times(&raw)?;

            let kind = match ftype {
                S_IFDIR => {
                    let children = self.read_dir_entries(&raw, file_size)?;
                    for &(_, child_ino) in &children {
                        if !visited.contains(&child_ino) {
                            stack.push(child_ino);
                        }
                    }
                    FsNodeKind::Dir { children }
                }
                S_IFREG => {
                    verity_files += usize::from(u32_le(&raw, 0x20) & EXT4_VERITY_FL != 0);
                    if has_inline_data(&raw) {
                        FsNodeKind::File {
                            size: file_size,
                            inline_data: Some(self.read_inode_bytes(&raw, file_size)?),
                            extents: Vec::new(),
                        }
                    } else {
                        let (extents, has_preallocation) =
                            self.get_inode_extents(&raw, file_size)?;
                        preallocated_files += usize::from(has_preallocation);
                        if file_size <= 512 {
                            FsNodeKind::File {
                                size: file_size,
                                inline_data: Some(self.read_runs_bytes(extents, file_size)?),
                                extents: Vec::new(),
                            }
                        } else {
                            for run in &extents {
                                if let Some(lcn) = run.lcn {
                                    data_map.set_range(lcn, run.len);
                                }
                            }
                            FsNodeKind::File {
                                size: file_size,
                                inline_data: None,
                                extents,
                            }
                        }
                    }
                }
                S_IFLNK => FsNodeKind::Symlink,
                _ => {
                    skipped_special += 1;
                    continue;
                }
            };

            nodes.insert(
                ino,
                FsNode {
                    atime: times.accessed,
                    mtime: times.modified,
                    ctime: times.changed,
                    crtime: times.created,
                    kind,
                    metadata: read_posix_metadata(&raw)?,
                    dos_attributes: self.read_dos_attributes(&raw)?,
                },
            );
        }

        // Retain lost+found like any other directory. Its conventional mode
        // of 0700 is a formatter default in addition to ordinary mode 0755.
        let recovery_inode = match nodes.get(&EXT4_ROOT_INO).map(|node| &node.kind) {
            Some(FsNodeKind::Dir { children }) => children
                .iter()
                .find_map(|(name, inode)| (name == "lost+found").then_some(*inode)),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid ext4 root directory",
                ))
            }
        };

        // Record backup superblock block numbers for post-commit scrubbing
        let mut backup_superblocks = Vec::new();
        for g in 1..self.sb.num_groups {
            if group_has_superblock(g, &self.sb) {
                let blk =
                    self.sb.first_data_block as u64 + g as u64 * self.sb.blocks_per_group as u64;
                if blk < self.sb.blocks_count {
                    backup_superblocks.push(blk);
                }
            }
        }

        let metadata_loss = nodes
            .iter()
            .filter(|&(&inode, node)| {
                let expected_mode = match node.kind {
                    FsNodeKind::Dir { .. } => 0o755,
                    FsNodeKind::File { .. } => 0o644,
                    FsNodeKind::Symlink => return false,
                };
                let meta = node.metadata;
                let recovery_mode = Some(inode) == recovery_inode
                    && matches!(node.kind, FsNodeKind::Dir { .. })
                    && meta.mode == 0o700;
                (meta.mode != expected_mode && !recovery_mode)
                    || meta.uid != 0
                    || meta.gid != 0
                    || meta.xattrs
                    || meta.nonportable_flags
            })
            .count();

        Ok(Ext4ScanResult {
            superblock: self.sb.clone(),
            dev_bytes: self.dev_bytes,
            ext4_free_map,
            data_map,
            nodes,
            backup_superblocks,
            skipped_special,
            metadata_loss,
            preallocated_files,
            verity_files,
        })
    }
}

fn check_regular_file_size(raw: &[u8], source_size: u64) -> io::Result<()> {
    let size = u64::from(u32_le(raw, 4)) | (u64::from(u32_le(raw, 0x6c)) << 32);
    if u16_le(raw, 0) & S_IFMT != S_IFREG || size != source_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "staged ext4 regular file type or size differs from source",
        ));
    }
    Ok(())
}
