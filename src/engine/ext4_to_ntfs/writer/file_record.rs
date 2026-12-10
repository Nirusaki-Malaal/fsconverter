use std::io;

use super::super::format::{
    assemble_mft_record, build_attrlist_entry, build_non_resident_attr, build_resident_attr,
    build_standard_info, encode_runlist, make_mft_ref, resident_attr_size, split_runlist_chunks,
    unix_to_ntfs_time, ATTR_IS_SPARSE, AT_ATTRIBUTE_LIST, AT_DATA, AT_FILE_NAME,
    AT_STANDARD_INFORMATION, FILE_ATTR_ARCHIVE, FILE_ATTR_SPARSE_FILE, MFT_ATTRS_OFFSET,
    MFT_END_ATTR_SIZE, MFT_RECORD_SIZE, MFT_REC_IN_USE,
};
use crate::adapters::ntfs::{accepts_link_count, MAX_LINK_NAMES};
use crate::filesystems::ext4::{ExtentRun, FsNode, BLOCK_SIZE};

use super::disk::SafeDiskWriter;

type Record = [u8; MFT_RECORD_SIZE];
const ATTR_SPACE: usize = MFT_RECORD_SIZE - MFT_ATTRS_OFFSET - MFT_END_ATTR_SIZE;

pub(super) struct FileData<'a> {
    pub(super) size: u64,
    pub(super) inline: Option<&'a [u8]>,
    pub(super) extents: &'a [ExtentRun],
}

impl FileData<'_> {
    fn attribute(&self, id: u16, vcn: u64, runs: &[ExtentRun]) -> Vec<u8> {
        self.named_attribute(&[], id, vcn, runs)
    }
    fn sparse(&self) -> bool {
        self.inline.is_none() && self.extents.iter().any(|run| run.lcn.is_none())
    }

    pub(super) fn named_attribute(&self, name: &[u16], id: u16, vcn: u64, runs: &[ExtentRun]) -> Vec<u8> {
        if let Some(data) = self.inline {
            return build_resident_attr(AT_DATA, name, 0, id, data);
        }
        let clusters: u64 = runs.iter().map(|run| run.len).sum();
        let first = vcn == 0;
        let sparse = self.sparse();
        let flags = if sparse { ATTR_IS_SPARSE } else { 0 };
        let allocated = if first {
            self.extents.iter().map(|run| run.len).sum::<u64>() * BLOCK_SIZE
        } else {
            0
        };
        let physical = (first && sparse).then(|| {
            self.extents
                .iter()
                .filter(|run| run.lcn.is_some())
                .map(|run| run.len)
                .sum::<u64>()
                * BLOCK_SIZE
        });
        let size = if first { self.size } else { 0 };
        build_non_resident_attr(
            AT_DATA,
            name,
            flags,
            id,
            vcn,
            (vcn + clusters) as i64 - 1,
            allocated,
            size,
            size,
            physical,
            &encode_runlist(runs),
        )
    }
}

pub(super) struct FileRecordStats {
    pub(super) sparse: bool,
    pub(super) split_data: bool,
}

fn size_of_attrs(attrs: &[Vec<u8>]) -> usize {
    attrs.iter().map(Vec::len).sum()
}

fn add_extension(records: &mut Vec<Record>, base: u64, attrs: &[Vec<u8>]) -> io::Result<u64> {
    let number = records.len() as u64;
    let record = assemble_mft_record(
        number,
        1,
        0,
        MFT_REC_IN_USE,
        base,
        attrs.len() as u16,
        attrs,
    )
    .map_err(io::Error::other)?;
    records.push(record);
    Ok(make_mft_ref(number, 1))
}

fn extend_filenames(
    records: &mut Vec<Record>,
    base: u64,
    names: &[Vec<u8>],
    list: &mut Vec<u8>,
) -> io::Result<()> {
    let mut remaining = names;
    while !remaining.is_empty() {
        let mut attrs = Vec::new();
        let mut space = ATTR_SPACE;
        for name in remaining {
            let size = resident_attr_size(0, name.len());
            if size > space {
                break;
            }
            attrs.push(build_resident_attr(
                AT_FILE_NAME,
                &[],
                0,
                attrs.len() as u16,
                name,
            ));
            space -= size;
        }
        if attrs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "NTFS filename attribute exceeds a file record",
            ));
        }
        let reference = add_extension(records, base, &attrs)?;
        for id in 0..attrs.len() {
            list.extend(build_attrlist_entry(
                AT_FILE_NAME,
                &[],
                0,
                reference,
                id as u16,
            ));
        }
        remaining = &remaining[attrs.len()..];
    }
    Ok(())
}

pub(super) fn store_attribute_list(
    writer: &mut SafeDiskWriter<'_>,
    list: &[u8],
    id: u16,
    base_space: usize,
) -> io::Result<Vec<u8>> {
    if resident_attr_size(0, list.len()) <= base_space {
        return Ok(build_resident_attr(AT_ATTRIBUTE_LIST, &[], 0, id, list));
    }

    let runs = writer.alloc_and_write(list)?;
    let clusters: u64 = runs.iter().map(|run| run.len).sum();
    Ok(build_non_resident_attr(
        AT_ATTRIBUTE_LIST,
        &[],
        0,
        id,
        0,
        clusters as i64 - 1,
        clusters * BLOCK_SIZE,
        list.len() as u64,
        list.len() as u64,
        None,
        &encode_runlist(&runs),
    ))
}

pub(super) fn write_record(
    writer: &mut SafeDiskWriter<'_>,
    records: &mut Vec<Record>,
    (number, seq): (u64, u16),
    node: &FsNode,
    names: &[Vec<u8>],
    data: FileData<'_>,
) -> io::Result<FileRecordStats> {
    if !accepts_link_count(names.len() as u64) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "file has {} names, exceeding the NTFS hard-link limit of {MAX_LINK_NAMES}",
                names.len()
            ),
        ));
    }
    let links = names.len() as u16;
    let (first_name, other_names) = names
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "file has no directory entry"))?;
    let sparse = data.sparse();
    let flags =
        node.dos_attributes | FILE_ATTR_ARCHIVE | if sparse { FILE_ATTR_SPARSE_FILE } else { 0 };
    let si = build_resident_attr(
        AT_STANDARD_INFORMATION,
        &[],
        0,
        0,
        &build_standard_info(
            unix_to_ntfs_time(node.crtime),
            unix_to_ntfs_time(node.mtime),
            unix_to_ntfs_time(node.ctime),
            unix_to_ntfs_time(node.atime),
            flags,
        ),
    );

    let name_size: usize = names
        .iter()
        .map(|name| resident_attr_size(0, name.len()))
        .sum();
    let data_attr = data.attribute(links + 1, 0, data.extents);
    if si.len() + name_size + data_attr.len() <= ATTR_SPACE {
        let mut attrs = vec![si];
        attrs.extend(
            names
                .iter()
                .enumerate()
                .map(|(i, name)| build_resident_attr(AT_FILE_NAME, &[], 0, (i + 1) as u16, name)),
        );
        attrs.push(data_attr);
        records[number as usize] = assemble_mft_record(
            number,
            seq,
            links,
            MFT_REC_IN_USE,
            0,
            attrs.len() as u16,
            &attrs,
        )
        .map_err(io::Error::other)?;
        return Ok(FileRecordStats {
            sparse,
            split_data: false,
        });
    }

    let base = make_mft_ref(number, seq);
    let base_name = build_resident_attr(AT_FILE_NAME, &[], 0, 1, first_name);
    let mut list = build_attrlist_entry(AT_STANDARD_INFORMATION, &[], 0, base, 0);
    list.extend(build_attrlist_entry(AT_FILE_NAME, &[], 0, base, 1));
    extend_filenames(records, base, other_names, &mut list)?;

    let mut attrs = vec![si, base_name];
    let split_data;
    if data.inline.is_some() {
        attrs.push(data.attribute(3, 0, data.extents));
        list.extend(build_attrlist_entry(AT_DATA, &[], 0, base, 3));
        split_data = false;
    } else {
        let chunks = split_runlist_chunks(data.extents, 520);
        split_data = chunks.len() > 1;
        for (vcn, runs) in chunks {
            let reference = add_extension(records, base, &[data.attribute(0, vcn, &runs)])?;
            list.extend(build_attrlist_entry(AT_DATA, &[], vcn, reference, 0));
        }
    }

    let list_attr = store_attribute_list(writer, &list, 2, ATTR_SPACE - size_of_attrs(&attrs))?;
    attrs.insert(1, list_attr);
    records[number as usize] = assemble_mft_record(
        number,
        seq,
        links,
        MFT_REC_IN_USE,
        0,
        if data.inline.is_some() { 4 } else { 3 },
        &attrs,
    )
    .map_err(io::Error::other)?;
    Ok(FileRecordStats { sparse, split_data })
}
