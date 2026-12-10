//! Metadata checks must still reject truncated and wrong-type entries.

use std::fs::File;
use std::process::Command;

use ext4_to_ntfs::engine::verification::with_content_verification;
use ext4_to_ntfs::ext4::Ext4Reader;

#[test]
fn fast_mode_checks_empty_nonempty_and_large_file_lengths() {
    let fixture = tempfile::tempdir().unwrap();
    let tree = fixture.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("payload"), b"check file size").unwrap();
    std::fs::write(tree.join("empty"), []).unwrap();
    let image = fixture.path().join("ext4");
    let file = File::create(&image).unwrap();
    let bytes = 64 * 1024 * 1024;
    file.set_len(bytes).unwrap();
    assert!(Command::new("mkfs.ext4")
        .args(["-q", "-F", "-b", "4096", "-d"])
        .arg(tree)
        .arg(&image)
        .status()
        .unwrap()
        .success());
    let file = File::open(image).unwrap();
    let reader = Ext4Reader::open(&file, bytes).unwrap();
    let entries = reader.directory_entries(2).unwrap();
    let inode = |name| entries.iter().find(|(entry, _)| entry == name).unwrap().1;
    with_content_verification(false, || {
        let payload = inode("payload");
        reader.verify_regular_file_size(payload, 15).unwrap();
        assert!(reader.verify_regular_file_size(payload, 14).is_err());
        assert!(reader.verify_regular_file_size(payload, 0).is_err());
        assert!(reader
            .verify_regular_file_size(payload, (1u64 << 32) + 15)
            .is_err());
        reader.verify_regular_file_size(inode("empty"), 0).unwrap();
        assert!(reader.verify_regular_file_size(inode("empty"), 1).is_err());
        assert!(reader.verify_regular_file_size(2, 4096).is_err());
    });
}
