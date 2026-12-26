use std::borrow::Cow;

use tr_base::num::parse_float;

/// A map key. Known keys are constants, so most keys need no allocation.
pub type Key = Cow<'static, str>;

/// Any value that bencoding or JSON can hold.
#[derive(Clone, Debug, PartialEq)]
pub enum Variant {
    Null,
    Bool(bool),
    Int(i64),
    Double(f64),
    /// Text, or raw bytes such as piece hashes.
    Bytes(Vec<u8>),
    List(Vec<Variant>),
    Map(Map),
}

impl Variant {
    /// Integers 0 and 1 and the words `true` and `false` count as booleans.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            Self::Int(0) => Some(false),
            Self::Int(1) => Some(true),
            Self::Bytes(bytes) if bytes == b"true" => Some(true),
            Self::Bytes(bytes) if bytes == b"false" => Some(false),
            _ => None,
        }
    }

    /// Booleans count as 0 and 1.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            Self::Bool(value) => Some(i64::from(*value)),
            _ => None,
        }
    }

    /// Integers and text holding a number are accepted: bencoding stores doubles as text.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Double(value) => Some(*value),
            Self::Int(value) => Some(*value as f64),
            Self::Bytes(_) => self.as_str().and_then(parse_float),
            _ => None,
        }
    }

    /// `None` if this is not a string, or not valid UTF-8.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(self.as_bytes()?).ok()
    }

    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_list(&self) -> Option<&[Variant]> {
        match self {
            Self::List(list) => Some(list),
            _ => None,
        }
    }

    pub fn as_list_mut(&mut self) -> Option<&mut Vec<Variant>> {
        match self {
            Self::List(list) => Some(list),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_map(&self) -> Option<&Map> {
        match self {
            Self::Map(map) => Some(map),
            _ => None,
        }
    }

    pub fn as_map_mut(&mut self) -> Option<&mut Map> {
        match self {
            Self::Map(map) => Some(map),
            _ => None,
        }
    }

    /// Two maps are combined, and entries already in `self` win. Anything else is replaced.
    pub fn merge(&mut self, other: Self) {
        match (self, other) {
            (Self::Map(map), Self::Map(other)) => map.merge(other),
            (this, other) => *this = other,
        }
    }
}

macro_rules! from_int {
    ($($type:ty),+) => {
        $(impl From<$type> for Variant {
            fn from(value: $type) -> Self {
                Self::Int(i64::from(value))
            }
        })+
    };
}

from_int!(i8, i16, i32, i64, u8, u16, u32);

impl From<u64> for Variant {
    /// Values above `i64::MAX` wrap: neither format can store them.
    fn from(value: u64) -> Self {
        Self::Int(value.cast_signed())
    }
}

impl From<usize> for Variant {
    fn from(value: usize) -> Self {
        Self::from(value as u64)
    }
}

impl From<bool> for Variant {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<f64> for Variant {
    fn from(value: f64) -> Self {
        Self::Double(value)
    }
}

impl From<&str> for Variant {
    fn from(value: &str) -> Self {
        Self::Bytes(value.as_bytes().to_vec())
    }
}

impl From<String> for Variant {
    fn from(value: String) -> Self {
        Self::Bytes(value.into_bytes())
    }
}

impl From<&[u8]> for Variant {
    fn from(value: &[u8]) -> Self {
        Self::Bytes(value.to_vec())
    }
}

impl From<Map> for Variant {
    fn from(value: Map) -> Self {
        Self::Map(value)
    }
}

impl<T: Into<Self>> From<Vec<T>> for Variant {
    fn from(values: Vec<T>) -> Self {
        Self::List(values.into_iter().map(Into::into).collect())
    }
}

/// Reads a typed value, with the conversions described on the `Variant::as_*` methods.
pub trait FromVariant: Sized {
    fn from_variant(value: &Variant) -> Option<Self>;
}

macro_rules! int_from_variant {
    ($($type:ty),+) => {
        $(impl FromVariant for $type {
            fn from_variant(value: &Variant) -> Option<Self> {
                value.as_i64()?.try_into().ok()
            }
        })+
    };
}

int_from_variant!(i8, i16, i32, i64, u8, u16, u32, u64, usize);

impl FromVariant for bool {
    fn from_variant(value: &Variant) -> Option<Self> {
        value.as_bool()
    }
}

impl FromVariant for f64 {
    fn from_variant(value: &Variant) -> Option<Self> {
        value.as_f64()
    }
}

impl FromVariant for String {
    fn from_variant(value: &Variant) -> Option<Self> {
        value.as_str().map(str::to_owned)
    }
}

/// Entries in insertion order. Both formats sort them by key when writing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Map {
    entries: Vec<(Key, Variant)>,
}

impl Map {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Key, &Variant)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    fn position(&self, key: &str) -> Option<usize> {
        self.entries.iter().position(|(item, _)| item == key)
    }

    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.position(key).is_some()
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Variant> {
        self.position(key).map(|i| &self.entries[i].1)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Variant> {
        self.position(key).map(|i| &mut self.entries[i].1)
    }

    /// `None` if the entry is missing or has another type.
    #[must_use]
    pub fn value<T: FromVariant>(&self, key: &str) -> Option<T> {
        self.get(key).and_then(T::from_variant)
    }

    #[must_use]
    pub fn str(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }

    #[must_use]
    pub fn list(&self, key: &str) -> Option<&[Variant]> {
        self.get(key)?.as_list()
    }

    #[must_use]
    pub fn map(&self, key: &str) -> Option<&Map> {
        self.get(key)?.as_map()
    }

    /// Adds or replaces an entry.
    pub fn insert(&mut self, key: impl Into<Key>, value: impl Into<Variant>) {
        let key = key.into();
        let value = value.into();
        match self.position(&key) {
            Some(i) => self.entries[i].1 = value,
            None => self.entries.push((key, value)),
        }
    }

    /// Adds an entry unless the key is taken. Returns whether it was added.
    pub fn try_insert(&mut self, key: impl Into<Key>, value: impl Into<Variant>) -> bool {
        let key = key.into();
        let is_new = !self.contains(&key);
        if is_new {
            self.entries.push((key, value.into()));
        }
        is_new
    }

    pub fn remove(&mut self, key: &str) -> Option<Variant> {
        self.position(key).map(|i| self.entries.remove(i).1)
    }

    /// Does nothing if `old` is missing or `new` is taken.
    pub fn rename(&mut self, old: &str, new: impl Into<Key>) {
        let new = new.into();
        if !self.contains(&new)
            && let Some(i) = self.position(old)
        {
            self.entries[i].0 = new;
        }
    }

    /// Adds the entries of `other` whose keys are not taken.
    pub fn merge(&mut self, other: Self) {
        for (key, value) in other {
            self.try_insert(key, value);
        }
    }

    pub(crate) fn sorted(&self) -> Vec<(&str, &Variant)> {
        let mut entries: Vec<_> = self.entries.iter().map(|(k, v)| (k.as_ref(), v)).collect();
        entries.sort_by_key(|(key, _)| *key);
        entries
    }

    pub(crate) fn entry_mut(&mut self, index: usize) -> &mut (Key, Variant) {
        &mut self.entries[index]
    }
}

impl IntoIterator for Map {
    type Item = (Key, Variant);
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl<K: Into<Key>, V: Into<Variant>> FromIterator<(K, V)> for Map {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut map = Self::new();
        for (key, value) in iter {
            map.insert(key, value);
        }
        map
    }
}
