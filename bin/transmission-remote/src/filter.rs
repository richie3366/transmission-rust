//! Chooses torrents by a condition such as `~l:linux`.

use tr_base::num::parse_float_prefix;
use tr_variant::{Map, Variant};

use crate::display;
use crate::remote::NotANumber;

#[derive(Clone, Debug, PartialEq)]
enum Condition {
    Idle,
    Downloading,
    Uploading,
    Label(String),
    Name(String),
    Ratio(f64),
    /// Some files are not wanted.
    Partial,
    /// Matches nothing.
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Filter {
    is_negated: bool,
    condition: Condition,
}

impl Filter {
    pub fn parse(text: &str) -> Result<Self, NotANumber> {
        let (is_negated, text) = match text.strip_prefix('~') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (kind, value) = text.split_once(':').unwrap_or((text, ""));
        let condition = match kind.chars().next() {
            Some('i') => Condition::Idle,
            Some('d') => Condition::Downloading,
            Some('u') => Condition::Uploading,
            Some('l') => Condition::Label(value.to_owned()),
            Some('n') => Condition::Name(value.to_owned()),
            Some('w') => Condition::Partial,
            Some('r') => {
                let ratio = parse_float_prefix(value).ok_or_else(|| NotANumber(value.into()))?;
                Condition::Ratio(ratio.0)
            }
            _ => Condition::Unknown,
        };
        Ok(Self { is_negated, condition })
    }

    /// Torrents that lack a value never match, not even if the condition is negated.
    fn matches(&self, torrent: &Map) -> bool {
        let result = || {
            Some(match &self.condition {
                Condition::Idle => display::status(torrent) == "Idle",
                Condition::Downloading => display::status(torrent).contains("Down"),
                Condition::Uploading => {
                    let status = display::status(torrent);
                    status.contains("Up") || status == "Seeding"
                }
                Condition::Label(label) => {
                    let mut labels = torrent.list("labels").into_iter().flatten();
                    labels.any(|name| name.as_str() == Some(label))
                }
                Condition::Name(part) => torrent.str("name")?.contains(part),
                Condition::Ratio(ratio) => torrent.value::<f64>("upload_ratio")? >= *ratio,
                Condition::Partial => {
                    let size = |key: &str| torrent.value::<i64>(key).filter(|size| *size >= 0);
                    size("total_size")? > size("size_when_done")?
                }
                Condition::Unknown => false,
            })
        };
        result().is_some_and(|result| result != self.is_negated)
    }

    /// The numbers of all matching torrents, as if the user had typed them.
    pub fn choose(&self, result: &Map) -> String {
        let torrents = result.list("torrents").into_iter().flatten().filter_map(Variant::as_map);
        let mut ids: Vec<i64> = torrents
            .filter(|torrent| self.matches(torrent))
            .filter_map(|torrent| torrent.value("id"))
            .filter(|id| *id >= 0)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            // An empty text would mean that no torrents were chosen, so changes would affect the
            // whole session.
            return ",".to_owned();
        }
        ids.iter().map(|id| format!("{id},")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions_choose_torrents() {
        let json = br#"{"torrents": [
            {"id": 1, "status": 4, "name": "one", "upload_ratio": 0.5, "labels": ["a", "b"],
             "peers_sending_to_us": 1, "total_size": 9, "size_when_done": 5},
            {"id": 2, "status": 6, "name": "two", "upload_ratio": 2.0, "labels": [],
             "peers_getting_from_us": 1, "total_size": 9, "size_when_done": 9},
            {"id": 3, "status": 6, "labels": ["b"]}
        ]}"#;
        let result = tr_variant::json::parse(json).expect("valid");
        for (text, expected) in [
            ("i", "3,"),
            ("~i", "1,2,"),
            ("d", "1,"),
            ("u", "2,"),
            ("l:b", "1,3,"),
            ("~l:a", "2,3,"),
            ("n:o", "1,2,"),
            ("~n:one", "2,"),
            ("r:1.5", "2,"),
            ("w", "1,"),
            ("x", ","),
            ("~x", "1,2,3,"),
            ("", ","),
        ] {
            let filter = Filter::parse(text).expect("valid");
            assert_eq!(filter.choose(result.as_map().expect("a map")), expected, "{text}");
        }
        assert_eq!(Filter::parse("r:x"), Err(NotANumber("x".to_owned())));
    }
}
