//! Find on-partition scratch for metadata that neither filesystem owns.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io;
use std::ops::Range;

use super::bitmap::BitSet;

/// Select at most `max_runs` runs, each free in both layouts and outside the
/// reserved regions. Keeping only the longest candidates bounds memory on a
/// heavily fragmented partition and minimizes the recovery descriptor.
pub fn find_common_space(
    source_free: &BitSet,
    target_free: &BitSet,
    reserved: &[Range<u64>],
    required: u64,
    max_runs: usize,
) -> io::Result<Vec<Range<u64>>> {
    let len = source_free.len().min(target_free.len());
    if reserved
        .iter()
        .any(|range| range.start >= range.end || range.end > len)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid metadata store exclusion",
        ));
    }
    if required == 0 {
        return Ok(Vec::new());
    }
    if max_runs == 0 || required > len {
        return Err(no_space());
    }

    let mut scanner = source_free.clone();
    scanner.intersect_with(target_free);
    for range in reserved {
        scanner.clear_range(range.start, range.end - range.start);
    }
    let mut largest = BinaryHeap::new();
    for range in scanner.set_ranges() {
        largest.push(Reverse((range.end - range.start, Reverse(range.start))));
        if largest.len() > max_runs {
            largest.pop();
        }
    }
    let mut remaining = required;
    let mut result = Vec::new();
    for Reverse((size, Reverse(start))) in largest.into_sorted_vec() {
        let take = size.min(remaining);
        result.push(start..start + take);
        remaining -= take;
        if remaining == 0 {
            result.sort_unstable_by_key(|range| range.start);
            return Ok(result);
        }
    }
    Err(no_space())
}

fn no_space() -> io::Error {
    io::Error::new(
        io::ErrorKind::StorageFull,
        "the source and destination do not share enough free blocks for the metadata store",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_largest_shared_runs_outside_reserved_blocks() {
        let mut source = BitSet::new(100);
        source.set_range(5, 75);
        source.set_range(90, 10);
        let mut target = BitSet::new(97);
        target.set_range(5, 10);
        target.set_range(20, 12);
        target.set_range(35, 18);
        target.set_range(70, 27);
        let reserved = [25..29, 35..37, 90..97];
        assert_eq!(
            find_common_space(&source, &target, &reserved, 24, 2).unwrap(),
            [5..13, 37..53]
        );
        assert!(find_common_space(&source, &target, &reserved, 28, 2).is_err());
    }
}
