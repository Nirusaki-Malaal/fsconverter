#![forbid(unsafe_code)]

/// Compact bitset backed by `Vec<u64>`, representing millions of 4 KiB clusters
/// with minimal RAM (256M clusters = 1 TiB disk uses only 32 MiB).
#[derive(Clone)]
pub struct BitSet {
    words: Vec<u64>,
    len: u64,
}

impl BitSet {
    pub fn new(len: u64) -> Self {
        let num_words = ((len + 63) / 64) as usize;
        Self {
            words: vec![0u64; num_words],
            len,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    #[inline]
    pub fn get(&self, idx: u64) -> bool {
        if idx >= self.len {
            return false;
        }
        let w = (idx >> 6) as usize;
        let b = (idx & 63) as u32;
        (self.words[w] & (1u64 << b)) != 0
    }

    #[inline]
    pub fn set(&mut self, idx: u64) {
        if idx < self.len {
            let w = (idx >> 6) as usize;
            let b = (idx & 63) as u32;
            self.words[w] |= 1u64 << b;
        }
    }

    #[inline]
    pub fn clear(&mut self, idx: u64) {
        if idx < self.len {
            let w = (idx >> 6) as usize;
            let b = (idx & 63) as u32;
            self.words[w] &= !(1u64 << b);
        }
    }

    pub fn set_range(&mut self, start: u64, count: u64) {
        self.update_range(start, count, true);
    }

    pub fn clear_range(&mut self, start: u64, count: u64) {
        self.update_range(start, count, false);
    }

    fn update_range(&mut self, start: u64, count: u64, set: bool) {
        let end = start.saturating_add(count).min(self.len);
        if start >= end {
            return;
        }
        let first = (start / 64) as usize;
        let last = ((end - 1) / 64) as usize;
        let left = u64::MAX << (start % 64);
        let right = u64::MAX >> (63 - (end - 1) % 64);
        let apply = |word: &mut u64, mask: u64| {
            if set {
                *word |= mask;
            } else {
                *word &= !mask;
            }
        };
        if first == last {
            apply(&mut self.words[first], left & right);
        } else {
            apply(&mut self.words[first], left);
            self.words[first + 1..last].fill(if set { u64::MAX } else { 0 });
            apply(&mut self.words[last], right);
        }
    }

    pub fn count_ones(&self) -> u64 {
        self.words.iter().map(|w| w.count_ones() as u64).sum()
    }

    pub(crate) fn intersect_with(&mut self, other: &Self) {
        for (index, word) in self.words.iter_mut().enumerate() {
            *word &= other.words.get(index).copied().unwrap_or(0);
        }
    }

    pub(crate) fn set_ranges(&self) -> impl Iterator<Item = std::ops::Range<u64>> + '_ {
        let mut cursor = 0;
        std::iter::from_fn(move || {
            while cursor < self.len && !self.get(cursor) {
                if cursor % 64 == 0 && self.words[(cursor / 64) as usize] == 0 {
                    cursor += 64;
                } else {
                    cursor += 1;
                }
            }
            if cursor >= self.len {
                return None;
            }
            let start = cursor;
            while cursor < self.len && self.get(cursor) {
                if cursor % 64 == 0 && self.words[(cursor / 64) as usize] == u64::MAX {
                    cursor += 64;
                } else {
                    cursor += 1;
                }
            }
            Some(start..cursor.min(self.len))
        })
    }

    /// Find a single contiguous run of `needed` set bits, starting search at `hint`.
    pub fn alloc_contiguous(&mut self, needed: u64, hint: u64) -> Option<u64> {
        if needed == 0 || needed > self.len {
            return None;
        }
        if let Some(start) = self.find_contiguous_from(needed, hint, self.len) {
            self.clear_range(start, needed);
            return Some(start);
        }
        if hint > 0 {
            let end = hint.saturating_add(needed).min(self.len);
            if let Some(start) = self.find_contiguous_from(needed, 0, end) {
                self.clear_range(start, needed);
                return Some(start);
            }
        }
        None
    }

    fn find_contiguous_from(&self, needed: u64, start: u64, end: u64) -> Option<u64> {
        let mut run_start = start;
        let mut run_len = 0u64;
        let mut i = start;
        while i < end {
            // Fast skip empty words when not inside a run
            if run_len == 0 && (i & 63) == 0 {
                let w = (i >> 6) as usize;
                if w < self.words.len() && self.words[w] == 0 {
                    i += 64;
                    run_start = i;
                    continue;
                }
            }
            // Fast consume full words
            if (i & 63) == 0 && i + 64 <= end {
                let w = (i >> 6) as usize;
                if self.words[w] == u64::MAX {
                    if run_len == 0 {
                        run_start = i;
                    }
                    run_len += 64;
                    if run_len >= needed {
                        return Some(run_start);
                    }
                    i += 64;
                    continue;
                }
            }
            if self.get(i) {
                if run_len == 0 {
                    run_start = i;
                }
                run_len += 1;
                if run_len >= needed {
                    return Some(run_start);
                }
            } else {
                run_len = 0;
            }
            i += 1;
        }
        None
    }

    /// Allocate `needed` set bits, preferring contiguous runs but splitting across
    /// multiple runs if free space is fragmented. Returns `(lcn, len)` runs.
    pub fn alloc_runs(&mut self, mut needed: u64, hint: &mut u64) -> Option<Vec<(u64, u64)>> {
        if needed == 0 {
            return Some(Vec::new());
        }
        if let Some(start) = self.alloc_contiguous(needed, *hint) {
            *hint = start + needed;
            return Some(vec![(start, needed)]);
        }
        // Fallback: gather multiple runs
        let mut runs = Vec::new();
        let mut i = *hint;
        for pass in 0..2 {
            let end = if pass == 0 { self.len } else { *hint };
            while i < end && needed > 0 {
                if (i & 63) == 0 {
                    let w = (i >> 6) as usize;
                    if w < self.words.len() && self.words[w] == 0 {
                        i += 64;
                        continue;
                    }
                }
                if self.get(i) {
                    let run_start = i;
                    let mut run_len = 0u64;
                    while i < end && run_len < needed && self.get(i) {
                        self.clear(i);
                        run_len += 1;
                        i += 1;
                    }
                    runs.push((run_start, run_len));
                    needed -= run_len;
                    *hint = i;
                } else {
                    i += 1;
                }
            }
            i = 0;
        }
        if needed == 0 {
            Some(runs)
        } else {
            // Roll back on failure
            for (s, l) in runs {
                self.set_range(s, l);
            }
            None
        }
    }

    /// Export as little-endian packed byte array of `ceil(len / 8)` bytes,
    /// optionally padded to `pad_to` bytes with `pad_byte`.
    pub fn to_ntfs_bitmap_bytes(&self, pad_to: usize) -> Vec<u8> {
        let byte_len = ((self.len + 7) / 8) as usize;
        let out_len = byte_len.max(pad_to);
        let mut out = vec![0u8; out_len];
        for (wi, &word) in self.words.iter().enumerate() {
            let le = word.to_le_bytes();
            let base = wi * 8;
            for b in 0..8 {
                if base + b < byte_len {
                    out[base + b] = le[b];
                }
            }
        }
        // NTFS marks padding bits beyond volume_clusters in the final byte as 1
        let rem = (self.len & 7) as usize;
        if rem != 0 && byte_len > 0 {
            let mask = !((1u8 << rem) - 1);
            out[byte_len - 1] |= mask;
        }
        for b in &mut out[byte_len..out_len] {
            *b = 0xFF;
        }
        out
    }
}

#[cfg(test)]
mod range_tests {
    use super::*;
    #[test]
    fn word_operations_match_independent_bit_reference_at_boundaries() {
        for length in [0, 1, 63, 64, 65, 127, 128, 129, 4097] {
            let mut bits = BitSet::new(length);
            let mut expected = vec![false; length as usize];
            let mut seed = 7u64;
            for operation in 0..250 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let start = if operation % 31 == 0 {
                    u64::MAX
                } else {
                    seed % (length + 65)
                };
                let count = if operation % 17 == 0 {
                    u64::MAX
                } else {
                    seed.rotate_left(19) % (length + 65)
                };
                let set = operation % 3 != 0;
                if set {
                    bits.set_range(start, count);
                } else {
                    bits.clear_range(start, count);
                }
                for index in start..start.saturating_add(count).min(length) {
                    expected[index as usize] = set;
                }
                assert_eq!(
                    bits.count_ones(),
                    expected.iter().filter(|&&value| value).count() as u64
                );
                for (index, &value) in expected.iter().enumerate() {
                    assert_eq!(bits.get(index as u64), value);
                }
                let ranges: Vec<_> = bits.set_ranges().flat_map(|range| range).collect();
                assert_eq!(
                    ranges,
                    expected
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &value)| value.then_some(i as u64))
                        .collect::<Vec<_>>()
                );
            }
        }
    }
}
