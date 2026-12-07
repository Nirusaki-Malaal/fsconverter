use std::collections::HashMap;
use std::io;
use std::path::Path;

#[derive(Default)]
pub struct InodePairs {
    source_to_target: HashMap<u64, u64>,
    target_to_source: HashMap<u64, u64>,
}

impl InodePairs {
    /// Return true on the first path for this inode pair.
    pub fn record(
        &mut self,
        source: u64,
        target: u64,
        directory: bool,
        path: &Path,
    ) -> io::Result<bool> {
        if let Some(&previous) = self.source_to_target.get(&source) {
            if previous != target || directory {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("staged hard-link mapping differs at {path:?}"),
                ));
            }
            return Ok(false);
        }
        if self.target_to_source.insert(target, source).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unrelated source entries share a staged inode at {path:?}"),
            ));
        }
        self.source_to_target.insert(source, target);
        Ok(true)
    }
}
