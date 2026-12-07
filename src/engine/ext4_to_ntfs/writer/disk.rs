use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use crate::image::bitmap::BitSet;
use crate::filesystems::ext4::{Ext4ScanResult, ExtentRun, FsNodeKind, BLOCK_SIZE};
use super::super::format::CLUSTER_SIZE;

pub(super) fn write_all_at(file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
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

/// Allocates and writes NTFS data in clusters that were free on the ext4 image.
pub(super) struct SafeDiskWriter<'a> {
    file: &'a File,
    dry_run: bool,
    volume_clusters: u64,
    /// Mutable allocator bitmap of remaining free ext4 clusters (< volume_clusters).
    alloc_free: BitSet,
    /// Immutable snapshot of clusters originally free in ext4 (for hard safety assertions).
    orig_ext4_free: BitSet,
    /// Clusters allocated & written for NTFS metadata.
    pub(super) ntfs_meta_map: BitSet,
    alloc_hint: u64,
    pub(super) bytes_written: u64,
}

impl<'a> SafeDiskWriter<'a> {
    pub(super) fn new(
        file: &'a File,
        dry_run: bool,
        volume_clusters: u64,
        mut ext4_free_map: BitSet,
    ) -> Self {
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

    pub(super) fn alloc_runs(
        &mut self,
        needed: u64,
        mark_meta: bool,
    ) -> io::Result<Vec<ExtentRun>> {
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

    pub(super) fn write_runs(&mut self, runs: &[ExtentRun], data: &[u8]) -> io::Result<()> {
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

    pub(super) fn alloc_and_write(&mut self, data: &[u8]) -> io::Result<Vec<ExtentRun>> {
        let needed = ((data.len() + CLUSTER_SIZE - 1) / CLUSTER_SIZE) as u64;
        let runs = self.alloc_runs(needed, true)?;
        self.write_runs(&runs, data)?;
        Ok(runs)
    }

    /// Stream cluster contents from `tmpl_file` at `src_runs` into freshly allocated free ext4 clusters.
    pub(super) fn alloc_and_stream_from(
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
pub(super) fn evacuate_reserved_clusters(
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
