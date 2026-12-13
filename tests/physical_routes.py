#!/usr/bin/env python3
"""Check six routes on an explicitly labelled disposable 5 GiB partition.

Never formats, seeds or repartitions a device. The GUI worker uses its normal
preparation options. Hash/checker time is excluded from conversion timings.
"""
import argparse
import hashlib
import json
import subprocess
import time
from pathlib import Path
from partition_fixture import run
from partition_no_copy import blocks_for

CYCLE = ('ext4', 'ntfs', 'btrfs', 'ntfs', 'ext4', 'btrfs')


def sequence_for(source):
    offset = CYCLE.index(source)
    return CYCLE[offset:] + CYCLE[:offset] + (source,)


def checker_for(filesystem, device):
    return {'ext4': ['e2fsck', '-fn', str(device)],
            'ntfs': ['ntfsfix', '-n', str(device)],
            'btrfs': ['btrfs', 'check', '--readonly', '--check-data-csum', str(device)]}[filesystem]


def check_filesystem(device, filesystem, log):
    command = checker_for(filesystem, device)
    checked = subprocess.run(command, capture_output=True, timeout=1800)
    log.write_bytes(checked.stdout + checked.stderr)
    assert checked.returncode == 0, log.read_text(errors='replace')[-6000:]
    return command


def payload_blocks(device, filesystem, name, mount):
    if filesystem != 'btrfs':
        return blocks_for(device, filesystem, name, mount)
    run('mount', '-t', 'btrfs', '-o', 'ro,rescue=nologreplay', device, mount)
    try:
        return blocks_for(device, filesystem, name, mount)
    finally:
        run('umount', mount)


def verify_files(device, filesystem, mount, expected, sample, original_blocks):
    driver = 'ntfs3' if filesystem == 'ntfs' else filesystem
    options = {'ext4': 'ro,noload', 'ntfs': 'ro', 'btrfs': 'ro,rescue=nologreplay'}[filesystem]
    current_blocks = blocks_for(device, filesystem, sample, mount) if filesystem == 'ntfs' else None
    run('mount', '-t', driver, '-o', options, device, mount)
    try:
        root = mount / 'Universe Sandbox'
        actual = {str(path.relative_to(root)) for path in root.rglob('*') if path.is_file()}
        assert actual == set(expected), (actual - set(expected), set(expected) - actual)
        for name, info in expected.items():
            file = root / name
            assert file.stat().st_size == info['size'], name
            with file.open('rb') as stream:
                assert hashlib.file_digest(stream, 'sha256').hexdigest() == info['sha256'], name
        if current_blocks is None:
            current_blocks = blocks_for(device, filesystem, sample, mount)
        assert current_blocks == original_blocks, 'Large compatible payload was moved'
    finally:
        run('umount', mount)


def result_for(source, target, elapsed, fast, device, expected, original_blocks):
    return {'source': source, 'target': target, 'conversion_seconds': elapsed,
            'content_verification_enabled': not fast, 'files_verified': len(expected),
            'bytes_verified': sum(info['size'] for info in expected.values()),
            'sample_blocks_unchanged': len(original_blocks), 'checker': checker_for(target, device),
            'checker_exit': 0, 'windows_chkdsk': False}


def exercise(binary, device, report, fast=False, resume=False, maximum=False):
    prefix = 'maximum-' if maximum else 'fast-' if fast else ''
    assert device.is_block_device()
    assert run('blockdev', '--getsize64', device).strip() == b'5368709120'
    assert run('blkid', '-s', 'LABEL', '-o', 'value', device).strip() == b'FSCONVERTER-TEST'
    source_fs = run('blkid', '-p', '-s', 'TYPE', '-o', 'value', device).decode().strip()
    parent = Path('/dev') / run('lsblk', '-ndo', 'PKNAME', device).decode().strip()
    uuid = run('lsblk', '-ndo', 'PARTUUID', device).decode().strip()
    table = run('sfdisk', '--dump', parent)
    expected = json.loads((report / 'universe-sandbox-manifest.json').read_text())
    mount = report / 'verify-mount'
    mount.mkdir(exist_ok=True)
    sample = 'Universe Sandbox/' + max(expected, key=lambda name: expected[name]['size'])
    result_path = report / f'{prefix}six-route-results.json'
    baseline_path = report / f'{prefix}payload-blocks.json'
    if resume:
        results = json.loads(result_path.read_text())
        baseline = json.loads(baseline_path.read_text())
        assert baseline['partuuid'] == uuid and baseline['sample'] == sample
        original_blocks = baseline['blocks']
        sequence = sequence_for(results[0]['source'])
        assert all((row['source'], row['target']) == pair
                   for row, pair in zip(results, zip(sequence, sequence[1:])))
        assert len(results) < 6 and source_fs == sequence[len(results)], 'Validate any committed but unrecorded route before resuming'
    else:
        results = []
        sequence = sequence_for(source_fs)
        original_blocks = payload_blocks(device, source_fs, sample, mount)
        assert original_blocks
        baseline_path.write_text(json.dumps({'partuuid': uuid, 'sample': sample, 'blocks': original_blocks}))
    for offset, (source, target) in enumerate(zip(sequence, sequence[1:])):
        if offset < len(results):
            continue
        index = offset + 1
        assert run('lsblk', '-ndo', 'PARTUUID', device).decode().strip() == uuid
        assert run('blkid', '-p', '-s', 'TYPE', '-o', 'value', device).decode().strip() == source
        command = [str(binary), '--worker', 'convert', str(device), uuid, source, target,
                   'yes', '--free-block', '--auto-prepare', '--force-unmount', '--allow-data-rewrite']
        if fast:
            command.append('--skip-content-verification')
        if maximum and target == 'btrfs':
            command.append('--no-btrfs-data-checksums')
        log = report / f'{prefix}{index:02d}-{source}-to-{target}.log'
        start = time.monotonic()
        with log.open('wb') as output:
            proc = subprocess.run(command, stdout=output, stderr=subprocess.STDOUT, timeout=1800)
        elapsed = time.monotonic() - start
        print(f'{source} -> {target}: worker exit {proc.returncode}, {elapsed:.2f}s', flush=True)
        assert proc.returncode == 0, log.read_text(errors='replace')[-6000:]
        assert run('sfdisk', '--dump', parent) == table, 'GPT changed'
        if target == 'btrfs':
            csums = run('btrfs', 'inspect-internal', 'dump-tree', '-t', 'csum', device)
            assert (b'EXTENT_CSUM' not in csums) == maximum, 'Unexpected Btrfs data-checksum policy'
        check_filesystem(device, target, report / f'{prefix}{index:02d}-checker.log')
        verify_files(device, target, mount, expected, sample, original_blocks)
        results.append(result_for(source, target, elapsed, fast, device, expected, original_blocks))
        results[-1]['btrfs_data_checksums'] = not maximum if target == 'btrfs' else None
        result_path.write_text(json.dumps(results, indent=2))
        print(f'  Verified {len(expected)} hashes, checker, GPT and {len(original_blocks)} original payload blocks', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('device', type=Path)
    parser.add_argument('report', type=Path)
    parser.add_argument('--fast', action='store_true', help='Skip engine content comparison; still hash every file after each route')
    parser.add_argument('--resume', action='store_true', help='Continue from verified results and the pinned block baseline')
    parser.add_argument('--maximum', action='store_true', help='Btrfs destinations omit file-data checksums; requires --fast')
    args = parser.parse_args()
    if args.maximum and not args.fast: parser.error('--maximum requires --fast')
    exercise(args.binary.resolve(), args.device.resolve(), args.report.resolve(), args.fast, args.resume, args.maximum)
