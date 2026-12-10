//! Restore companion inode extents as named NTFS DATA attributes.
use std::collections::HashSet;
use std::io;
use super::super::format::*;
use crate::filesystems::ext4::{Ext4ScanResult, FsNode, FsNodeKind};
use crate::metadata::streams::invalid;
use super::{disk::SafeDiskWriter, file_record::{self, FileData}};

type Record = [u8; MFT_RECORD_SIZE];
const SPACE: usize = MFT_RECORD_SIZE - MFT_ATTRS_OFFSET - MFT_END_ATTR_SIZE;

fn attributes(data: FileData<'_>, name: &[u16]) -> Vec<Vec<u8>> {
    if data.size == 0 { return vec![build_resident_attr(AT_DATA,name,0,0,&[])]; }
    if data.inline.is_some() { return vec![data.named_attribute(name,0,0,data.extents)]; }
    split_runlist_chunks(data.extents, SPACE.saturating_sub(80 + name.len()*2))
        .into_iter().map(|(vcn,runs)|data.named_attribute(name,0,vcn,&runs)).collect()
}

pub(super) fn file_attributes(node: &FsNode, names: &[Vec<u8>], data: FileData<'_>) -> Vec<Vec<u8>> {
    let sparse = data.extents.iter().any(|r|r.lcn.is_none());
    let flags = node.dos_attributes | FILE_ATTR_ARCHIVE | if sparse { FILE_ATTR_SPARSE_FILE } else {0};
    let mut attrs = vec![build_resident_attr(AT_STANDARD_INFORMATION,&[],0,0,
        &build_standard_info(unix_to_ntfs_time(node.crtime),unix_to_ntfs_time(node.mtime),unix_to_ntfs_time(node.ctime),unix_to_ntfs_time(node.atime),flags))];
    attrs.extend(names.iter().map(|name|build_resident_attr(AT_FILE_NAME,&[],0,0,name)));
    attrs.extend(attributes(data,&[]));
    attrs
}

pub(super) fn write(
    writer: &mut SafeDiskWriter<'_>, records: &mut Vec<Record>, reference: (u64,u16),
    links: u16, flags: u16, mut attrs: Vec<Vec<u8>>, streams: &[(Vec<u16>,u32)],
    scan: &Ext4ScanResult, upcase: &UpCaseTable,
) -> io::Result<()> {
    let mut names = HashSet::new();
    for (name, inode) in streams {
        if !names.insert(upcase.fold_utf16(name)) { return Err(invalid()); }
        let FsNodeKind::File {size,inline_data,extents} = &scan.nodes[inode].kind else { return Err(invalid()); };
        attrs.extend(attributes(FileData{size:*size,inline:inline_data.as_deref(),extents},name));
    }
    let base_ref = make_mft_ref(reference.0,reference.1);
    let mut base = Vec::new();
    let mut entries = Vec::<(u32,Vec<u16>,u64,u64,u16)>::new();
    let mut first_name = true;
    for mut attr in attrs {
        let kind = get_u32(&attr,0);
        if kind == AT_ATTRIBUTE_LIST { return Err(invalid()); }
        let name_offset = usize::from(get_u16(&attr,10));
        let name: Vec<_> = attr[name_offset..name_offset+usize::from(attr[9])*2]
            .chunks_exact(2).map(|b|u16::from_le_bytes([b[0],b[1]])).collect();
        let vcn = if attr[8] == 1 {get_u64(&attr,16)} else {0};
        let keep = kind == AT_STANDARD_INFORMATION || kind == AT_INDEX_ROOT || (kind == AT_FILE_NAME && first_name);
        let (record,id) = if keep {
            if kind == AT_FILE_NAME { first_name=false; }
            let id = u16::try_from(base.len()).map_err(|_|invalid())?;
            put_u16(&mut attr,14,id);
            base.push(attr);
            (base_ref,id)
        } else {
            put_u16(&mut attr,14,0);
            let number = records.len() as u64;
            records.push(assemble_mft_record(number,1,0,MFT_REC_IN_USE,base_ref,1,&[attr]).map_err(io::Error::other)?);
            (make_mft_ref(number,1),0)
        };
        entries.push((kind,name,vcn,record,id));
    }
    entries.sort_by_key(|(kind,name,vcn,_,_)|(*kind,upcase.fold_utf16(name),*vcn));
    let mut list=Vec::new();
    for (kind,name,vcn,record,id) in entries { list.extend(build_attrlist_entry(kind,&name,vcn,record,id)); }
    let used: usize = base.iter().map(Vec::len).sum();
    let space = SPACE.checked_sub(used).ok_or_else(invalid)?;
    if space < 72 { return Err(io::Error::new(io::ErrorKind::Unsupported,"NTFS directory index leaves no room for stream attribute list")); }
    let list_attr = file_record::store_attribute_list(writer,&list,base.len() as u16,space)?;
    let next_id = base.len() as u16 + 1;
    base.push(list_attr);
    base.sort_by_key(|a|get_u32(a,0));
    records[reference.0 as usize] = assemble_mft_record(reference.0,reference.1,links,flags,0,next_id,&base).map_err(io::Error::other)?;
    Ok(())
}
