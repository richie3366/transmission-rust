//! Quantities of data and speeds, with human-readable formatting.

use std::marker::PhantomData;
use std::ops::{Add, AddAssign, Div, Mul};
use std::sync::RwLock;

use crate::locale::format_float;

/// The scale of a unit: bytes, kilobytes, and so on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Scale {
    Bytes = 0,
    Kilo = 1,
    Mega = 2,
    Giga = 3,
    Tera = 4,
}

/// How to convert and name the units of one kind of quantity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Units {
    /// 1000 or 1024.
    pub base: u64,
    pub names: [String; 5],
}

impl Units {
    #[must_use]
    pub fn new(base: u64, names: [&str; 5]) -> Self {
        Self {
            base,
            names: names.map(str::to_owned),
        }
    }

    #[must_use]
    pub fn multiplier(&self, scale: Scale) -> u64 {
        self.base.pow(scale as u32)
    }

    fn format(&self, quantity: u64) -> String {
        let mut value = quantity as f64;
        let mut index = 0;
        loop {
            let name = &self.names[index];
            let is_last = self.names.get(index + 1).is_none_or(String::is_empty);
            let decimals = if (value - value.floor()).abs() < 0.001 && (value < 999.5 || is_last) {
                Some(0)
            } else if value < 99.995 {
                Some(2)
            } else if value < 999.95 || is_last {
                Some(1)
            } else {
                None
            };
            if let Some(decimals) = decimals {
                return format!("{} {name}", format_float(value, decimals));
            }
            value /= self.base as f64;
            index += 1;
        }
    }
}

/// A kind of quantity. Applications can replace the units, for example to translate the names.
pub trait Kind: Copy {
    fn with_units<R>(f: impl FnOnce(&Units) -> R) -> R;
    fn set_units(units: Units);
}

macro_rules! kind {
    ($(#[$meta:meta])* $kind:ident, $alias:ident, $base:expr, $names:expr) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $kind;

        impl Kind for $kind {
            fn with_units<R>(f: impl FnOnce(&Units) -> R) -> R {
                let units = Self::storage().read().unwrap_or_else(|p| p.into_inner());
                f(&units)
            }

            fn set_units(units: Units) {
                *Self::storage().write().unwrap_or_else(|p| p.into_inner()) = units;
            }
        }

        impl $kind {
            fn storage() -> &'static RwLock<Units> {
                static UNITS: std::sync::LazyLock<RwLock<Units>> =
                    std::sync::LazyLock::new(|| RwLock::new(Units::new($base, $names)));
                &UNITS
            }
        }

        $(#[$meta])*
        pub type $alias = Quantity<$kind>;
    };
}

kind!(MemoryKind, Memory, 1024, ["B", "KiB", "MiB", "GiB", "TiB"]);
kind!(StorageKind, Storage, 1000, ["B", "kB", "MB", "GB", "TB"]);
kind!(
    /// Bytes per second.
    SpeedKind,
    Speed,
    1000,
    ["B/s", "kB/s", "MB/s", "GB/s", "TB/s"]
);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Quantity<K> {
    base: u64,
    kind: PhantomData<K>,
}

impl<K: Kind> Quantity<K> {
    pub const ZERO: Self = Self::from_base(0);

    /// `value` is in bytes or bytes per second.
    #[must_use]
    pub const fn from_base(value: u64) -> Self {
        Self {
            base: value,
            kind: PhantomData,
        }
    }

    #[must_use]
    pub fn new(value: u64, scale: Scale) -> Self {
        Self::from_base(value.saturating_mul(K::with_units(|units| units.multiplier(scale))))
    }

    /// Fractions of a base unit are dropped.
    #[must_use]
    pub fn from_float(value: f64, scale: Scale) -> Self {
        Self::from_base((value * K::with_units(|units| units.multiplier(scale)) as f64) as u64)
    }

    #[must_use]
    pub const fn base_quantity(self) -> u64 {
        self.base
    }

    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.base == 0
    }

    #[must_use]
    pub fn count(self, scale: Scale) -> f64 {
        self.base as f64 / K::with_units(|units| units.multiplier(scale)) as f64
    }
}

impl<K: Kind> std::fmt::Display for Quantity<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&K::with_units(|units| units.format(self.base)))
    }
}

impl<K: Kind> Add for Quantity<K> {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self::from_base(self.base.saturating_add(other.base))
    }
}

impl<K: Kind> AddAssign for Quantity<K> {
    fn add_assign(&mut self, other: Self) {
        *self = *self + other;
    }
}

impl<K: Kind> std::iter::Sum for Quantity<K> {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::ZERO, Add::add)
    }
}

impl<K: Kind> Mul<u64> for Quantity<K> {
    type Output = Self;
    fn mul(self, factor: u64) -> Self {
        Self::from_base(self.base.saturating_mul(factor))
    }
}

impl<K: Kind> Div<u64> for Quantity<K> {
    type Output = Self;
    fn div(self, divisor: u64) -> Self {
        Self::from_base(self.base / divisor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_between_scales() {
        let value = Speed::new(1, Scale::Mega);
        assert_eq!(1_000_000, value.base_quantity());
        assert_eq!(1000.0, value.count(Scale::Kilo));
        assert_eq!(1.0, value.count(Scale::Mega));
        assert_eq!(0.001, value.count(Scale::Giga));
        assert_eq!(1024, Memory::new(1, Scale::Kilo).base_quantity());
        assert!(Speed::default().is_zero());
        assert!(!Speed::new(1, Scale::Bytes).is_zero());
    }

    #[test]
    fn formats_for_people() {
        assert_eq!("1 MB/s", Speed::new(1, Scale::Mega).to_string());
        assert_eq!("1 B/s", Speed::new(1, Scale::Bytes).to_string());
        assert_eq!("10 kB/s", Speed::new(10, Scale::Kilo).to_string());
        assert_eq!("999 kB/s", Speed::new(999, Scale::Kilo).to_string());
        assert_eq!(
            "99.22 kB/s",
            Speed::from_float(99.22222, Scale::Kilo).to_string()
        );
        assert_eq!(
            "999.2 kB/s",
            Speed::from_float(999.22222, Scale::Kilo).to_string()
        );
        assert_eq!("5000 TB", Storage::new(5000, Scale::Tera).to_string());
    }
}
