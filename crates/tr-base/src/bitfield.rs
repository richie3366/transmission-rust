//! A set of flags in the BitTorrent wire format.

use std::ops::{BitAndAssign, BitOrAssign, Range};

/// Tracks which pieces or blocks someone has.
///
/// "Has all" and "has none" are stored without an array. This saves memory for seeds, and
/// works for magnet links, where a peer can have everything before the size is known.
#[derive(Clone, Debug, Default)]
pub struct Bitfield {
    /// Empty when every flag has the same value. Bit 0 is the high bit of the first byte.
    flags: Vec<u8>,
    len: usize,
    true_count: usize,
    all_hint: bool,
    none_hint: bool,
}

/// Bytes for `bit_count` flags that are all set. Spare bits at the end are zero.
fn all_true(bit_count: usize) -> Vec<u8> {
    let mut bytes = vec![0xFF; bit_count.div_ceil(8)];
    clear_spare_bits(&mut bytes, bit_count);
    bytes
}

fn clear_spare_bits(bytes: &mut [u8], bit_count: usize) {
    let used = bit_count % 8;
    if used != 0
        && let Some(last) = bytes.last_mut()
    {
        *last &= 0xFF << (8 - used);
    }
}

fn count_ones(bytes: &[u8]) -> usize {
    bytes.iter().map(|byte| byte.count_ones() as usize).sum()
}

/// The way of storing does not matter.
impl PartialEq for Bitfield {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len
            && self.has_all() == other.has_all()
            && self.true_count == other.true_count
            && self.to_bytes() == other.to_bytes()
    }
}

impl Eq for Bitfield {}

impl Bitfield {
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self { len, ..Self::default() }
    }

    /// The number of flags. Zero if it is not known yet.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn has_all(&self) -> bool {
        self.all_hint || (self.len > 0 && self.len == self.true_count)
    }

    #[must_use]
    pub fn has_none(&self) -> bool {
        self.none_hint || (self.len > 0 && self.true_count == 0)
    }

    #[must_use]
    pub fn test(&self, bit: usize) -> bool {
        self.has_all() || (!self.has_none() && self.test_flag(bit))
    }

    fn test_flag(&self, bit: usize) -> bool {
        self.flags.get(bit / 8).is_some_and(|byte| byte << (bit % 8) & 0x80 != 0)
    }

    /// The number of flags that are set.
    #[must_use]
    pub fn count(&self) -> usize {
        self.true_count
    }

    /// The number of flags that are set within `range`.
    #[must_use]
    pub fn count_range(&self, range: Range<usize>) -> usize {
        if range.is_empty() || self.has_none() {
            return 0;
        }
        if self.has_all() {
            return range.len();
        }
        self.count_flags(range)
    }

    fn count_flags(&self, range: Range<usize>) -> usize {
        let end = range.end.min(self.flags.len() * 8);
        if range.start >= end {
            return 0;
        }

        let (first, last) = (range.start / 8, (end - 1) / 8);
        let first_mask = 0xFF_u8 >> (range.start % 8);
        let last_mask = 0xFF_u8 << (7 - (end - 1) % 8);
        if first == last {
            return (self.flags[first] & first_mask & last_mask).count_ones() as usize;
        }
        (self.flags[first] & first_mask).count_ones() as usize
            + count_ones(&self.flags[first + 1..last])
            + (self.flags[last] & last_mask).count_ones() as usize
    }

    /// The share of flags that are set, from 0 to 1.
    #[must_use]
    pub fn percent(&self) -> f32 {
        if self.has_all() {
            1.0
        } else if self.has_none() || self.is_empty() {
            0.0
        } else {
            self.true_count as f32 / self.len as f32
        }
    }

    pub fn set_has_all(&mut self) {
        self.flags = Vec::new();
        self.true_count = self.len;
        self.all_hint = true;
        self.none_hint = false;
    }

    pub fn set_has_none(&mut self) {
        self.flags = Vec::new();
        self.true_count = 0;
        self.all_hint = false;
        self.none_hint = true;
    }

    /// The BEP 3 form: bit 0 is the high bit of the first byte, spare bits are zero.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        if !self.flags.is_empty() {
            let mut bytes = self.flags.clone();
            // Only the part up to the last flag that was set is stored.
            bytes.resize(bytes.len().max(self.len.div_ceil(8)), 0);
            bytes
        } else if self.has_all() {
            all_true(self.len)
        } else {
            vec![0; self.len.div_ceil(8)]
        }
    }

    /// Replaces every flag with bytes in BEP 3 form.
    pub fn set_from_bytes(&mut self, bytes: &[u8]) {
        self.flags = bytes.to_vec();
        if bytes.len() == self.len.div_ceil(8) {
            clear_spare_bits(&mut self.flags, self.len);
        }
        self.recount();
    }

    pub fn set_from_bools(&mut self, bools: &[bool]) {
        self.flags = vec![0; bools.len().div_ceil(8)];
        for (i, _) in bools.iter().enumerate().filter(|(_, value)| **value) {
            self.flags[i / 8] |= 0x80 >> (i % 8);
        }
        self.recount();
    }

    pub fn set(&mut self, bit: usize) {
        self.assign(bit, true);
    }

    pub fn unset(&mut self, bit: usize) {
        self.assign(bit, false);
    }

    pub fn assign(&mut self, bit: usize, value: bool) {
        if self.test(bit) == value {
            return;
        }
        // "All but one" cannot be stored until the size is known.
        if self.is_empty() && self.has_all() {
            return;
        }
        self.allocate(bit + 1);
        self.flags[bit / 8] ^= 0x80 >> (bit % 8);
        let count = if value { self.true_count + 1 } else { self.true_count - 1 };
        self.set_count(count);
    }

    pub fn set_range(&mut self, range: Range<usize>) {
        self.assign_range(range, true);
    }

    pub fn unset_range(&mut self, range: Range<usize>) {
        self.assign_range(range, false);
    }

    /// Bits past the end of the bitfield are ignored.
    pub fn assign_range(&mut self, range: Range<usize>, value: bool) {
        let range = range.start..range.end.min(self.len);
        if range.is_empty() {
            return;
        }

        let old_count = self.count_range(range.clone());
        let new_count = if value { range.len() } else { 0 };
        if old_count == new_count {
            return;
        }

        self.allocate(range.end);
        let (first, last) = (range.start / 8, (range.end - 1) / 8);
        let first_mask = 0xFF_u8 >> (range.start % 8);
        let last_mask = 0xFF_u8 << (7 - (range.end - 1) % 8);
        for (i, byte) in self.flags[first..=last].iter_mut().enumerate() {
            let mut mask = 0xFF;
            if i == 0 {
                mask &= first_mask;
            }
            if i == last - first {
                mask &= last_mask;
            }
            *byte = if value { *byte | mask } else { *byte & !mask };
        }
        self.set_count(self.true_count - old_count + new_count);
    }

    /// Whether any flag is set in both.
    #[must_use]
    pub fn intersects(&self, other: &Self) -> bool {
        if self.has_none() || other.has_none() {
            return false;
        }
        if self.has_all() || other.has_all() {
            return true;
        }
        self.flags.iter().zip(&other.flags).any(|(a, b)| a & b != 0)
    }

    /// Makes room for `bits` flags, keeping the current values.
    fn allocate(&mut self, bits: usize) {
        let has_all = self.has_all();
        let bits = if has_all { bits.max(self.true_count) } else { bits };
        let bytes = bits.div_ceil(8);
        if self.flags.len() < bytes {
            if has_all {
                self.flags = all_true(self.true_count);
            }
            self.flags.resize(bytes, 0);
        }
    }

    fn recount(&mut self) {
        self.set_count(count_ones(&self.flags));
    }

    fn set_count(&mut self, count: usize) {
        self.true_count = count;
        self.all_hint = count == self.len;
        self.none_hint = count == 0;
        if self.has_all() || self.has_none() {
            self.flags = Vec::new();
        }
    }
}

impl BitOrAssign<&Bitfield> for Bitfield {
    fn bitor_assign(&mut self, other: &Bitfield) {
        if self.has_all() || other.has_none() {
            return;
        }
        if other.has_all() || self.has_none() {
            self.clone_from(other);
            return;
        }

        let len = self.flags.len().max(other.flags.len());
        self.flags.resize(len, 0);
        for (a, b) in self.flags.iter_mut().zip(&other.flags) {
            *a |= b;
        }
        self.recount();
    }
}

impl BitAndAssign<&Bitfield> for Bitfield {
    fn bitand_assign(&mut self, other: &Bitfield) {
        if self.has_none() || other.has_all() {
            return;
        }
        if other.has_none() || self.has_all() {
            self.clone_from(other);
            return;
        }

        self.flags.truncate(other.flags.len());
        for (a, b) in self.flags.iter_mut().zip(&other.flags) {
            *a &= b;
        }
        self.recount();
    }
}
