//! Bounded FIEMAP batches. Pinned descriptors keep filenames out of reports and
//! keep every file open until its extent map has been read and validated.
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Command;

pub(crate) type Extent = (u64, u64, u64); // logical, physical, length in 4 KiB blocks

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or unsupported file extent report",
    )
}

pub(crate) fn read_many(paths: &[PathBuf]) -> io::Result<Vec<Vec<Extent>>> {
    let mut result = Vec::with_capacity(paths.len());
    for batch in paths.chunks(64) {
        let files: Vec<File> = batch
            .iter()
            .map(|path| {
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                    .open(path)?;
                if !file.metadata()?.is_file() {
                    return Err(invalid());
                }
                Ok(file)
            })
            .collect::<io::Result<_>>()?;
        let labels: Vec<_> = files
            .iter()
            .map(|file| format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd()))
            .collect();
        let output = super::io::capture(
            Command::new("filefrag")
                .args(["-b4096", "-v", "--"])
                .args(&labels),
        )?;
        let report = std::str::from_utf8(&output.stdout).map_err(|_| invalid())?;
        let sections: Vec<_> = report.split("File size of ").skip(1).collect();
        if sections.len() != labels.len() {
            return Err(invalid());
        }
        for (section, label) in sections.into_iter().zip(&labels) {
            result.push(parse(section, label)?);
        }
    }
    Ok(result)
}

fn parse(section: &str, label: &str) -> io::Result<Vec<Extent>> {
    if !section.starts_with(&format!("{label} is ")) {
        return Err(invalid());
    }
    let summary = section
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{label}: ")))
        .and_then(|line| line.split_once(' '))
        .filter(|(_, suffix)| matches!(*suffix, "extent found" | "extents found"))
        .and_then(|(count, _)| count.parse::<usize>().ok())
        .ok_or_else(invalid)?;
    let mut output: Vec<Extent> = Vec::new();
    let mut rows = 0;
    let mut end = 0;
    for line in section.lines() {
        let mut fields = line.split(':');
        if !fields
            .next()
            .is_some_and(|index| index.trim().parse::<usize>().is_ok())
        {
            continue;
        }
        let mut number = || {
            fields
                .next()
                .and_then(|field| field.split("..").next())
                .and_then(|field| field.trim().parse::<u64>().ok())
                .ok_or_else(invalid)
        };
        let (logical, physical, length) = (number()?, number()?, number()?);
        if length == 0
            || logical < end
            || ["inline", "unknown_loc", "encoded", "unwritten", "delalloc"]
                .iter()
                .any(|flag| line.contains(flag))
        {
            return Err(invalid());
        }
        end = logical.checked_add(length).ok_or_else(invalid)?;
        physical
            .checked_add(length)
            .and_then(|last| last.checked_mul(4096))
            .ok_or_else(invalid)?;
        if let Some(last) = output
            .last_mut()
            .filter(|last| last.0 + last.2 == logical && last.1 + last.2 == physical)
        {
            last.2 += length;
        } else {
            output.push((logical, physical, length));
        }
        rows += 1;
    }
    // filefrag counts fragments, coalescing adjacent FIEMAP rows even when
    // their flags differ. Require a complete footer, not one fragment per row.
    if (rows == 0) != (summary == 0) || summary > rows {
        return Err(invalid());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    const REPORT: &str = "/proc/42/fd/8 is 16384 (4 blocks of 4096 bytes)\n ext: logical_offset: physical_offset: length: expected: flags:\n 0: 0.. 0: 100.. 100: 1: last\n 1: 1.. 2: 101.. 102: 2: last\n 2: 3.. 3: 200.. 200: 1: last,eof\n/proc/42/fd/8: 3 extents found\n";
    #[test]
    fn merges_adjacent_payload_without_losing_fragmented_runs() {
        assert_eq!(
            parse(REPORT, "/proc/42/fd/8").unwrap(),
            vec![(0, 100, 3), (3, 200, 1)]
        );
        assert_eq!(
            parse(
                &REPORT.replace("3 extents found", "2 extents found"),
                "/proc/42/fd/8"
            )
            .unwrap(),
            vec![(0, 100, 3), (3, 200, 1)]
        );
        assert!(parse(REPORT, "/proc/42/fd/9").is_err());
        assert!(parse(
            &REPORT.replace("3 extents found", "4 extents found"),
            "/proc/42/fd/8"
        )
        .is_err());
        assert!(parse(&REPORT.replace("3.. 3:", "2.. 2:"), "/proc/42/fd/8").is_err());
        assert!(parse(
            &REPORT.replace("last,eof", "encoded,last,eof"),
            "/proc/42/fd/8"
        )
        .is_err());
    }
    #[test]
    fn pins_real_files_with_unusual_names_in_multiple_batches() {
        use std::io::Write;
        let root = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let mut paths = Vec::new();
        for i in 0..70 {
            let path = root.path().join(format!("{i}:λ\n File size of pretend"));
            let mut file = File::create(&path).unwrap();
            file.write_all(&[42; 8192]).unwrap();
            file.sync_all().unwrap();
            paths.push(path);
        }
        let maps = read_many(&paths).unwrap();
        assert_eq!(maps.len(), 70);
        assert!(maps
            .iter()
            .all(|map| map.iter().map(|extent| extent.2).sum::<u64>() == 2));
        let symlink = root.path().join("link");
        std::os::unix::fs::symlink(&paths[0], &symlink).unwrap();
        assert!(read_many(&[symlink]).is_err());
    }
}
