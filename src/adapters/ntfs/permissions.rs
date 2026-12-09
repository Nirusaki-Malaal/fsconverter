//! POSIX projection of NTFS security descriptors via an explicit SID map.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{chownat, AtFlags, Gid, Uid, CWD};

use crate::filesystems::ntfs::dos_attributes;

const POSIX_ACLS: [&str; 2] = ["system.posix_acl_access", "system.posix_acl_default"];
const ORIGINAL_DESCRIPTOR: &str = "trusted.fsconverter.ntfs_acl";
const MAX_MAPPING_BYTES: u64 = 1024 * 1024;

pub struct Mapping {
    file: tempfile::NamedTempFile,
    sids: HashMap<String, (Option<u32>, Option<u32>)>,
}

impl Mapping {
    pub fn open(path: &Path) -> io::Result<Self> {
        let input = File::from(rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )?);
        if !input.metadata()?.is_file() {
            return Err(invalid("the NTFS SID map must be a regular file"));
        }
        let mut contents = String::new();
        input
            .take(MAX_MAPPING_BYTES + 1)
            .read_to_string(&mut contents)?;
        if contents.len() as u64 > MAX_MAPPING_BYTES {
            return Err(invalid("the NTFS SID map is too large"));
        }
        let mut sids = HashMap::new();
        let mut file = tempfile::NamedTempFile::new_in("/tmp")?;
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fields: Vec<_> = line.split(':').collect();
            let [uid, gid, sid] = fields.as_slice() else {
                return Err(invalid("expected UID:GID:SID in the NTFS mapping file"));
            };
            let valid_id =
                |id: &str| id.is_empty() || id.parse::<u32>().is_ok_and(|id| id != u32::MAX);
            if (!valid_id(uid) || !valid_id(gid))
                || (uid.is_empty() && gid.is_empty())
                || !valid_sid(sid)
                || sids
                    .insert((*sid).to_owned(), (uid.parse().ok(), gid.parse().ok()))
                    .is_some()
            {
                return Err(invalid(
                    "expected one explicit numeric UID/GID mapping per Windows SID",
                ));
            }
            writeln!(file, "{uid}:{gid}:{sid}")?;
        }
        if sids.is_empty() {
            return Err(invalid("the NTFS SID map contains no mappings"));
        }
        Ok(Self { file, sids })
    }

    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    fn check_sid(&self, sid: &str) -> io::Result<()> {
        // These well-known ACE subjects have special meaning in the projection.
        if self.sids.contains_key(sid)
            || matches!(sid, "S-1-1-0" | "S-1-3-0" | "S-1-3-1" | "S-1-3-4")
        {
            return Ok(());
        }
        Err(invalid(format!("unmapped Windows SID {sid}")))
    }
}

fn valid_sid(sid: &str) -> bool {
    let Some(tail) = sid.strip_prefix("S-1-") else {
        return false;
    };
    let mut parts = tail.split('-');
    parts.next().is_some_and(|part| {
        part.parse::<u64>()
            .is_ok_and(|authority| authority < (1 << 48))
    }) && (1..=15).contains(&parts.clone().count())
        && parts.all(|part| part.parse::<u32>().is_ok())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn sid_at(bytes: &[u8], offset: usize) -> io::Result<String> {
    let sid = bytes
        .get(offset..)
        .filter(|sid| sid.len() >= 8 && sid[0] == 1 && sid[1] <= 15)
        .ok_or_else(|| invalid("invalid SID in NTFS security descriptor"))?;
    let authority = sid[2..8]
        .iter()
        .fold(0u64, |value, &byte| (value << 8) | u64::from(byte));
    let mut text = format!("S-1-{authority}");
    for part in sid
        .get(8..8 + usize::from(sid[1]) * 4)
        .ok_or_else(|| invalid("truncated SID in NTFS security descriptor"))?
        .chunks_exact(4)
    {
        text.push('-');
        text.push_str(&u32::from_le_bytes(part.try_into().unwrap()).to_string());
    }
    Ok(text)
}

fn descriptor(source: &Path) -> io::Result<Vec<u8>> {
    // Some NTFS-3G builds fail the size probe for the root descriptor.
    let mut bytes = vec![0u8; 65536];
    let len = rustix::fs::lgetxattr(source, "system.ntfs_acl", bytes.as_mut_slice())?;
    bytes.truncate(len);
    if bytes.len() < 20 || bytes[0] != 1 || bytes[3] & 0x80 == 0 {
        return Err(invalid(
            "NTFS driver did not expose a valid security descriptor",
        ));
    }
    Ok(bytes)
}

pub(crate) fn check(source: &Path, mapping: &Mapping) -> io::Result<()> {
    let bytes = descriptor(source)?;
    let offset = |index| u32::from_le_bytes(bytes[index..index + 4].try_into().unwrap()) as usize;
    let metadata = source.symlink_metadata()?;
    for (index, expected) in [(4, metadata.uid()), (8, metadata.gid())] {
        let principal = offset(index);
        if principal < 20 {
            return Err(invalid("NTFS security descriptor has no owner or group"));
        }
        let sid = sid_at(&bytes, principal)?;
        let mapped = mapping
            .sids
            .get(&sid)
            .and_then(|&(uid, gid)| if index == 4 { uid } else { gid });
        if mapped != Some(expected) {
            return Err(invalid(format!(
                "Windows owner or group {sid} has no matching Linux ID"
            )));
        }
    }
    let dacl = offset(16);
    if dacl < 20 || bytes[2] & 4 == 0 {
        return Err(invalid(
            "an absent or null Windows DACL cannot be safely projected",
        ));
    }
    let acl = bytes
        .get(dacl..)
        .filter(|acl| acl.len() >= 8)
        .ok_or_else(|| invalid("invalid NTFS discretionary ACL"))?;
    let size = usize::from(u16::from_le_bytes([acl[2], acl[3]]));
    let count = u16::from_le_bytes([acl[4], acl[5]]);
    let mut entries = acl
        .get(8..size)
        .ok_or_else(|| invalid("invalid NTFS ACL size"))?;
    for _ in 0..count {
        let header = entries
            .get(..8)
            .ok_or_else(|| invalid("truncated NTFS access entry"))?;
        let size = usize::from(u16::from_le_bytes([header[2], header[3]]));
        if !matches!(header[0], 0 | 1) || size < 16 {
            return Err(invalid(
                "Windows object-specific or conditional ACL entries cannot be projected",
            ));
        }
        let entry = entries
            .get(..size)
            .ok_or_else(|| invalid("invalid NTFS access entry size"))?;
        mapping.check_sid(&sid_at(entry, 8)?)?;
        entries = &entries[size..];
    }
    // Query both attributes so an ACL-disabled build fails before copying.
    for &name in acl_names(&metadata) {
        xattr::get(source, name)?;
    }
    Ok(())
}

pub fn restore_tree(source: &Path, target: &Path) -> io::Result<()> {
    let mut pending = vec![PathBuf::new()];
    let mut seen = HashSet::new();
    while let Some(relative) = pending.pop() {
        let from = source.join(&relative);
        let to = target.join(&relative);
        let metadata = from.symlink_metadata()?;
        if metadata.is_dir() {
            for entry in from.read_dir()? {
                pending.push(relative.join(entry?.file_name()));
            }
        }
        if seen.insert(metadata.ino()) {
            restore_entry(&from, &to, &metadata)
                .map_err(|err| io::Error::new(err.kind(), format!("{relative:?}: {err}")))?;
        }
    }
    Ok(())
}

fn acl_names(metadata: &fs::Metadata) -> &[&str] {
    &POSIX_ACLS[..if metadata.is_dir() { 2 } else { 1 }]
}

fn restore_entry(from: &Path, to: &Path, source: &fs::Metadata) -> io::Result<()> {
    let mode = source.mode() & 0o7777;
    if source.is_file() && mode & 0o6000 != 0 {
        return Err(invalid(
            "the projected permissions contain setuid or setgid bits",
        ));
    }
    if source.is_file()
        && mode & 0o222 != 0
        && dos_attributes::read_import_flags(from)? & dos_attributes::READ_ONLY != 0
    {
        return Err(invalid(
            "the projected ACL grants write access to a DOS read-only file",
        ));
    }
    chownat(
        CWD,
        to,
        Some(Uid::from_raw(source.uid())),
        Some(Gid::from_raw(source.gid())),
        AtFlags::SYMLINK_NOFOLLOW,
    )?;
    fs::set_permissions(to, fs::Permissions::from_mode(mode))?;
    for &name in acl_names(source) {
        let expected = xattr::get(from, name)?.filter(|bytes| {
            // Linux stores an access ACL with only owner/group/other as mode bits.
            name != POSIX_ACLS[0]
                || bytes.len() != 28
                || bytes[4..]
                    .chunks_exact(8)
                    .map(|entry| entry[0])
                    .ne([1, 4, 32])
        });
        if let Some(bytes) = &expected {
            xattr::set(to, name, bytes)?;
        } else if xattr::get(to, name)?.is_some() {
            xattr::remove(to, name)?;
        }
        if xattr::get(to, name)? != expected {
            return Err(invalid(format!("destination differs for {name}")));
        }
    }
    let original = descriptor(from)?;
    xattr::set(to, ORIGINAL_DESCRIPTOR, &original)?;
    if xattr::get(to, ORIGINAL_DESCRIPTOR)?.as_deref() != Some(&original) {
        return Err(invalid(
            "could not verify the archived NTFS security descriptor",
        ));
    }
    let result = to.symlink_metadata()?;
    if result.uid() != source.uid()
        || result.gid() != source.gid()
        || result.mode() & 0o7777 != mode
    {
        return Err(invalid(
            "the destination mode or ownership differs from the POSIX projection",
        ));
    }
    Ok(())
}
