#!/usr/bin/env python3
"""Full-partition GUI conversion with automatic preparation on all six routes."""
import argparse
import os
import subprocess
import tempfile
from pathlib import Path
from partition_fixture import run
from partition_streams import fixture


def worker(binary, action, device, uuid, source, target, fast=False, env=None):
    flags=["--free-block","--auto-prepare","--force-unmount","--allow-data-rewrite"]
    if fast: flags.append("--skip-content-verification")
    return subprocess.run([binary,"--worker",action,device,uuid,source,target,"yes",*flags],capture_output=True,timeout=240,env=env)


def exercise(root,binary,fast=False,origins=("ext4","ntfs","btrfs")):
    tree=root/"tree";tree.mkdir()
    expected={"payload":bytes(range(256))*1024,"unicode-λ-漢":b"unicode"*4096,"empty":b""}
    for name,value in expected.items(): (tree/name).write_bytes(value)
    os.link(tree/"payload",tree/"alias")
    for source in origins:
        for target in (fs for fs in ("ext4","ntfs","btrfs") if fs!=source):
            case=root/f"{source}-{target}";case.mkdir();mount=case/"mount";mount.mkdir()
            with fixture(case) as (disk,device):
                if source=="ext4":run("mkfs.ext4","-q","-F","-b","4096","-N","32768","-d",tree,device)
                elif source=="btrfs":run("mkfs.btrfs","-q","-f","-K","--data","single","--metadata","dup","-r",tree,device)
                else:
                    run("mkntfs","-FQq",device)
                    run("ntfs-3g",device,mount)
                    try:
                        for name,value in expected.items():(mount/name).write_bytes(value)
                        os.link(mount/"payload",mount/"alias")
                    finally:run("fusermount3","-u",mount)
                table=run("sfdisk","--dump",disk)
                uuid=run("lsblk","-ndo","PARTUUID",device).decode().strip()
                checked=worker(binary,"check",device,uuid,source,target,fast)
                assert checked.returncode==0,(source,target,checked.stdout.decode()[-3000:],checked.stderr.decode())
                result=worker(binary,"convert",device,uuid,source,target,fast)
                assert result.returncode==0,(source,target,result.stdout.decode()[-5000:],result.stderr.decode())
                assert b"FSCONVERTER_PROGRESS" in result.stderr,result.stderr
                assert run("sfdisk","--dump",disk)==table
                fs="ntfs3" if target=="ntfs" else target
                run("mount","-t",fs,"-o","ro",device,mount)
                try:
                    for name,value in expected.items():assert (mount/name).read_bytes()==value,(source,target,name)
                    assert (mount/"payload").stat().st_ino==(mount/"alias").stat().st_ino
                finally:run("umount",mount)
                if target=="ext4":run("e2fsck","-fn",device)
                elif target=="ntfs":run("ntfsfix","-n",device)
                else:run("btrfs","check","--readonly","--check-data-csum",device)
                print(f"{source} -> {target}, fast={fast}: full partition, automatic preparation, redo publication, progress, bytes, hardlinks, GPT and checker passed",flush=True)

if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__);parser.add_argument("binary",type=Path);parser.add_argument("--fast",action="store_true");args=parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-gui-auto-") as directory:
        exercise(Path(directory),args.binary.resolve(),args.fast)
