//! Translate named DATA attributes into tagged Linux companion inodes.
//! Nonresident payload is rebound at the same physical blocks. Only resident
//! values are materialized, and only through the recoverable snapshot.
use crate::image::bitmap::BitSet;
use crate::image::file_blocks::{DataRun, FileBlocks, SourceBlocks};
use crate::metadata::streams::{invalid, Tag, XATTR};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(crate) fn names(path: &Path) -> io::Result<impl Iterator<Item = OsString>> {
    Ok(xattr::list(path)?.filter(|name| name.as_bytes().starts_with(b"user.")))
}
pub(crate) struct Stream {
    pub owner: PathBuf,
    pub owner_id: u64,
    pub name: String,
    pub relative: PathBuf,
    pub blocks: FileBlocks,
    resident: Option<Vec<u8>>,
}
#[derive(Default)]
pub(crate) struct Plan {
    pub store: Option<String>,
    pub streams: Vec<Stream>,
}
impl Plan {
    pub(crate) fn read_cached(
        device: &Path,
        root: &Path,
        source: &mut SourceBlocks,
        reports: &mut super::data_attributes::Reports,
    ) -> io::Result<Self> {
        if !crate::engine::mixed::enabled() {
            return Ok(Self::default());
        }
        let mut plan = Self::default();
        let mut suffix = 0u64;
        let store = loop {
            let name = format!(".fsconverter-streams-{suffix}");
            // symlink_metadata also detects dangling links, avoiding collisions.
            match root.join(&name).symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => break name,
                Ok(_) => suffix = suffix.checked_add(1).ok_or_else(invalid)?,
                Err(e) => return Err(e),
            }
        };
        let mut pending = vec![root.to_path_buf()];
        let mut visited = HashSet::new();
        while let Some(path) = pending.pop() {
            let meta = path.symlink_metadata()?;
            if !visited.insert(meta.ino()) {
                continue;
            }
            if meta.is_dir() {
                for entry in path.read_dir()? {
                    pending.push(entry?.path());
                }
            }
            // Linux xattr names have a smaller limit than NTFS stream names.
            // Enumerate DATA attributes directly so 255-unit names are valid.
            let mut attributes = reports.read(device, meta.ino(), source.payload.len())?;
            attributes.remove("");
            let mut attributes: Vec<_> = attributes.into_iter().collect();
            attributes.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, blocks) in attributes {
                for run in &blocks.runs {
                    if let Some(start) = run.disk_cluster {
                        for cluster in start..start + run.clusters {
                            if source.payload.get(cluster) {
                                return Err(invalid());
                            }
                            source.payload.set(cluster);
                        }
                    }
                }
                let resident = if blocks.bytes != 0 && blocks.runs.is_empty() {
                    let bytes = crate::image::io::capture(
                        std::process::Command::new("ntfscat")
                            .args(["-i", &meta.ino().to_string(), "-n", &name])
                            .arg(device),
                    )?
                    .stdout;
                    if bytes.len() as u64 != blocks.bytes {
                        return Err(invalid());
                    }
                    Some(bytes)
                } else {
                    None
                };
                let relative = PathBuf::from(&store).join(format!("stream-{}", plan.streams.len()));
                plan.streams.push(Stream {
                    owner: path
                        .strip_prefix(root)
                        .map_err(|_| invalid())?
                        .to_path_buf(),
                    owner_id: meta.ino(),
                    name,
                    relative,
                    blocks,
                    resident,
                });
            }
        }
        if !plan.streams.is_empty() {
            plan.store = Some(store);
        }
        Ok(plan)
    }
    pub(crate) fn materialize(
        &mut self,
        snapshot: &File,
        source: &mut SourceBlocks,
        free: &BitSet,
        size: u64,
    ) -> io::Result<()> {
        let mut next = (size / 4096).min(free.len());
        let mut bytes = 0u64;
        for stream in &mut self.streams {
            let Some(data) = &stream.resident else {
                continue;
            };
            let cluster = loop {
                next = next.checked_sub(1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::StorageFull,
                        "no free cluster for resident alternate stream",
                    )
                })?;
                if next >= 256
                    && !(16384..16400).contains(&next)
                    && !(67108864..67108880).contains(&next)
                    && free.get(next)
                    && !source.payload.get(next)
                {
                    break next;
                }
            };
            let mut padded = [0; 4096];
            padded[..data.len()].copy_from_slice(data);
            snapshot.write_all_at(&padded, cluster * 4096)?;
            let mut readback = [0; 4096];
            snapshot.read_exact_at(&mut readback, cluster * 4096)?;
            if padded != readback {
                return Err(invalid());
            }
            source.payload.set(cluster);
            stream.blocks.runs.push(DataRun {
                logical_cluster: 0,
                disk_cluster: Some(cluster),
                clusters: 1,
            });
            bytes += data.len() as u64;
        }
        if !self.streams.is_empty() {
            snapshot.sync_all()?;
            println!("Translated {} alternate streams: {bytes} resident bytes rewritten; nonresident stream blocks reused.",self.streams.len());
        }
        Ok(())
    }
    pub(crate) fn scaffold(&self, root: &Path) -> io::Result<()> {
        if let Some(store) = &self.store {
            fs::create_dir(root.join(store))?;
            fs::set_permissions(root.join(store), fs::Permissions::from_mode(0o700))?;
            for stream in &self.streams {
                File::create_new(root.join(&stream.relative))?;
            }
        }
        Ok(())
    }
    pub(crate) fn tag(&self, root: &Path) -> io::Result<()> {
        if let Some(store) = &self.store {
            set_tag(&root.join(store), &Tag::Store)?;
            for stream in &self.streams {
                set_tag(&root.join(&stream.owner), &Tag::Owner(stream.owner_id))?;
                let out = root.join(&stream.relative);
                fs::set_permissions(&out, fs::Permissions::from_mode(0o600))?;
                set_tag(
                    &out,
                    &Tag::Carrier {
                        owner: stream.owner_id,
                        name: stream.name.encode_utf16().collect(),
                    },
                )?;
            }
        }
        Ok(())
    }
    /// Compare stream bytes independently of the optional full-tree verifier.
    pub(crate) fn verify(&self, device: &File, root: &Path) -> io::Result<()> {
        let mut buffer = [0; 65536];
        let mut observed = [0; 65536];
        for stream in &self.streams {
            let path = root.join(&stream.relative);
            let metadata = path.symlink_metadata()?;
            if !metadata.is_file() || metadata.len() != stream.blocks.bytes {
                return Err(invalid());
            }
            let target = File::open(path)?;
            if let Some(bytes) = &stream.resident {
                target.read_exact_at(&mut observed[..bytes.len()], 0)?;
                if &observed[..bytes.len()] != bytes {
                    return Err(invalid());
                }
            } else {
                let mut remaining = stream.blocks.bytes;
                for run in &stream.blocks.runs {
                    let mut offset = 0;
                    let len = remaining.min(run.clusters * 4096);
                    while offset < len {
                        let count = (len - offset).min(buffer.len() as u64) as usize;
                        if let Some(disk) = run.disk_cluster {
                            device.read_exact_at(&mut buffer[..count], disk * 4096 + offset)?;
                        } else {
                            buffer[..count].fill(0);
                        }
                        target.read_exact_at(
                            &mut observed[..count],
                            run.logical_cluster * 4096 + offset,
                        )?;
                        if buffer[..count] != observed[..count] {
                            return Err(invalid());
                        }
                        offset += count as u64;
                    }
                    remaining -= len;
                }
                if remaining != 0 {
                    return Err(invalid());
                }
            }
            let owner = xattr::get(root.join(&stream.owner), XATTR)?.ok_or_else(invalid)?;
            if Tag::decode(&owner)? != Tag::Owner(stream.owner_id) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
fn set_tag(path: &Path, tag: &Tag) -> io::Result<()> {
    let value = tag.encode();
    xattr::set(path, XATTR, &value)?;
    if xattr::get(path, XATTR)?.as_deref() != Some(&value) {
        return Err(invalid());
    }
    Ok(())
}

/// Check restored ADS bytes against their original Linux companion files.
pub(crate) fn verify_restored(
    root: &Path,
    device: &Path,
    mapping: &crate::metadata::streams::Mounted,
    identities: &std::collections::HashMap<PathBuf, u64>,
) -> io::Result<()> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut expected = [0; 65536];
    let mut actual = [0; 65536];
    for (owner, streams) in mapping.owners.values() {
        let inode = *identities.get(owner).ok_or_else(invalid)?;
        let actual_streams = read_named_metadata(device, inode)?;
        let wanted: HashSet<_> = streams.iter().map(|(name, _)| name.clone()).collect();
        if actual_streams.keys().cloned().collect::<HashSet<_>>() != wanted {
            return Err(invalid());
        }
        for (name, carrier) in streams {
            let mut source = File::open(root.join(carrier))?;
            if actual_streams[name].bytes != source.metadata()?.len() {
                return Err(invalid());
            }
            let mut child = Command::new("ntfscat")
                .args(["-i", &inode.to_string(), "-n", name])
                .arg(device)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let mut output = child.stdout.take().ok_or_else(invalid)?;
            let checked = (|| -> io::Result<()> {
                loop {
                    let n = source.read(&mut expected)?;
                    if n == 0 {
                        if output.read(&mut actual[..1])? != 0 {
                            return Err(invalid());
                        }
                        break;
                    }
                    output.read_exact(&mut actual[..n])?;
                    if expected[..n] != actual[..n] {
                        return Err(invalid());
                    }
                }
                Ok(())
            })();
            if checked.is_err() {
                let _ = child.kill();
            }
            drop(output);
            let status = child.wait()?;
            checked?;
            if !status.success() {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

pub(crate) fn restored_identities(
    target: &Path,
    mapping: &crate::metadata::streams::Mounted,
) -> io::Result<std::collections::HashMap<PathBuf, u64>> {
    let mut ids = std::collections::HashMap::new();
    for (owner, _) in mapping.owners.values() {
        let host = target.join(owner);
        ids.insert(owner.clone(), host.symlink_metadata()?.ino());
    }
    Ok(ids)
}

pub(crate) fn read_named_metadata(
    device: &Path,
    inode: u64,
) -> io::Result<std::collections::HashMap<String, FileBlocks>> {
    let mut boot = [0; 512];
    File::open(device)?.read_exact_at(&mut boot, 0)?;
    let clusters = (crate::image::checks::ntfs_volume_bytes(&boot)? - 512) / 4096;
    let mut data = super::data_attributes::read(device, inode, clusters)?;
    data.remove("");
    Ok(data)
}
