# Conversion details

[Documentation](README.md) · [Project](../README.md)

## No-copy conversion status

| Route | Implementation |
| --- | --- |
| ext4 → NTFS | Builds NTFS metadata referencing the original file extents |
| ext4 → Btrfs | Uses native conversion with file inlining disabled and verifies disk locations |
| NTFS → ext4 | Builds ext4 metadata referencing the original NTFS file extents |
| NTFS → Btrfs | Binds the original extents into ext4 metadata, then converts that metadata to Btrfs |
| Btrfs → ext4 | Resolves Btrfs logical extents to physical blocks and binds them into ext4 metadata |
| Btrfs → NTFS | Binds the original extents into ext4 metadata, then generates NTFS metadata |

The former file-copy conversion pipelines and unsafe shrink workflow have been removed. Verification reads file contents and checksums. Metadata construction still writes directory entries, allocation maps, attributes, and recovery records.


## Optional mixed mode

The GUI enables selective rewriting automatically. **Advanced options** can disable it or disable full content verification. The CLI equivalent is `--allow-data-rewrite`; CLI strict mode remains available.

Currently, mixed mode supports small NTFS files stored inside MFT records, including hardlinks, when converting to ext4 or Btrfs. Each unique resident file is written to a free source cluster through the staged snapshot and checked byte for byte, including when full content verification is disabled. Ordinary nonresident file extents retain their original disk locations. The activity log reports rewritten bytes, files, and allocated clusters. Extra free clusters and recovery storage are required.

Named NTFS streams translate to companion files under a collision-free `.fsconverter-streams-N` directory. Nonresident stream blocks are reused. Versioned, checksummed tags retain the owner and exact stream name across renames, and conversion back to NTFS restores named DATA attributes. Empty, sparse, directory and root-directory streams are supported. Resident stream values need free clusters. Keep the companion files and their trusted xattrs intact. Encoded/compressed data, shared Btrfs extents and other unsupported layouts still stop conversion. This toggle does not enable a whole-filesystem file-copy fallback. Preflight checks partition eligibility, while staging determines whether the file layouts can be converted.
