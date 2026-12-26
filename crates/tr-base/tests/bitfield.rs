use tr_base::bitfield::Bitfield;

/// A small deterministic generator, so failures can be reproduced.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }
}

fn full(len: usize) -> Bitfield {
    let mut field = Bitfield::new(len);
    field.set_has_all();
    field
}

fn none(len: usize) -> Bitfield {
    let mut field = Bitfield::new(len);
    field.set_has_none();
    field
}

fn with_range(len: usize, range: std::ops::Range<usize>) -> Bitfield {
    let mut field = none(len);
    field.set_range(range);
    field
}

fn alternating(len: usize, remainder: usize) -> Bitfield {
    let mut field = none(len);
    (0..len).filter(|i| i % 2 == remainder).for_each(|i| field.set(i));
    field
}

#[test]
fn count_matches_testing_each_bit() {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    for _ in 0..10_000 {
        let len = 100 + random.below(1000);
        let mut field = Bitfield::new(len);
        for i in 0..len {
            field.assign(i, random.below(2) != 0);
        }

        let middle = len / 2;
        let range = random.below(middle)..middle + random.below(middle);
        let expected = range.clone().filter(|i| field.test(*i)).count();
        assert_eq!(expected, field.count_range(range));
    }

    let field = Bitfield::new(0);
    assert_eq!(0, field.count_range(0..0));
    assert_eq!(0, field.count_range(0..1));

    let mut field = Bitfield::new(100);
    assert_eq!(0, field.count_range(0..0));
    assert_eq!(0, field.count_range(0..100));
    field.set_has_all();
    assert_eq!(0, field.count_range(0..0));
    assert_eq!(1, field.count_range(0..1));
    assert_eq!(100, field.count_range(0..100));
}

#[test]
fn set_from_bools() {
    let mixed = [false, true, false, true, false, false, true, false, false, true];
    for flags in [mixed, [true; 10], [false; 10]] {
        let true_count = flags.iter().filter(|flag| **flag).count();
        let mut field = Bitfield::new(flags.len());
        field.set_from_bools(&flags);

        assert_eq!(flags.len(), field.len());
        assert_eq!(true_count == flags.len(), field.has_all());
        assert_eq!(true_count == 0, field.has_none());
        assert_eq!(true_count, field.count());
        for (i, flag) in flags.iter().enumerate() {
            assert_eq!(*flag, field.test(i));
        }
    }
}

#[test]
fn uses_the_wire_format() {
    let raw = vec![0b0000_1010; 100];
    let mut field = Bitfield::new(800);
    field.set_from_bytes(&raw);
    assert_eq!(200, field.count());
    let first: Vec<_> = (0..8).filter(|i| field.test(*i)).collect();
    assert_eq!([4, 6], first[..]);
    assert_eq!(raw, field.to_bytes());

    assert_eq!(vec![0xFF; 100], full(800).to_bytes());

    // spare bits at the end are cleared
    let mut field = Bitfield::new(1);
    field.set_from_bytes(&[0xFF]);
    assert!(field.has_all());
    assert!(!field.has_none());
    assert_eq!(1, field.count());
    assert_eq!([1 << 7], field.to_bytes()[..]);
}

#[test]
fn sets_and_clears_ranges() {
    let len = 500;
    let mut field = Bitfield::new(len);
    (0..len).filter(|i| i % 7 == 0).for_each(|i| field.set(i));
    assert!((0..len).all(|i| field.test(i) == (i % 7 == 0)));

    field.set_range(0..len);
    assert!((0..len).all(|i| field.test(i)));

    (0..len).filter(|i| i % 7 != 0).for_each(|i| field.unset(i));
    assert!((0..len).all(|i| field.test(i) == (i % 7 == 0)));

    // across bytes, on byte boundaries, and within one byte
    for range in [4..21, 8..24, 4..5] {
        field.set_range(0..64);
        field.unset_range(range.clone());
        assert!((0..64).all(|i| field.test(i) != range.contains(&i)), "{range:?}");

        field.unset_range(0..64);
        field.set_range(range.clone());
        assert!((0..64).all(|i| field.test(i) == range.contains(&i)), "{range:?}");
    }
}

#[test]
fn ranges_are_clipped() {
    let mut field = none(500);
    field.set_range(100..1000);
    assert!(!field.has_none());
    assert!(!field.has_all());
    assert_eq!(400, field.count());

    let mut field = none(500);
    field.unset_range(0..100);
    assert!(field.has_none());
    assert!(!field.has_all());
    assert_eq!(0, field.count());

    let mut field = full(500);
    field.set_range(0..100);
    assert!(field.has_all());
    assert_eq!(500, field.count());
    field.set_range(0..0);
    assert!(field.has_all());
}

#[test]
fn has_all_and_has_none() {
    let mut field = Bitfield::new(3);
    assert!(!field.has_all());
    assert!(field.has_none());

    for bit in 0..3 {
        field.set(bit);
        assert!(!field.has_all());
        assert!(!field.has_none());
        field.unset(bit);
    }
    (0..3).for_each(|bit| field.set(bit));
    assert!(field.has_all());
    assert!(!field.has_none());

    // with an unknown size, neither is true until told so
    let mut field = Bitfield::new(0);
    assert!(!field.has_all());
    assert!(!field.has_none());
    field.set_has_none();
    assert!(!field.has_all());
    assert!(field.has_none());
    field.set_has_all();
    assert!(field.has_all());
    assert!(!field.has_none());
    field.unset(5);
    assert!(field.has_all());
}

#[test]
fn percent() {
    assert_eq!(1.0, full(100).percent());
    assert_eq!(0.0, none(100).percent());
    assert_eq!(0.5, with_range(100, 0..50).percent());
    assert_eq!(0.25, with_range(100, 0..25).percent());
}

#[test]
fn bitwise_or() {
    let or = |mut a: Bitfield, b: &Bitfield| {
        a |= b;
        a
    };
    assert!(or(full(100), &none(100)).has_all());
    assert!(or(none(100), &full(100)).has_all());
    assert!(or(none(100), &none(100)).has_none());
    assert!(or(with_range(100, 0..50), &with_range(100, 50..100)).has_all());
    assert!(or(alternating(100, 0), &alternating(100, 1)).has_all());
}

#[test]
fn bitwise_and() {
    let and = |mut a: Bitfield, b: &Bitfield| {
        a &= b;
        a
    };
    assert!(and(full(100), &none(100)).has_none());
    assert!(and(none(100), &full(100)).has_none());
    assert!(and(full(100), &full(100)).has_all());
    assert!(and(with_range(100, 0..50), &with_range(100, 50..100)).has_none());
    assert!(and(alternating(100, 0), &alternating(100, 1)).has_none());
    assert_eq!(0.05, and(with_range(100, 0..10), &with_range(100, 0..5)).percent());
    assert_eq!(0.05, and(with_range(100, 0..5), &with_range(100, 0..10)).percent());
}

#[test]
fn intersects() {
    let tests = [
        (full(100), none(100), false),
        (full(100), full(100), true),
        (none(100), none(100), false),
        (with_range(100, 0..50), with_range(100, 50..100), false),
        (alternating(100, 0), alternating(100, 1), false),
        (with_range(100, 0..10), with_range(100, 0..5), true),
    ];
    for (a, b, expected) in tests {
        assert_eq!(expected, a.intersects(&b));
        assert_eq!(expected, b.intersects(&a));
    }
}

#[test]
fn bytes_have_the_full_length() {
    let mut bitfield = Bitfield::new(100);
    bitfield.set(3);
    assert_eq!(bitfield.to_bytes().len(), 13);
    assert_eq!(bitfield.to_bytes()[..2], [0x10, 0]);
}
