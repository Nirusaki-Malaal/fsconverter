//! Versioned stream associations independent of paths and filesystem inode numbers.
use crate::filesystems::ext4::{Ext4ScanResult, FsNodeKind};
use std::collections::{HashMap, HashSet};
use std::io;

pub(crate) const XATTR: &str = "trusted.fsconverter.streams";
pub(crate) const EXT4_NAME: &[u8] = b"fsconverter.streams";
const MAGIC: &[u8] = b"FSCADS01";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Tag {
    Store,
    Owner(u64),
    Carrier { owner: u64, name: Vec<u16> },
}
pub(crate) fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or incomplete fsconverter stream mapping",
    )
}
impl Tag {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        match self {
            Self::Store => bytes.push(0),
            Self::Owner(owner) => {
                bytes.push(1);
                bytes.extend(owner.to_le_bytes());
            }
            Self::Carrier { owner, name } => {
                bytes.push(2);
                bytes.extend(owner.to_le_bytes());
                for unit in name {
                    bytes.extend(unit.to_le_bytes());
                }
            }
        }
        bytes.extend(checksum(&bytes).to_le_bytes());
        bytes
    }
    pub(crate) fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < 13 {
            return Err(invalid());
        }
        let (bytes, crc) = bytes.split_at(bytes.len() - 4);
        if checksum(bytes) != u32::from_le_bytes(crc.try_into().unwrap())
            || !bytes.starts_with(MAGIC)
        {
            return Err(invalid());
        }
        match bytes.get(8) {
            Some(0) if bytes.len() == 9 => Ok(Self::Store),
            Some(1) if bytes.len() == 17 => Ok(Self::Owner(u64::from_le_bytes(
                bytes[9..17].try_into().unwrap(),
            ))),
            Some(2) if (19..=527).contains(&bytes.len()) && bytes.len() % 2 == 1 => {
                let owner = u64::from_le_bytes(bytes[9..17].try_into().unwrap());
                let name: Vec<_> = bytes[17..]
                    .chunks_exact(2)
                    .map(|v| u16::from_le_bytes([v[0], v[1]]))
                    .collect();
                if name.contains(&0) || String::from_utf16(&name).is_err() {
                    return Err(invalid());
                }
                Ok(Self::Carrier { owner, name })
            }
            _ => Err(invalid()),
        }
    }
}

fn checksum(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82f63b78u32 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

#[derive(Default)]
pub(crate) struct Layout {
    pub streams: HashMap<u32, Vec<(Vec<u16>, u32)>>,
    pub excluded: HashSet<u32>,
}
impl Layout {
    /// Validate the entire association graph before excluding any carrier inode.
    pub(crate) fn scan(scan: &Ext4ScanResult) -> io::Result<Self> {
        let mut result = Self::default();
        let mut owners = HashMap::new();
        let mut carriers = Vec::new();
        let mut stores = Vec::new();
        let mut links = HashMap::<u32, usize>::new();
        for (&inode, node) in &scan.nodes {
            if let FsNodeKind::Dir { children } = &node.kind {
                for (_, child) in children {
                    *links.entry(*child).or_default() += 1;
                }
            }
            match &node.stream_tag {
                Some(Tag::Store) if matches!(node.kind, FsNodeKind::Dir { .. }) => {
                    stores.push(inode)
                }
                Some(Tag::Owner(id)) if !matches!(node.kind, FsNodeKind::Symlink) => {
                    if owners.insert(*id, inode).is_some() {
                        return Err(invalid());
                    }
                }
                Some(Tag::Carrier { owner, name })
                    if matches!(node.kind, FsNodeKind::File { .. }) =>
                {
                    carriers.push((inode, *owner, name.clone()));
                }
                None => (),
                _ => return Err(invalid()),
            }
        }
        if stores.is_empty() && owners.is_empty() && carriers.is_empty() {
            return Ok(result);
        }
        if stores.len() != 1 || carriers.is_empty() {
            return Err(invalid());
        }
        let store = stores[0];
        let FsNodeKind::Dir { children: root } = &scan.nodes[&2].kind else {
            return Err(invalid());
        };
        if !root.iter().any(|(_, ino)| *ino == store) || links.get(&store) != Some(&1) {
            return Err(invalid());
        }
        let FsNodeKind::Dir { children } = &scan.nodes[&store].kind else {
            return Err(invalid());
        };
        let child_set: HashSet<_> = children.iter().map(|(_, ino)| *ino).collect();
        if children.len() != carriers.len() || child_set.len() != carriers.len() {
            return Err(invalid());
        }
        let mut names = HashSet::new();
        for (inode, owner, name) in carriers {
            let host = *owners.get(&owner).ok_or_else(invalid)?;
            if !child_set.contains(&inode)
                || links.get(&inode) != Some(&1)
                || !names.insert((host, name.clone()))
            {
                return Err(invalid());
            }
            result.streams.entry(host).or_default().push((name, inode));
            result.excluded.insert(inode);
        }
        if result.streams.len() != owners.len() {
            return Err(invalid());
        }
        result.excluded.insert(store);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mounted_mapping_rejects_corruption_extra_links_and_untracked_data() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let store = root.join("store");
        std::fs::create_dir(&store).unwrap();
        let host = root.join("host");
        std::fs::write(&host, b"main").unwrap();
        let carrier = store.join("value");
        std::fs::write(&carrier, b"stream").unwrap();
        let tag = Tag::Carrier {
            owner: 7,
            name: "Zone.Identifier".encode_utf16().collect(),
        }
        .encode();
        xattr::set(&store, XATTR, &Tag::Store.encode()).unwrap();
        xattr::set(&host, XATTR, &Tag::Owner(7).encode()).unwrap();
        xattr::set(&carrier, XATTR, &tag).unwrap();
        assert_eq!(Mounted::read(root).unwrap().owners.len(), 1);
        let mut damaged = tag.clone();
        damaged[10] ^= 1;
        xattr::set(&carrier, XATTR, &damaged).unwrap();
        assert!(Mounted::read(root).is_err());
        xattr::set(&carrier, XATTR, &tag).unwrap();
        std::fs::hard_link(&carrier, root.join("external-link")).unwrap();
        assert!(Mounted::read(root).is_err());
        std::fs::remove_file(root.join("external-link")).unwrap();
        std::fs::write(store.join("untracked"), b"must not disappear").unwrap();
        assert!(Mounted::read(root).is_err());
        std::fs::remove_file(store.join("untracked")).unwrap();
        let duplicate = root.join("duplicate-owner");
        std::fs::write(&duplicate, b"other").unwrap();
        xattr::set(&duplicate, XATTR, &Tag::Owner(7).encode()).unwrap();
        assert!(Mounted::read(root).is_err());
    }

    #[test]
    fn tags_round_trip_and_reject_damage() {
        for tag in [
            Tag::Store,
            Tag::Owner(57),
            Tag::Carrier {
                owner: 57,
                name: "$DATA λ".encode_utf16().collect(),
            },
        ] {
            assert_eq!(Tag::decode(&tag.encode()).unwrap(), tag);
            for n in 0..tag.encode().len() {
                assert!(Tag::decode(&tag.encode()[..n]).is_err());
            }
        }
        let mut value = Tag::Store.encode();
        value.push(0);
        assert!(Tag::decode(&value).is_err());
        assert!(Tag::decode(
            &Tag::Carrier {
                owner: 1,
                name: vec![0xd800]
            }
            .encode()
        )
        .is_err());
    }
}

/// Discover path-independent associations on a mounted Linux source. Carrier
/// files must remain confined to one tagged root directory with one link each.
#[derive(Default)]
pub(crate) struct Mounted {
    pub store: Option<std::path::PathBuf>,
    pub owners: HashMap<u64, (std::path::PathBuf, Vec<(String, std::path::PathBuf)>)>,
}
impl Mounted {
    pub(crate) fn read(root: &std::path::Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let mut result = Self::default();
        let mut pending = vec![root.to_path_buf()];
        let mut seen = HashSet::new();
        let mut owner_nodes = HashMap::new();
        let mut carriers = Vec::new();
        let mut store_children = HashSet::new();
        while let Some(path) = pending.pop() {
            let metadata = path.symlink_metadata()?;
            let relative = path
                .strip_prefix(root)
                .map_err(|_| invalid())?
                .to_path_buf();
            if metadata.is_dir() {
                for entry in path.read_dir()? {
                    pending.push(entry?.path());
                }
            }
            let tag = xattr::get(&path, XATTR)?
                .map(|value| Tag::decode(&value))
                .transpose()?;
            match tag {
                Some(Tag::Store) if metadata.is_dir() && relative.components().count() == 1 => {
                    if result.store.replace(relative.clone()).is_some() {
                        return Err(invalid());
                    }
                    for entry in path.read_dir()? {
                        store_children.insert(
                            entry?
                                .path()
                                .strip_prefix(root)
                                .map_err(|_| invalid())?
                                .to_path_buf(),
                        );
                    }
                }
                Some(Tag::Owner(id)) if metadata.is_dir() || metadata.is_file() => {
                    if let Some(prior) = owner_nodes.insert(id, metadata.ino()) {
                        if prior != metadata.ino() {
                            return Err(invalid());
                        }
                    }
                    result.owners.entry(id).or_insert((relative, Vec::new()));
                }
                Some(Tag::Carrier { owner, name })
                    if metadata.is_file() && metadata.nlink() == 1 =>
                {
                    if !seen.insert(metadata.ino()) {
                        return Err(invalid());
                    }
                    carriers.push((
                        owner,
                        String::from_utf16(&name).map_err(|_| invalid())?,
                        relative,
                    ));
                }
                None => (),
                _ => return Err(invalid()),
            }
        }
        if result.store.is_none() && result.owners.is_empty() && carriers.is_empty() {
            return Ok(result);
        }
        let store = result.store.as_ref().ok_or_else(invalid)?;
        if carriers.is_empty() || carriers.len() != store_children.len() {
            return Err(invalid());
        }
        let mut names = HashSet::new();
        for (owner, name, path) in carriers {
            if path.parent() != Some(store.as_path())
                || !store_children.remove(&path)
                || !names.insert((owner, name.clone()))
            {
                return Err(invalid());
            }
            result
                .owners
                .get_mut(&owner)
                .ok_or_else(invalid)?
                .1
                .push((name, path));
        }
        if result
            .owners
            .values()
            .any(|(_, streams)| streams.is_empty())
            || !store_children.is_empty()
        {
            return Err(invalid());
        }
        Ok(result)
    }
}
