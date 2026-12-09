//! Give the journal a real Linux block device without touching an existing disk.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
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
    // Let host probes finish while the fresh partition contains no filesystem.
    if Path::new("/run/udev/control").exists() {
        checked(
            Command::new("udevadm")
                .args(["wait", "--timeout=15"])
                .arg(&partition),
        );
    }
    (fixture, disk, device, partition)
}

fn populate_ntfs_partition(fixture: &Path, partition: &Path, payload: &[u8]) {
    populate_ntfs_partition_at_size(fixture, partition, payload, 128);
}

fn populate_ntfs_partition_at_size(
    fixture: &Path,
    partition: &Path,
    payload: &[u8],
    volume_mib: u64,
) {
    use std::io::{Seek, SeekFrom};

    let volume = fixture.join("volume.ntfs");
    File::create(&volume)
        .unwrap()
        .set_len(volume_mib * MIB)
        .unwrap();
    checked(
        Command::new("mkntfs")
            .args([
                "-q",
                "-Q",
                "-F",
                "-s",
                "512",
                "-p",
                "2048",
                "-L",
                "NTFS data",
            ])
            .arg(&volume),
    );
    let input = fixture.join("input");
    std::fs::write(&input, payload).unwrap();
    checked(
        Command::new("ntfscp")
            .arg(&volume)
            .arg(input)
            .arg("/payload"),
    );

    let mut source = File::open(volume).unwrap();
    let mut target = open(partition);
    assert_eq!(
        io::copy(&mut source, &mut target).unwrap(),
        volume_mib * MIB
    );
    let mut primary = [0; 512];
    source.read_exact_at(&mut primary, 0).unwrap();
    let end = target.seek(SeekFrom::End(0)).unwrap();
    target.write_all_at(&primary, end - 512).unwrap();
    target.sync_all().unwrap();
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
            .write_all_at(b"FSCJNL02\x03", 16 * MIB - JOURNAL_BYTES + 8192)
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
    std::fs::hard_link(tree.join("payload"), tree.join("hardlink")).unwrap();
    std::os::unix::fs::symlink("payload", tree.join("symlink")).unwrap();
    xattr::set(tree.join("payload"), "user.test", b"partition metadata").unwrap();
    checked(
        Command::new("mkfs.ext4")
            .args(["-q", "-b", "4096", "-d"])
            .arg(tree)
            .arg(&partition)
            .arg("32768"),
    );

    let check = ext4_to_ntfs::engine::btrfs::stage_ext4_partition(&partition, &partition);
    assert!(check
        .unwrap_err()
        .to_string()
        .contains("requires a read-only source mapping"));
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
        ext4_to_ntfs::engine::btrfs::stage_ext4_partition(source, target)?;
        if interrupted_stage.replace(false) {
            return Err(io::Error::other("test stopped before merge intent"));
        }
        let source = File::open(source)?;
        let reader =
            ext4_to_ntfs::ext4::Ext4Reader::open(&source, tx.layout.snapshot_range().start)?;
        Ok(reader.scan()?.data_map)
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
                .args(["restore", "-S", "-x"])
                .arg(target)
                .arg(&restore),
        );
        assert_eq!(std::fs::read(restore.join("payload"))?, payload);
        assert_eq!(
            std::fs::read_link(restore.join("symlink"))?,
            Path::new("payload")
        );
        assert_eq!(
            xattr::get(restore.join("payload"), "user.test")?.as_deref(),
            Some(&b"partition metadata"[..])
        );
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
    assert!(String::from_utf8_lossy(&preflight.stderr)
        .contains("partition has an interrupted conversion"));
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
    let mountpoint = fixture.path().join("published");
    std::fs::create_dir(&mountpoint).unwrap();
    checked(
        Command::new("mount")
            .args([
                "-t",
                "btrfs",
                "-o",
                "ro,rescue=nologreplay,nodev,nosuid,noexec",
            ])
            .arg(&partition)
            .arg(&mountpoint),
    );
    let inode = std::fs::metadata(mountpoint.join("payload")).map(|meta| meta.ino());
    let alias = std::fs::metadata(mountpoint.join("hardlink")).map(|meta| meta.ino());
    let native_recovery = mountpoint.join("ext2_saved").try_exists();
    checked(Command::new("umount").arg(mountpoint));
    assert_eq!(inode.unwrap(), alias.unwrap());
    assert!(!native_recovery.unwrap());

    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper and btrfs-progs"]
fn partition_entry_point_discards_staging_and_converts() {
    use ext4_to_ntfs::image::partition_transaction::RecoveryOutcome;
    use ext4_to_ntfs::image::{partition_conversion, partition_preflight};

    let (fixture, disk, _device, partition) = gpt_fixture(256);
    let table = checked(Command::new("sfdisk").arg("--dump").arg(&disk));
    let tree = fixture.path().join("input");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("payload"), b"partition entry point").unwrap();
    checked(
        Command::new("mkfs.ext4")
            .args(["-q", "-b", "4096", "-d"])
            .arg(&tree)
            .arg(&partition)
            .arg("32768"),
    );

    let tx = Transaction {
        partition_id: [0x11; 16],
        operation_id: [0xff; 16],
        layout: partition_preflight::ext4_to_btrfs(&partition).unwrap(),
        source: Filesystem::Ext4,
        destination: Filesystem::Btrfs,
    };
    Journal::new(&open(&partition), 256 * MIB, tx.partition_id)
        .unwrap()
        .begin(tx)
        .unwrap();
    assert_eq!(
        partition_conversion::recover(&partition).unwrap(),
        RecoveryOutcome::StagingDiscarded
    );
    assert_eq!(
        checked(
            Command::new("debugfs")
                .args(["-R", "cat /payload"])
                .arg(&partition)
        ),
        b"partition entry point"
    );

    checked(
        Command::new("debugfs")
            .args(["-w", "-R", "mkdir /ext2_saved"])
            .arg(&partition),
    );
    let error = partition_conversion::ext4_to_btrfs(&partition).unwrap_err();
    assert!(
        error.to_string().contains("already contains ext2_saved"),
        "{error}"
    );
    assert!(status(&partition).contains("The merge was not started"));
    assert_eq!(
        partition_conversion::recover(&partition).unwrap(),
        RecoveryOutcome::StagingDiscarded
    );
    checked(
        Command::new("debugfs")
            .args(["-w", "-R", "rmdir /ext2_saved"])
            .arg(&partition),
    );

    partition_conversion::ext4_to_btrfs(&partition).unwrap();
    assert_eq!(
        partition_conversion::recover(&partition).unwrap(),
        RecoveryOutcome::NothingPending
    );
    assert!(status(&partition).contains("Recorded conversion from ext4 to btrfs is complete"));
    let restore = fixture.path().join("output");
    std::fs::create_dir(&restore).unwrap();
    checked(
        Command::new("btrfs")
            .arg("restore")
            .arg(&partition)
            .arg(&restore),
    );
    assert_eq!(
        std::fs::read(restore.join("payload")).unwrap(),
        b"partition entry point"
    );
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
}

#[test]
#[ignore = "called by the interrupted partition conversion test"]
fn killed_conversion_child() {
    let Some(path) = std::env::var_os("FSCONVERTER_CRASH_FIXTURE") else {
        return;
    };
    let partition = PathBuf::from(path);
    let disk = PathBuf::from(std::env::var_os("FSCONVERTER_CRASH_DISK").unwrap());
    let name = partition.file_name().unwrap().to_str().unwrap();
    let number = name
        .strip_prefix("loop")
        .unwrap()
        .strip_suffix("p1")
        .unwrap();
    assert!(number.parse::<u32>().is_ok());
    let backing =
        std::fs::read_to_string(format!("/sys/class/block/loop{number}/loop/backing_file"))
            .unwrap();
    assert_eq!(Path::new(backing.trim_end()), disk);
    use ext4_to_ntfs::image::partition_conversion;
    match std::env::var("FSCONVERTER_CRASH_PHASE").as_deref() {
        Ok("ntfs-trailer") => partition_conversion::ext4_to_ntfs(&partition).unwrap(),
        Ok("ext4-mid-merge") => partition_conversion::btrfs_to_ext4(&partition).unwrap(),
        Ok("ntfs-source-mid-merge") => {
            partition_conversion::ntfs_to_ext4(&partition, true).unwrap()
        }
        Ok("ntfs-btrfs-mid-merge") => {
            partition_conversion::ntfs_to_btrfs(&partition, true).unwrap()
        }
        Ok("btrfs-ntfs-mid-merge") => partition_conversion::btrfs_to_ntfs(&partition).unwrap(),
        _ => partition_conversion::ext4_to_btrfs(&partition).unwrap(),
    }
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper and btrfs-progs"]
fn killed_conversion_recovers_after_kernel_claims_are_released() {
    check_process_interruption("staging");
    check_process_interruption("merge");
    check_process_interruption("mid-merge");
    check_process_interruption("ntfs-trailer");
    check_process_interruption("ntfs-source-mid-merge");
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper and filesystem tools"]
fn killed_reverse_conversion_recovers_after_kernel_claims_are_released() {
    check_process_interruption("ext4-mid-merge");
    check_process_interruption("ntfs-btrfs-mid-merge");
    check_process_interruption("btrfs-ntfs-mid-merge");
}

fn check_process_interruption(phase: &str) {
    use ext4_to_ntfs::image::partition_conversion;
    use ext4_to_ntfs::image::partition_transaction::RecoveryOutcome;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;

    let partition_mib = if phase == "ntfs-btrfs-mid-merge" {
        512
    } else {
        256
    };
    let (fixture, disk, _loop, partition) = gpt_fixture(partition_mib);
    let table = checked(Command::new("sfdisk").arg("--dump").arg(&disk));
    let tree = fixture.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    let payload = &[0x53; 8192];
    std::fs::write(tree.join("payload"), payload).unwrap();
    if matches!(phase, "ext4-mid-merge" | "btrfs-ntfs-mid-merge") {
        checked(
            Command::new("mkfs.btrfs")
                .args([
                    "-q",
                    "-K",
                    "--mixed",
                    "--byte-count",
                    "134217728",
                    "--rootdir",
                ])
                .arg(tree)
                .arg(&partition),
        );
    } else if matches!(phase, "ntfs-source-mid-merge" | "ntfs-btrfs-mid-merge") {
        populate_ntfs_partition_at_size(fixture.path(), &partition, payload, partition_mib / 2);
    } else {
        checked(
            Command::new("mkfs.ext4")
                .args(["-q", "-b", "4096", "-d"])
                .arg(tree)
                .arg(&partition)
                .arg("32768"),
        );
    }

    let tools = fixture.path().join("tools");
    std::fs::create_dir(&tools).unwrap();
    let shim = tools.join("dmsetup");
    std::fs::write(
        &shim,
        r#"#!/bin/sh
case "$FSCONVERTER_CRASH_PHASE:$1:$*" in
    "staging:remove:"*"-source-view"|"merge:create:"*" snapshot-merge "*)
        kill -KILL "$PPID"
        exit 97
        ;;
    *"mid-merge:remove:"*"-snapshot")
        for name; do :; done
        "$FSCONVERTER_REAL_DMSETUP" status "$name" |
            awk '$3 == "snapshot" {split($4, usage, "/"); print usage[1] - $5}' > "$FSCONVERTER_CRASH_PENDING"
        ;;
    *"mid-merge:create:"*" snapshot-merge "*)
        set -efu
        dm=$FSCONVERTER_REAL_DMSETUP
        name=
        while [ "$1" != "--table" ]; do
            name=$1
            shift
        done
        # The generated table contains numeric device IDs and geometry only.
        set -- $2
        sectors=$2
        origin=$4
        store=$5
        chunk=$7
        delay="${name%-snapshot}-test-delay"
        "$dm" create --noudevrules "$delay" --table "0 $sectors delay $origin 0 0 $origin 0 150"
        delayed=$("$dm" info -c --noheadings --separator : -o major,minor "$delay" | tr -d '[:space:]')
        "$dm" create --noudevrules "$name" --table "0 $sectors snapshot-merge $delayed $store P $chunk"
        original=$(cat "$FSCONVERTER_CRASH_PENDING")
        test "$original" -gt 0
        for tick in $(seq 1 100); do
            left=$("$dm" status "$name" | awk '$3 == "snapshot-merge" {split($4, usage, "/"); print usage[1] - $5}')
            if [ "$left" -gt 0 ] && [ "$left" -lt "$original" ]; then
                "$dm" suspend --noflush "$name"
                left=$("$dm" status "$name" | awk '$3 == "snapshot-merge" {split($4, usage, "/"); print usage[1] - $5}')
                test "$left" -gt 0
                printf '%s %s
' "$left" "$original" > "$FSCONVERTER_CRASH_PENDING"
                kill -KILL "$PPID"
                exit 97
            fi
            sleep .02
        done
        exit 98
        ;;
esac
exec "$FSCONVERTER_REAL_DMSETUP" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
    let ntfsfix = checked(Command::new("sh").args(["-c", "command -v ntfsfix"]));
    let ntfsfix = String::from_utf8(ntfsfix).unwrap();
    let ntfs_shim = tools.join("ntfsfix");
    std::fs::write(
        &ntfs_shim,
        r#"#!/bin/sh
case "$FSCONVERTER_CRASH_PHASE:$2" in
    ntfs-trailer:/proc/*/fd/*)
        kill -KILL "$PPID"
        exit 97
        ;;
esac
exec "$FSCONVERTER_REAL_NTFSFIX" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(ntfs_shim, std::fs::Permissions::from_mode(0o700)).unwrap();
    let dmsetup = checked(Command::new("sh").args(["-c", "command -v dmsetup"]));
    let dmsetup = String::from_utf8(dmsetup).unwrap();
    let path = std::env::join_paths(
        std::iter::once(tools).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let pending_file = fixture.path().join("pending-sectors");
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "killed_conversion_child",
            "--nocapture",
        ])
        .env("PATH", path)
        .env("FSCONVERTER_REAL_DMSETUP", dmsetup.trim())
        .env("FSCONVERTER_REAL_NTFSFIX", ntfsfix.trim())
        .env("FSCONVERTER_CRASH_PHASE", phase)
        .env("FSCONVERTER_CRASH_PENDING", &pending_file)
        .env("FSCONVERTER_CRASH_FIXTURE", &partition)
        .env("FSCONVERTER_CRASH_DISK", &disk)
        .output()
        .unwrap();

    // Simulate the kernel releasing its mapper devices on restart. No calls
    // to the converter's Rust cleanup code run after SIGKILL.
    let block = open(&partition);
    let journal = Journal::new(&block, partition_mib * MIB, [0x11; 16]).unwrap();
    if phase == "merge" {
        // Simulate a persisted first sector of the primary merge record.
        // The separately flushed intent must still permit actual mapper recovery.
        let merge = partition_mib * MIB - JOURNAL_BYTES + 4096;
        block.write_all_at(&[0; 4096 - 512], merge + 512).unwrap();
        block.sync_all().unwrap();
    }
    let recovery = journal.inspect().unwrap();
    if let Recovery::Staging(tx) | Recovery::ResumeMerge(tx) = recovery {
        let operation = tx
            .operation_id
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let prefix = format!("fsconverter-{operation}-");
        for suffix in ["snapshot", "test-delay", "source-view", "store", "origin"] {
            let name = format!("{prefix}{suffix}");
            if Command::new("dmsetup")
                .arg("info")
                .arg(&name)
                .output()
                .unwrap()
                .status
                .success()
            {
                checked(Command::new("dmsetup").args(["remove", "--retry", &name]));
            }
        }
        for entry in std::fs::read_dir("/dev").unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir()
                && entry.file_name().to_string_lossy().starts_with(&prefix)
            {
                std::fs::remove_dir_all(entry.path()).unwrap();
            }
        }
    }
    assert_eq!(
        output.status.signal(),
        Some(9),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    if phase == "ntfs-trailer" {
        // Model a torn write to the physical backup after the mapped volume
        // was merged. It may be regenerated from the validated bounded copy.
        block
            .write_all_at(&[0xa5; 256], partition_mib * MIB - 512)
            .unwrap();
        block.sync_all().unwrap();
    } else if phase.ends_with("mid-merge") {
        let pending = std::fs::read_to_string(&pending_file).unwrap();
        let sectors: Vec<u64> = pending
            .split_whitespace()
            .map(|value| value.parse().unwrap())
            .collect();
        assert!(matches!(sectors.as_slice(), [left, original] if *left > 0 && left < original));
    } else {
        Filesystem::Ext4.check(&partition).unwrap();
    }
    if phase == "staging" {
        assert!(matches!(recovery, Recovery::Staging(_)));
        assert!(status(&partition).contains("The merge was not started"));
        assert_eq!(
            partition_conversion::recover(&partition).unwrap(),
            RecoveryOutcome::StagingDiscarded
        );
        assert_eq!(
            checked(
                Command::new("debugfs")
                    .args(["-R", "cat /payload"])
                    .arg(&partition)
            ),
            payload
        );
        partition_conversion::ext4_to_btrfs(&partition).unwrap();
    } else {
        assert!(matches!(recovery, Recovery::ResumeMerge(_)));
        assert!(status(&partition).contains("The merge must resume"));
        assert_eq!(
            partition_conversion::recover(&partition).unwrap(),
            RecoveryOutcome::MergeCompleted
        );
    }
    assert_eq!(
        partition_conversion::recover(&partition).unwrap(),
        RecoveryOutcome::NothingPending
    );
    if matches!(phase, "ntfs-trailer" | "btrfs-ntfs-mid-merge") {
        Filesystem::Ntfs.check(&partition).unwrap();
        assert_eq!(
            checked(Command::new("ntfscat").arg(&partition).arg("/payload")),
            payload
        );
    } else if matches!(phase, "ext4-mid-merge" | "ntfs-source-mid-merge") {
        Filesystem::Ext4.check(&partition).unwrap();
        assert_eq!(
            checked(
                Command::new("debugfs")
                    .args(["-R", "cat /payload"])
                    .arg(&partition)
            ),
            payload
        );
    } else {
        let restore = fixture.path().join("restore");
        std::fs::create_dir(&restore).unwrap();
        checked(
            Command::new("btrfs")
                .arg("restore")
                .arg(&partition)
                .arg(&restore),
        );
        assert_eq!(std::fs::read(restore.join("payload")).unwrap(), payload);
    }
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper and ntfs-3g"]
fn ntfs_to_ext4_checks_consent_and_boot_records_before_merging() {
    use ext4_to_ntfs::image::partition_conversion;

    let (fixture, disk, _device, partition) = gpt_fixture(256);
    let table = checked(Command::new("sfdisk").arg("--dump").arg(&disk));
    let payload = vec![0x5a; 4 * MIB as usize];
    populate_ntfs_partition(fixture.path(), &partition, &payload);
    let err = partition_conversion::ntfs_to_ext4(&partition, false).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(status(&partition).contains("No conversion journal"));

    let block = open(&partition);
    let backup_offset = 128 * MIB - 512;
    let mut backup = [0; 512];
    block.read_exact_at(&mut backup, backup_offset).unwrap();
    block.write_all_at(&[0; 512], backup_offset).unwrap();
    block.write_all_at(&[0; 512], 256 * MIB - 512).unwrap();
    block.sync_all().unwrap();
    let err = partition_conversion::ntfs_to_ext4(&partition, true).unwrap_err();
    assert!(err.to_string().contains("boot records"));
    assert!(status(&partition).contains("No conversion journal"));
    block.write_all_at(&backup, backup_offset).unwrap();
    block.write_all_at(&backup, 256 * MIB - 512).unwrap();
    block.sync_all().unwrap();
    drop(block);

    partition_conversion::ntfs_to_ext4(&partition, true).unwrap();
    assert!(status(&partition).contains("Recorded conversion from ntfs to ext4 is complete"));
    assert_eq!(Filesystem::detect(&partition).unwrap(), Filesystem::Ext4);
    Filesystem::Ext4.check(&partition).unwrap();
    assert_eq!(
        checked(
            Command::new("debugfs")
                .args(["-R", "cat /payload"])
                .arg(&partition)
        ),
        payload
    );
    let mut trailer = [0xff; 512];
    open(&partition)
        .read_exact_at(&mut trailer, 256 * MIB - 512)
        .unwrap();
    assert_eq!(trailer, [0; 512]);
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper and ntfsresize"]
fn ntfs_import_accepts_a_shrunk_volume_with_a_physical_alternate() {
    use ext4_to_ntfs::image::{partition_conversion, partition_preflight};

    let (fixture, disk, _device, partition) = gpt_fixture(256);
    let table = checked(Command::new("sfdisk").arg("--dump").arg(&disk));
    let volume = fixture.path().join("before-shrink.ntfs");
    File::create(&volume).unwrap().set_len(256 * MIB).unwrap();
    checked(
        Command::new("mkntfs")
            .args(["-q", "-FQ", "-p", "2048"])
            .arg(&volume),
    );
    let input = fixture.path().join("payload");
    let payload = b"file on pre-shrunk volume".repeat(512);
    std::fs::write(&input, &payload).unwrap();
    checked(
        Command::new("ntfscp")
            .arg(&volume)
            .arg(input)
            .arg("/payload"),
    );
    checked(
        Command::new("ntfsresize")
            .args(["--force", "--size", "134217728"])
            .arg(&volume),
    );
    // Reset scheduling on this synthetic fixture and synchronize its physical
    // alternate, as a clean shutdown after filesystem checks would do.
    checked(Command::new("ntfsfix").arg("-d").arg(&volume));
    let mut source = File::open(&volume).unwrap();
    let mut primary = [0; 512];
    source.read_exact_at(&mut primary, 0).unwrap();
    let reported = u64::from_le_bytes(primary[0x28..0x30].try_into().unwrap()) * 512;
    let mut alternate = [0; 512];
    source.read_exact_at(&mut alternate, reported).unwrap();
    assert_ne!(alternate, primary);
    source
        .read_exact_at(&mut alternate, 256 * MIB - 512)
        .unwrap();
    assert_eq!(alternate, primary);
    let mut target = open(&partition);
    assert_eq!(io::copy(&mut source, &mut target).unwrap(), 256 * MIB);
    target
        .write_all_at(&[0xa5; 3 * 4096], 256 * MIB - JOURNAL_BYTES)
        .unwrap();
    target.sync_all().unwrap();
    drop(target);

    let layout =
        partition_preflight::inspect(&partition, Filesystem::Ntfs, Filesystem::Ext4, None).unwrap();
    assert_eq!(
        layout.snapshot_range().start,
        (reported + 512).next_multiple_of(4096)
    );
    partition_conversion::ntfs_to_ext4(&partition, true).unwrap();
    Filesystem::Ext4.check(&partition).unwrap();
    assert_eq!(
        checked(
            Command::new("debugfs")
                .args(["-R", "cat /payload"])
                .arg(&partition)
        ),
        payload
    );
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper, ntfs-3g and btrfs-progs"]
fn ntfs_to_btrfs_partition_preserves_data_and_boundaries() {
    use ext4_to_ntfs::image::partition_conversion;

    let (fixture, disk, _device, partition) = gpt_fixture(512);
    let table = checked(Command::new("sfdisk").arg("--dump").arg(&disk));
    let payload = vec![0x5a; 4 * MIB as usize];
    populate_ntfs_partition_at_size(fixture.path(), &partition, &payload, 256);
    let err = partition_conversion::ntfs_to_btrfs(&partition, false).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(status(&partition).contains("No conversion journal"));

    partition_conversion::ntfs_to_btrfs(&partition, true).unwrap();
    assert!(status(&partition).contains("Recorded conversion from ntfs to btrfs is complete"));
    assert_eq!(Filesystem::detect(&partition).unwrap(), Filesystem::Btrfs);
    Filesystem::Btrfs.check(&partition).unwrap();
    let restore = fixture.path().join("restore");
    std::fs::create_dir(&restore).unwrap();
    checked(
        Command::new("btrfs")
            .arg("restore")
            .arg(&partition)
            .arg(&restore),
    );
    assert_eq!(std::fs::read(restore.join("payload")).unwrap(), payload);
    let mut trailer = [0xff; 512];
    open(&partition)
        .read_exact_at(&mut trailer, 512 * MIB - 512)
        .unwrap();
    assert_eq!(trailer, [0; 512]);
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper, ntfs-3g and btrfs-progs"]
fn btrfs_to_ntfs_partition_preserves_data_and_link_identity() {
    let (fixture, disk, _device, partition) = gpt_fixture(256);
    let table = checked(Command::new("sfdisk").arg("--dump").arg(&disk));
    let tree = fixture.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    let payload = vec![0x5a; 4 * MIB as usize];
    std::fs::write(tree.join("payload"), &payload).unwrap();
    std::fs::hard_link(tree.join("payload"), tree.join("alias")).unwrap();
    xattr::set(
        tree.join("payload"),
        "user.ntfs.dos_attributes",
        b"00000002",
    )
    .unwrap();
    checked(
        Command::new("mkfs.btrfs")
            .args([
                "-q",
                "-K",
                "--mixed",
                "--byte-count",
                "134217728",
                "--rootdir",
            ])
            .arg(tree)
            .arg(&partition),
    );
    let binary = env!("CARGO_BIN_EXE_partition-converter");
    checked(
        Command::new(binary)
            .arg("preflight")
            .arg(&partition)
            .args(["btrfs", "ntfs"]),
    );
    let unconfirmed = Command::new(binary)
        .arg("convert")
        .arg(&partition)
        .args(["btrfs", "ntfs"])
        .output()
        .unwrap();
    assert!(!unconfirmed.status.success());
    assert!(status(&partition).contains("No conversion journal"));
    checked(
        Command::new(binary)
            .arg("convert")
            .arg(&partition)
            .args(["btrfs", "ntfs", "--commit"]),
    );
    let result = checked(Command::new(binary).arg("recover").arg(&partition));
    assert_eq!(result, b"No interrupted conversion to recover.\n");
    assert!(status(&partition).contains("Recorded conversion from btrfs to ntfs is complete"));
    assert_eq!(Filesystem::detect(&partition).unwrap(), Filesystem::Ntfs);
    Filesystem::Ntfs.check(&partition).unwrap();
    assert_eq!(
        checked(Command::new("ntfscat").arg(&partition).arg("/payload")),
        payload
    );
    assert_eq!(
        checked(Command::new("ntfscat").arg(&partition).arg("/alias")),
        payload
    );
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper and NTFS tools"]
fn simultaneous_converters_on_partition_aliases_allow_one_writer() {
    use std::os::unix::fs::symlink;
    use std::sync::{Arc, Barrier};

    let (fixture, disk, _device, partition) = gpt_fixture(256);
    checked(
        Command::new("mkfs.ext4")
            .args(["-q", "-b", "4096"])
            .arg(&partition)
            .arg("32768"),
    );
    let table = checked(Command::new("sfdisk").arg("--dump").arg(&disk));
    let alias = fixture.path().join("partition-alias");
    symlink(&partition, &alias).unwrap();
    let contenders = 12;
    let start = Arc::new(Barrier::new(contenders));
    let jobs: Vec<_> = (0..contenders)
        .map(|index| {
            let start = start.clone();
            let device = if index % 2 == 0 {
                partition.clone()
            } else {
                alias.clone()
            };
            thread::spawn(move || {
                start.wait();
                Command::new(env!("CARGO_BIN_EXE_partition-converter"))
                    .arg("convert")
                    .arg(device)
                    .args(["ext4", "ntfs", "--commit"])
                    .output()
                    .unwrap()
            })
        })
        .collect();
    let mut succeeded = 0;
    for job in jobs {
        let result = job.join().unwrap();
        if result.status.success() {
            succeeded += 1;
        } else {
            let error = String::from_utf8_lossy(&result.stderr);
            assert!(
                error.contains("block device is in use")
                    || error.contains("Resource temporarily unavailable")
                    || error.contains("Device or resource busy")
                    || error.contains("interrupted conversion")
                    || error.contains("source differs from the last completed"),
                "{error}"
            );
        }
    }
    assert_eq!(succeeded, 1, "exactly one conversion must commit");
    assert!(status(&partition).contains("Recorded conversion from ext4 to ntfs is complete"));
    Filesystem::Ntfs.check(&partition).unwrap();
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper and NTFS tools"]
fn direct_ntfs_export_refuses_filename_changes() {
    use ext4_to_ntfs::image::partition_conversion;
    use ext4_to_ntfs::image::partition_transaction::RecoveryOutcome;

    let (fixture, _disk, _device, partition) = gpt_fixture(256);
    let tree = fixture.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("Case"), b"first").unwrap();
    std::fs::write(tree.join("case"), b"second").unwrap();
    std::fs::write(tree.join("name:with-colon"), b"third").unwrap();
    checked(
        Command::new("mkfs.ext4")
            .args(["-q", "-b", "4096", "-d"])
            .arg(tree)
            .arg(&partition)
            .arg("32768"),
    );
    let err = partition_conversion::ext4_to_ntfs(&partition).unwrap_err();
    assert!(err.to_string().contains("would rename"), "{err}");
    assert_eq!(
        partition_conversion::recover(&partition).unwrap(),
        RecoveryOutcome::StagingDiscarded
    );
    Filesystem::Ext4.check(&partition).unwrap();
    assert_eq!(
        checked(
            Command::new("debugfs")
                .args(["-R", "cat /Case"])
                .arg(&partition)
        ),
        b"first"
    );
    assert_eq!(
        checked(
            Command::new("debugfs")
                .args(["-R", "cat /case"])
                .arg(&partition)
        ),
        b"second"
    );
    assert_eq!(
        checked(
            Command::new("debugfs")
                .args(["-R", "cat /name:with-colon"])
                .arg(&partition)
        ),
        b"third"
    );
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper and NTFS tools"]
fn ext4_to_ntfs_partition_preserves_geometry_and_contents() {
    check_ntfs_geometry_and_contents(false);
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper, NTFS and ext4 tools"]
fn ntfs_round_trip_preserves_geometry_and_contents() {
    check_ntfs_geometry_and_contents(true);
}

fn check_ntfs_geometry_and_contents(round_trip: bool) {
    use ext4_to_ntfs::image::partition_conversion;

    let (fixture, disk, _device, partition) = gpt_fixture(256);
    let table = checked(Command::new("sfdisk").arg("--dump").arg(&disk));
    let tree = fixture.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    let payload = b"direct NTFS payload";
    std::fs::write(tree.join("payload"), payload).unwrap();
    std::fs::hard_link(tree.join("payload"), tree.join("link")).unwrap();
    checked(
        Command::new("mkfs.ext4")
            .args(["-q", "-b", "4096", "-d"])
            .arg(tree)
            .arg(&partition)
            .arg("32768"),
    );

    partition_conversion::ext4_to_ntfs(&partition).unwrap();
    assert!(status(&partition).contains("Recorded conversion from ext4 to ntfs is complete"));
    Filesystem::Ntfs.check(&partition).unwrap();
    for name in ["/payload", "/link"] {
        assert_eq!(
            checked(Command::new("ntfscat").arg(&partition).arg(name)),
            payload
        );
    }
    let mut bpb = [0; 512];
    open(&partition).read_exact_at(&mut bpb, 0).unwrap();
    assert_eq!(&bpb[3..11], b"NTFS    ");
    assert_eq!(u32::from_le_bytes(bpb[28..32].try_into().unwrap()), 2048);
    let sectors = u64::from_le_bytes(bpb[40..48].try_into().unwrap());
    assert!(sectors < (128 * MIB) / 512);
    let mut backup = [0; 512];
    open(&partition)
        .read_exact_at(&mut backup, sectors * 512)
        .unwrap();
    assert_eq!(bpb, backup);
    open(&partition)
        .read_exact_at(&mut backup, 256 * MIB - 512)
        .unwrap();
    assert_eq!(bpb, backup);
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
    if !round_trip {
        return;
    }

    partition_conversion::ntfs_to_ext4(&partition, true).unwrap();
    assert!(status(&partition).contains("Recorded conversion from ntfs to ext4 is complete"));
    Filesystem::Ext4.check(&partition).unwrap();
    for name in ["/payload", "/link"] {
        assert_eq!(
            checked(
                Command::new("debugfs")
                    .arg("-R")
                    .arg(format!("cat {name}"))
                    .arg(&partition)
            ),
            payload
        );
    }
    let binary = env!("CARGO_BIN_EXE_partition-converter");
    let blocked = Command::new(binary)
        .arg("preflight")
        .arg(&partition)
        .args(["ext4", "ntfs"])
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("non-default POSIX ownership or modes")
    );

    // Grow the filesystem inside the original GPT partition. Its completed
    // journal refers to the old size, while the new transaction uses 144 MiB.
    checked(Command::new("resize2fs").arg(&partition).arg("144M"));
    Filesystem::Ext4.check(&partition).unwrap();
    checked(Command::new(binary).arg("preflight").arg(&partition).args([
        "ext4",
        "ntfs",
        "--allow-lossy-metadata",
    ]));
    checked(Command::new(binary).arg("convert").arg(&partition).args([
        "ext4",
        "ntfs",
        "--commit",
        "--allow-lossy-metadata",
    ]));
    Filesystem::Ntfs.check(&partition).unwrap();
    for name in ["/payload", "/link"] {
        assert_eq!(
            checked(Command::new("ntfscat").arg(&partition).arg(name)),
            payload
        );
    }
    assert_eq!(
        checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
        table
    );
}

#[test]
#[ignore = "requires Linux loop devices, sfdisk, device mapper and btrfs-progs"]
fn btrfs_to_ext4_partition_preserves_data_and_survives_snapshot_overflow() {
    use ext4_to_ntfs::image::partition_transaction::RecoveryOutcome;
    use ext4_to_ntfs::image::{partition_conversion, partition_preflight};

    for partition_mib in [129, 256] {
        let (fixture, disk, _device, partition) = gpt_fixture(partition_mib);
        let table = checked(Command::new("sfdisk").arg("--dump").arg(&disk));
        let tree = fixture.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let payload = vec![0x5a; 4 * MIB as usize];
        std::fs::write(tree.join("payload"), &payload).unwrap();
        std::fs::hard_link(tree.join("payload"), tree.join("alias")).unwrap();
        std::os::unix::fs::symlink("payload", tree.join("symlink")).unwrap();
        xattr::set(tree.join("payload"), "user.marker", b"from Btrfs").unwrap();
        checked(
            Command::new("mkfs.btrfs")
                .args([
                    "-q",
                    "-K",
                    "--mixed",
                    "--byte-count",
                    "134217728",
                    "--rootdir",
                ])
                .arg(tree)
                .arg(&partition),
        );

        let mut mirror = [0; 8];
        let mirror_offset = 64 * MIB + 0x40;
        open(&partition)
            .read_exact_at(&mut mirror, mirror_offset)
            .unwrap();
        assert_eq!(&mirror, b"_BHRfS_M");

        let layout = partition_preflight::btrfs_to_ext4(&partition).unwrap();
        assert_eq!(layout.snapshot_range().start, 128 * MIB);
        if partition_mib == 129 {
            let mut before = vec![0; 128 * MIB as usize];
            open(&partition).read_exact_at(&mut before, 0).unwrap();
            assert!(partition_conversion::btrfs_to_ext4(&partition).is_err());
            assert!(status(&partition).contains("The merge was not started"));
            assert_eq!(
                partition_conversion::recover(&partition).unwrap(),
                RecoveryOutcome::StagingDiscarded
            );
            let mut after = vec![0; before.len()];
            open(&partition).read_exact_at(&mut after, 0).unwrap();
            assert!(
                before == after,
                "the failed snapshot must leave every source byte intact"
            );
            Filesystem::Btrfs.check(&partition).unwrap();
        } else {
            partition_conversion::btrfs_to_ext4(&partition).unwrap();
            assert!(
                status(&partition).contains("Recorded conversion from btrfs to ext4 is complete")
            );
            assert_eq!(Filesystem::detect(&partition).unwrap(), Filesystem::Ext4);
            Filesystem::Ext4.check(&partition).unwrap();
            open(&partition)
                .read_exact_at(&mut mirror, mirror_offset)
                .unwrap();
            assert_ne!(&mirror, b"_BHRfS_M");

            assert_eq!(
                checked(
                    Command::new("debugfs")
                        .args(["-R", "cat /payload"])
                        .arg(&partition)
                ),
                payload
            );
            let mountpoint = fixture.path().join("output");
            std::fs::create_dir(&mountpoint).unwrap();
            checked(
                Command::new("mount")
                    .args(["-t", "ext4", "-o", "ro,noload,nodev,nosuid,noexec"])
                    .arg(&partition)
                    .arg(&mountpoint),
            );
            let payload_inode =
                std::fs::metadata(mountpoint.join("payload")).map(|meta| meta.ino());
            let alias_inode = std::fs::metadata(mountpoint.join("alias")).map(|meta| meta.ino());
            let symlink = std::fs::read_link(mountpoint.join("symlink"));
            let attribute = xattr::get(mountpoint.join("payload"), "user.marker");
            checked(Command::new("umount").arg(mountpoint));
            assert_eq!(payload_inode.unwrap(), alias_inode.unwrap());
            assert_eq!(symlink.unwrap(), Path::new("payload"));
            assert_eq!(attribute.unwrap().as_deref(), Some(&b"from Btrfs"[..]));
        }
        assert_eq!(
            checked(Command::new("sfdisk").arg("--dump").arg(&disk)),
            table
        );
    }
}
