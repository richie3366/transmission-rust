//! The list of files in a torrent, and safe names for them.

use std::collections::HashMap;

use tr_base::mime::mime_type_for_filename;
use tr_base::strings::strip;
use tr_base::types::FileIndex;

/// Added to the names of files that are not complete yet.
pub const PARTIAL_FILE_SUFFIX: &str = ".part";

/// Paths use `/` as separator and are relative to the download folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TorrentFiles {
    files: Vec<(String, u64)>,
}

impl TorrentFiles {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    #[must_use]
    pub fn path(&self, file: FileIndex) -> &str {
        &self.files[file].0
    }

    #[must_use]
    pub fn size(&self, file: FileIndex) -> u64 {
        self.files[file].1
    }

    #[must_use]
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|(_, size)| size).sum()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, u64)> {
        self.files.iter().map(|(path, size)| (path.as_str(), *size))
    }

    pub fn add(&mut self, path: impl Into<String>, size: u64) {
        self.files.push((path.into(), size));
    }

    pub fn set_path(&mut self, file: FileIndex, path: impl Into<String>) {
        self.files[file].0 = path.into();
    }

    pub(crate) fn prepend_folder(&mut self, folder: &str) {
        for (path, _) in &mut self.files {
            *path = format!("{folder}/{path}");
        }
    }

    /// The first path that is listed twice.
    pub(crate) fn duplicate_path(&self) -> Option<&str> {
        let mut paths: Vec<_> = self.iter().map(|(path, _)| path).collect();
        paths.sort_unstable();
        paths.array_windows().find(|[a, b]| a == b).map(|[path, _]| *path)
    }

    /// Whether each file has a name of its own, below one common folder. Anything else means that
    /// names were assigned to the wrong files.
    #[must_use]
    pub fn is_consistent(&self) -> bool {
        let root = |path: &str| path.split('/').next().map(str::to_owned);
        let first = self.files.first().and_then(|(path, _)| root(path));
        self.duplicate_path().is_none() && self.iter().all(|(path, _)| root(path) == first)
    }

    /// The type that makes up most of the torrent, by size.
    #[must_use]
    pub fn primary_mime_type(&self) -> &'static str {
        let mut sizes = HashMap::<_, u64>::new();
        for (path, size) in self.iter() {
            *sizes.entry(mime_type_for_filename(path)).or_default() += size;
        }
        sizes
            .into_iter()
            .max_by_key(|(mime_type, size)| (*size, *mime_type))
            .map_or("application/octet-stream", |(mime_type, _)| mime_type)
    }
}

/// Which file name rules to follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameRules {
    /// The rules of the system we are running on.
    ThisSystem,
    /// The rules of every system.
    AllSystems,
}

impl NameRules {
    fn unix(self) -> bool {
        self == Self::AllSystems || !cfg!(windows)
    }

    fn windows(self) -> bool {
        self == Self::AllSystems || cfg!(windows)
    }

    fn is_reserved_name(self, name: &str) -> bool {
        (self.unix() && matches!(name, "." | ".."))
            || (self.windows() && is_windows_device_name(name))
    }

    fn is_reserved_char(self, ch: char) -> bool {
        ch < ' ' || ch == '/' || (self.windows() && r#""*:<>?\|"#.contains(ch))
    }
}

/// Names such as `CON` and `com1.txt`, which Windows gives a special meaning.
fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    match stem.as_str() {
        "AUX" | "CON" | "NUL" | "PRN" => true,
        _ => {
            stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && matches!(stem.as_bytes()[3], b'1'..=b'9')
        }
    }
}

fn push_clean_component(component: &str, rules: NameRules, out: &mut String) {
    // Windows drops these silently, so two names could become one.
    let component = if cfg!(windows) { strip(component).trim_end_matches('.') } else { component };
    if rules.is_reserved_name(component) {
        out.push('_');
    }
    out.extend(component.chars().map(|ch| if rules.is_reserved_char(ch) { '_' } else { ch }));
}

/// Makes a path safe to create: no `..`, no control characters, no reserved names.
#[must_use]
pub fn sanitize_path(path: &str, rules: NameRules) -> String {
    let mut out = String::with_capacity(path.len());
    for (i, component) in path.split_terminator('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        push_clean_component(component, rules, &mut out);
    }
    out
}

#[must_use]
pub fn is_path_sanitized(path: &str, rules: NameRules) -> bool {
    sanitize_path(path, rules) == path
}
