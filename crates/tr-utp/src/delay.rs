//! One-way delay measurements.

const SAMPLES: usize = 3;
/// Clocks drift apart, so the lowest delay is forgotten after this many minutes.
const BASE_MINUTES: usize = 13;
const BASE_STEP_MS: u64 = 60_000;

/// Compares two values of a wrapping counter: the shorter way round decides.
pub fn is_before_u32(a: u32, b: u32) -> bool {
    b.wrapping_sub(a) < a.wrapping_sub(b)
}

/// Like [`is_before_u32`], for sequence numbers.
pub fn is_before_u16(a: u16, b: u16) -> bool {
    b.wrapping_sub(a) < a.wrapping_sub(b)
}

/// Separates queuing delay from the fixed part of the measured delay.
///
/// The fixed part is the lowest recent value. It includes the difference between both clocks, so
/// it has no meaning by itself and may wrap.
#[derive(Clone, Debug)]
pub struct DelayHistory {
    base: Option<u32>,
    base_history: [u32; BASE_MINUTES],
    base_index: usize,
    base_step_at: u64,
    /// Recent delays above the base, in microseconds.
    recent: [u32; SAMPLES],
    recent_index: usize,
}

impl DelayHistory {
    pub fn new(now_ms: u64) -> Self {
        Self {
            base: None,
            base_history: [0; BASE_MINUTES],
            base_index: 0,
            base_step_at: now_ms,
            recent: [0; SAMPLES],
            recent_index: 0,
        }
    }

    pub fn base(&self) -> Option<u32> {
        self.base
    }

    /// Moves the base up, to follow the drift of the other clock.
    pub fn shift(&mut self, offset: u32) {
        for entry in &mut self.base_history {
            *entry = entry.wrapping_add(offset);
        }
        self.base = self.base.map(|base| base.wrapping_add(offset));
    }

    pub fn add(&mut self, sample: u32, now_ms: u64) {
        let mut base = *self.base.get_or_insert_with(|| {
            self.base_history = [sample; BASE_MINUTES];
            sample
        });
        let current = &mut self.base_history[self.base_index];
        if is_before_u32(sample, *current) {
            *current = sample;
        }
        if is_before_u32(sample, base) {
            base = sample;
        }

        self.recent[self.recent_index] = sample.wrapping_sub(base);
        self.recent_index = (self.recent_index + 1) % SAMPLES;

        if now_ms.saturating_sub(self.base_step_at) > BASE_STEP_MS {
            self.base_step_at = now_ms;
            self.base_index = (self.base_index + 1) % BASE_MINUTES;
            self.base_history[self.base_index] = sample;
            base = self.base_history[0];
            for &entry in &self.base_history {
                if is_before_u32(entry, base) {
                    base = entry;
                }
            }
        }
        self.base = Some(base);
    }

    /// The lowest recent queuing delay, in microseconds. Zero until there are enough samples.
    pub fn queuing(&self) -> u32 {
        self.recent.into_iter().min().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_comparison() {
        assert!(is_before_u32(1, 2));
        assert!(!is_before_u32(2, 1));
        assert!(is_before_u32(u32::MAX, 0));
        assert!(!is_before_u32(5, 5));
        assert!(is_before_u16(0xfff0, 3));
        assert!(!is_before_u16(3, 0xfff0));
    }

    #[test]
    fn queuing_delay_is_relative_to_the_lowest_sample() {
        let mut history = DelayHistory::new(0);
        for sample in [1000, 1500, 1700] {
            history.add(sample, 0);
        }
        assert_eq!(history.queuing(), 0);
        history.add(1600, 0);
        assert_eq!(history.queuing(), 500);
        assert_eq!(history.base(), Some(1000));
    }

    #[test]
    fn samples_may_wrap() {
        let mut history = DelayHistory::new(0);
        history.add(0xffff_ff00, 0);
        for _ in 0..3 {
            history.add(0x400, 0);
        }
        assert_eq!(history.queuing(), 0x500);
        history.add(0xffff_fe00, 0);
        assert_eq!(history.base(), Some(0xffff_fe00));
    }

    #[test]
    fn old_base_is_forgotten() {
        let mut history = DelayHistory::new(0);
        history.add(100, 0);
        for minute in 1..=13_u64 {
            history.add(5000, minute * 60_001);
        }
        assert_eq!(history.base(), Some(5000));
    }
}
