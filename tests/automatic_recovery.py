#!/usr/bin/env python3
"""Discard and replay interruptions for every automatically prepared route."""
import argparse
import os
import subprocess
import tempfile
from pathlib import Path
from partition_fixture import run
from partition_streams import fixture
from gui_auto_routes import worker


def verify(device,filesystem,mount,data):
    driver="ntfs3" if filesystem=="ntfs" else filesystem
    run("mount","-t",driver,"-o","ro",device,mount)
    try:
        assert (mount/"payload").read_bytes()==data
        assert (mount/"alias").stat().st_ino==(mount/"payload").stat().st_ino
    finally:run("umount",mount)
    if filesystem=="ext4":run("e2fsck","-fn",device)
    elif filesystem=="ntfs":run("ntfsfix","-n",device)
    else:run("btrfs","check","--readonly","--check-data-csum",device)


def exercise(root,binary):
    tree=root/"tree";tree.mkdir();data=bytes(range(256))*256
    (tree/"payload").write_bytes(data);os.link(tree/"payload",tree/"alias")
    for source in ("ext4","ntfs","btrfs"):
        for target in (fs for fs in ("ext4","ntfs","btrfs") if fs!=source):
            for phase in ("stage","publish","partial","verified","committed"):
                case=root/f"{source}-{target}-{phase}";case.mkdir();mount=case/"mount";mount.mkdir()
                with fixture(case) as (disk,device):
                    if source=="ext4":run("mkfs.ext4","-q","-F","-b","4096","-N","32768","-d",tree,device)
                    elif source=="btrfs":run("mkfs.btrfs","-q","-f","-K","--data","single","--metadata","dup","-r",tree,device)
                    else:
                        run("mkntfs","-FQq",device);run("ntfs-3g",device,mount)
                        try:(mount/"payload").write_bytes(data);os.link(mount/"payload",mount/"alias")
                        finally:run("fusermount3","-u",mount)
                    uuid=run("lsblk","-ndo","PARTUUID",device).decode().strip()
                    table=run("sfdisk","--dump",disk)
                    env=dict(os.environ)
                    if phase=="stage":env["FSCONVERTER_TEST_ABORT_AFTER_STAGE"]="1"
                    elif phase=="publish":env["FSCONVERTER_TEST_ABORT_BEFORE_REPLAY"]="1"
                    elif phase=="partial":env["FSCONVERTER_TEST_ABORT_AFTER_REPLAY_BLOCKS"]="3"
                    elif phase=="verified":env["FSCONVERTER_TEST_ABORT_AFTER_VERIFY"]="1"
                    else:env["FSCONVERTER_TEST_ABORT_AFTER_COMMIT"]="1"
                    result=worker(binary,"convert",device,uuid,source,target,env=env)
                    assert result.returncode and b"simulated interruption" in result.stderr,(source,target,phase,result.stdout.decode()[-2000:],result.stderr.decode())
                    recovered=subprocess.run([binary,"--worker","recover",device,uuid],capture_output=True,timeout=180)
                    assert recovered.returncode==0,(source,target,phase,recovered.stdout.decode(),recovered.stderr.decode())
                    verify(device,source if phase=="stage" else target,mount,data)
                    assert run("sfdisk","--dump",disk)==table
                    print(f"{source} -> {target}: {phase} interruption recovered, bytes/hardlink/GPT/checker passed",flush=True)

if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__);parser.add_argument("binary",type=Path);args=parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-auto-recovery-") as directory:
        exercise(Path(directory),args.binary.resolve())
