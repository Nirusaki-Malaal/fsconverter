//! NTFS export policy operating on source facts and independent of image readers.

use std::ffi::OsStr;
use std::io;
use std::path::Path;

use super::loses_posix_permissions;
use crate::metadata::{OmittedEntries, PosixEntry};

#[derive(Default)]
pub(crate) struct ExportPlan {
    pub omitted: OmittedEntries,
    pub volume_features: Option<&'static str>,
    pub preallocated_files: usize,
    pub verity_files: usize,
    posix_losses: usize,
}

impl ExportPlan {
    pub fn check_omissions(&self, allow_skipped: bool, error: io::ErrorKind) -> io::Result<()> {
        if allow_skipped || self.omitted == OmittedEntries::default() {
            return Ok(());
        }
        Err(io::Error::new(
            error,
            format!(
                "conversion would omit {} symlinks and {} special files. Pass --allow-skipped to permit this",
                self.omitted.symlinks, self.omitted.special
            ),
        ))
    }

    pub fn record_posix(&mut self, entry: PosixEntry) {
        let meta = entry.metadata;
        if loses_posix_permissions(
            meta.mode,
            meta.uid,
            meta.gid,
            entry.directory,
            entry.recovery_directory,
        ) || meta.xattrs
            || meta.nonportable_flags
        {
            self.posix_losses += 1;
        }
    }

    pub fn check_metadata(
        &self,
        allow_lossy_metadata: bool,
        error: io::ErrorKind,
    ) -> io::Result<()> {
        let mut losses = Vec::new();
        if let Some(features) = self.volume_features {
            losses.push(format!("{features} cannot be retained"));
        }
        if self.posix_losses > 0 {
            losses.push(format!(
                "{} inodes have extended attributes or non-default POSIX ownership, modes, or inode protection flags",
                self.posix_losses
            ));
        }
        if self.preallocated_files > 0 {
            losses.push(format!(
                "{} files have preallocated ranges",
                self.preallocated_files
            ));
        }
        if self.verity_files > 0 {
            losses.push(format!(
                "{} files have fs-verity integrity protection",
                self.verity_files
            ));
        }
        if !losses.is_empty() {
            let message = losses.join(". ");
            if !allow_lossy_metadata {
                return Err(io::Error::new(
                    error,
                    format!("{message}. Pass --allow-lossy-metadata to permit conversion"),
                ));
            }
            eprintln!("WARNING: {message}. NTFS output will omit those metadata");
        }
        Ok(())
    }
}

pub(crate) fn check_filename(name: &OsStr, path: &Path) -> io::Result<()> {
    if name.to_str().is_none() {
        return Err(super::super::invalid(format!(
            "NTFS export filename is not valid UTF-8: {path:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::PosixMetadata;

    #[test]
    fn requires_separate_consent_for_omissions_and_metadata_loss() {
        let mut plan = ExportPlan::default();
        plan.omitted.symlinks = 1;
        let mut entry = PosixEntry {
            metadata: PosixMetadata {
                mode: 0o700,
                uid: 0,
                gid: 0,
                xattrs: false,
                nonportable_flags: false,
            },
            directory: true,
            recovery_directory: true,
        };
        let error = io::ErrorKind::Unsupported;
        plan.record_posix(entry);
        assert!(plan.check_metadata(false, error).is_ok());
        assert!(plan.check_omissions(false, error).is_err());
        assert!(plan.check_omissions(true, error).is_ok());

        entry.recovery_directory = false;
        plan.record_posix(entry);
        assert!(plan
            .check_metadata(false, error)
            .unwrap_err()
            .to_string()
            .contains("1 inodes"));
        assert!(plan.check_metadata(true, error).is_ok());
    }
}
