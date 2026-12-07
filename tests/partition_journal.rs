//! Give the journal a real Linux block device without touching an existing disk.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ext4_to_ntfs::adapters::Filesystem;
use ext4_to_ntfs::filesystem_checks::read_ext4_layout;
use ext4_to_ntfs::image::partition_journal::{
    Journal, Layout, Recovery, Transaction, JOURNAL_BYTES,
};

const MIB: u64 = 1024 * 1024;

struct LoopDevice(PathBuf);

impl Drop for LoopDevice {
    fn drop(&mut self) {
        let status = Command::new("losetup")
            .arg("--detach")
            .arg(&self.0)
            .status();
        assert!(
            status.is_ok_and(|status| status.success()),
            "could not detach {:?}",
            self.0
        );
    }
}

fn checked(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn open(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

fn status(path: &Path) -> String {
    String::from_utf8(checked(
        Command::new(env!("CARGO_BIN_EXE_partition-converter"))
            .arg("status")
            .arg(path),
    ))
    .unwrap()
}

fn gpt_fixture(partition_mib: u64) -> (tempfile::TempDir, PathBuf, LoopDevice, PathBuf) {
    let fixture = tempfile::tempdir().unwrap();
    let disk = fixture.path().join("disk.img");
    File::create(&disk)
        .unwrap()
        .set_len((partition_mib + 16) * MIB)
        .unwrap();
    let description = fixture.path().join("gpt.txt");
    std::fs::write(
        &description,
        format!("label: gpt\nstart=2048, size={}, type=linux, uuid=11111111-1111-1111-1111-111111111111\n", partition_mib * MIB / 512),
    )
    .unwrap();
    checked(
        Command::new("sfdisk")
            .arg(&disk)
            .stdin(Stdio::from(File::open(description).unwrap())),
    );
    let device = checked(
        Command::new("losetup")
            .args(["--find", "--show", "--partscan", "--"])
            .arg(&disk),
    );
    let device = LoopDevice(String::from_utf8(device).unwrap().trim().into());
    let partition = PathBuf::from(format!("{}p1", device.0.display()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !partition
        .metadata()
        .is_ok_and(|metadata| metadata.file_type().is_block_device())
    {
        assert!(Instant::now() < deadline, "loop partition was not created");
        thread::sleep(Duration::from_millis(10));
    }
    (fixture, disk, device, partition)
}

#[test]
#[ignore = "requires Linux loop devices and sfdisk"]
fn journal_phases_survive_reopening_a_gpt_partition() {
    let (_fixture, disk, device, partition) = gpt_fixture(16);
    let table_before = checked(Command::new("sfdisk").arg("--dump").arg(&disk));

    assert!(status(&partition).contains("No conversion journal"));
    let whole_disk = Command::new(env!("CARGO_BIN_EXE_partition-converter"))
        .arg("status")
        .arg(&device.0)
        .output()
        .unwrap();
    assert!(!whole_disk.status.success());
    assert!(String::from_utf8_lossy(&whole_disk.stderr).contains("whole disk"));
    checked(
        Command::new("mkfs.ext4")
            .args(["-q", "-b", "4096"])
            .arg(&partition)
            .arg("2048"),
    );
    let (source_bytes, source_before) = {
        let block = open(&partition);
        let bytes = read_ext4_layout(&block).unwrap().filesystem_bytes;
        assert_eq!(bytes, 8 * MIB);
        let mut before = vec![0; bytes as usize];
        block.read_exact_at(&mut before, 0).unwrap();
        (bytes, before)
    };
    let tx = Transaction {
        partition_id: [0x11; 16],
        operation_id: [0xa7; 16],
        layout: Layout::new(16 * MIB, source_bytes).unwrap(),
        source: Filesystem::Ext4,
        destination: Filesystem::Btrfs,
    };
    {
        let block = open(&partition);
        block
            .write_all_at(b"snapshot data", 16 * MIB - JOURNAL_BYTES - 4096)
            .unwrap();
        block.sync_all().unwrap();
        Journal::new(&block, 16 * MIB, tx.partition_id)
            .unwrap()
            .begin(tx)
            .unwrap();
    }
    assert!(status(&partition).contains("Interrupted staging from ext4 to btrfs"));
    {
        let block = open(&partition);
        assert_eq!(
            Journal::new(&block, 16 * MIB, tx.partition_id)
                .unwrap()
                .inspect()
                .unwrap(),
            Recovery::Staging(tx)
        );
        Journal::new(&block, 16 * MIB, tx.partition_id)
            .unwrap()
            .record_merge(tx)
            .unwrap();
    }
    {
        let block = open(&partition);
        assert_eq!(
            Journal::new(&block, 16 * MIB, tx.partition_id)
                .unwrap()
                .inspect()
                .unwrap(),
            Recovery::ResumeMerge(tx)
        );
        assert!(status(&partition).contains("The merge must resume"));
        // Simulate a partially persisted completion record at the end of the partition.
        block
            .write_all_at(b"FSCJNL01\x03", 16 * MIB - 4096)
            .unwrap();
        block.sync_all().unwrap();
    }
    {
        let block = open(&partition);
        assert_eq!(
            Journal::new(&block, 16 * MIB, tx.partition_id)
                .unwrap()
                .inspect()
                .unwrap(),
            Recovery::ResumeMerge(tx)
        );
        Journal::new(&block, 16 * MIB, tx.partition_id)
            .unwrap()
            .record_complete(tx)
            .unwrap();
    }
    {
        let block = open(&partition);
        assert_eq!(
            Journal::new(&block, 16 * MIB, tx.partition_id)
                .unwrap()
                .inspect()
                .unwrap(),
            Recovery::Complete(tx)
        );
        let mut source = vec![0; source_bytes as usize];
        block.read_exact_at(&mut source, 0).unwrap();
        assert_eq!(source, source_before);
        let mut snapshot = [0; 13];
        block
            .read_exact_at(&mut snapshot, 16 * MIB - JOURNAL_BYTES - 4096)
            .unwrap();
        assert_eq!(&snapshot, b"snapshot data");
        let mut overflow = [0; 1];
        assert_eq!(
            block
                .read_exact_at(&mut overflow, 16 * MIB)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
    assert!(status(&partition).contains("Recorded conversion from ext4 to btrfs is complete"));
    checked(Command::new("e2fsck").arg("-fn").arg(&partition));
    // Simulate a damaged filesystem signature without changing the recovery record.
    {
        let block = open(&partition);
        block.write_all_at(&[0, 0], 1024 + 0x38).unwrap();
        block.sync_all().unwrap();
    }
    assert!(status(&partition).contains("Recorded conversion from ext4 to btrfs is complete"));
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table_before
    );
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper and btrfs-progs"]
fn rust_backend_recovers_interrupted_ext4_to_btrfs_transaction() {
    use ext4_to_ntfs::image::partition_snapshot::DeviceSnapshot;
    use ext4_to_ntfs::image::partition_transaction::{convert, recover, RecoveryOutcome};
    use std::cell::Cell;

    let (fixture, disk, _loop, partition) = gpt_fixture(256);
    let table = checked(Command::new("sfdisk").arg("--dump").arg(&disk));
    let tree = fixture.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    let payload = b"recover direct partition payload";
    std::fs::write(tree.join("payload"), payload).unwrap();
    checked(
        Command::new("mkfs.ext4")
            .args(["-q", "-b", "4096", "-d"])
            .arg(tree)
            .arg(&partition)
            .arg("32768"),
    );

    let block = open(&partition);
    let partition_id = [0x11; 16];
    let mut operation_id = [0xa7; 16];
    operation_id[..4].copy_from_slice(&std::process::id().to_le_bytes());
    let tx = Transaction {
        partition_id,
        operation_id,
        layout: Layout::new(
            256 * MIB,
            read_ext4_layout(&block).unwrap().filesystem_bytes,
        )
        .unwrap(),
        source: Filesystem::Ext4,
        destination: Filesystem::Btrfs,
    };
    let journal = Journal::new(&block, 256 * MIB, partition_id).unwrap();
    let interrupted_stage = Cell::new(true);
    let interrupted_verify = Cell::new(true);
    let restore = fixture.path().join("restored");
    std::fs::create_dir(&restore).unwrap();
    let stage = |source: &Path, target: &Path| {
        Filesystem::Ext4.check(source)?;
        checked(
            Command::new("btrfs-convert")
                .arg("--no-progress")
                .arg(target),
        );
        Filesystem::Btrfs.check(target)?;
        if interrupted_stage.replace(false) {
            return Err(io::Error::other("test stopped before merge intent"));
        }
        Ok(())
    };
    let verify = |target: &Path| {
        Filesystem::Btrfs.check(target)?;
        if interrupted_verify.replace(false) {
            return Err(io::Error::other(
                "test stopped before verification completed",
            ));
        }
        checked(
            Command::new("btrfs")
                .args(["restore"])
                .arg(target)
                .arg(&restore),
        );
        assert_eq!(std::fs::read(restore.join("payload"))?, payload);
        Ok(())
    };
    let mut backend = DeviceSnapshot::claim(&block, tx, stage, verify).unwrap();
    let competing = Transaction {
        operation_id: [4; 16],
        ..tx
    };
    let competing_alias = fixture.path().join("same-partition");
    std::os::unix::fs::symlink(&partition, &competing_alias).unwrap();
    let duplicate = DeviceSnapshot::claim(&open(&competing_alias), competing, stage, verify);
    assert!(matches!(duplicate, Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    let error = convert(&journal, &mut backend, tx).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("test stopped before merge intent"),
        "{error}"
    );
    backend.close().unwrap();
    assert!(status(&partition).contains("Interrupted staging"));
    let preflight = Command::new(env!("CARGO_BIN_EXE_partition-converter"))
        .arg("preflight-ext4-to-btrfs")
        .arg(&partition)
        .output()
        .unwrap();
    assert!(!preflight.status.success());
    assert!(
        String::from_utf8_lossy(&preflight.stderr).contains("partition has a conversion journal")
    );
    Filesystem::Ext4.check(&partition).unwrap();

    let mut backend = DeviceSnapshot::claim(&block, tx, stage, verify).unwrap();
    assert_eq!(
        recover(&journal, &mut backend).unwrap(),
        RecoveryOutcome::StagingDiscarded
    );
    let error = convert(&journal, &mut backend, tx).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("test stopped before verification completed"),
        "{error}"
    );
    backend.close().unwrap();
    assert!(status(&partition).contains("The merge must resume"));

    let mut backend = DeviceSnapshot::claim(&block, tx, stage, verify).unwrap();
    assert_eq!(
        recover(&journal, &mut backend).unwrap(),
        RecoveryOutcome::MergeCompleted
    );
    backend.close().unwrap();
    assert_eq!(journal.inspect().unwrap(), Recovery::Complete(tx));
    Filesystem::Btrfs.check(&partition).unwrap();
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
}
