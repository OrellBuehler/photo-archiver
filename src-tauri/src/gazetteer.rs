//! The towns the place field offers while typing: about 240 000 towns of 500
//! people or more from GeoNames (CC BY 4.0), packed by `data/build-gazetteer.py`
//! into `data/gazetteer.z`. The list is part of the program, so nothing is
//! looked up online. It is unpacked when first needed and kept.

use std::collections::HashMap;
use std::io::Read;
use std::sync::OnceLock;

use anyhow::{ensure, Result};
use flate2::read::ZlibDecoder;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

static PACKED: &[u8] = include_bytes!("../data/gazetteer.z");

const HEADER: &str = "#PA-GAZETTEER 1";

/// Shorter than this matches too much to be worth offering.
pub const MIN_QUERY: usize = 2;

#[derive(Debug, Clone, PartialEq)]
pub struct Town {
    /// The name that was looked for when it is one of the town's other names
    /// (`München` for Munich), else the town's own.
    pub name: String,
    pub region: Option<String>,
    pub country: String,
    pub lat: f64,
    pub lon: f64,
    pub population: u32,
}

/// A name of a town as it is looked for, kept in `Gazetteer::arena`.
struct Key {
    start: u32,
    len: u8,
    town: u32,
    /// 0 for the name of the town, then its other names in the order they come.
    alt: u8,
}

#[derive(Default)]
struct Gazetteer {
    text: String,
    lines: Vec<u32>,
    population: Vec<u32>,
    keys: Vec<Key>,
    arena: String,
    countries: HashMap<String, String>,
    regions: HashMap<String, String>,
}

/// A name as it is looked for: lower case, without accents (`é` is `e`, `ß` is
/// `ss`, `ø` is `o`) and with every run of anything but letters and digits as
/// one space, so `St.-Gallen` is `st gallen`. With `german`, `ä ö ü` are `ae oe
/// ue`, which is how they are typed on a keyboard without them.
pub fn fold(text: &str, german: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    let push = |out: &mut String, c: char, gap: &mut bool| {
        if *gap && !out.is_empty() {
            out.push(' ');
        }
        *gap = false;
        out.push(c);
    };
    for c in text.nfc().flat_map(char::to_lowercase) {
        let spelled = match c {
            'ä' if german => "ae",
            'ö' if german => "oe",
            'ü' if german => "ue",
            'ß' => "ss",
            'æ' => "ae",
            'œ' => "oe",
            'ø' => "o",
            'đ' | 'ð' => "d",
            'þ' => "th",
            'ł' => "l",
            'ı' => "i",
            'ħ' => "h",
            _ => "",
        };
        if !spelled.is_empty() {
            spelled.chars().for_each(|s| push(&mut out, s, &mut gap));
            continue;
        }
        for d in std::iter::once(c).nfd().filter(|d| !is_combining_mark(*d)) {
            if d.is_alphanumeric() {
                push(&mut out, d, &mut gap);
            } else {
                gap = true;
            }
        }
    }
    out
}

/// How a name can be typed: without its accents, and with its umlauts spelled
/// out when it has any. One entry when both come to the same.
pub fn variants(text: &str) -> Vec<String> {
    let plain = fold(text, false);
    let german = fold(text, true);
    if plain == german {
        vec![plain]
    } else {
        vec![plain, german]
    }
}

impl Gazetteer {
    fn unpack() -> Result<Self> {
        let mut text = String::new();
        ZlibDecoder::new(PACKED).read_to_string(&mut text)?;
        ensure!(text.starts_with(HEADER), "not a town list");
        let mut g = Gazetteer::default();
        let mut pos = 0;
        for line in text.split('\n') {
            let start = pos;
            pos += line.len() + 1;
            if let Some((cc, name)) = line.strip_prefix("#C\t").and_then(|l| l.split_once('\t')) {
                g.countries.insert(cc.into(), name.into());
            } else if let Some((code, name)) =
                line.strip_prefix("#R\t").and_then(|l| l.split_once('\t'))
            {
                g.regions.insert(code.into(), name.into());
            } else if !line.starts_with('#') && !line.is_empty() {
                g.add(line, start)?;
            }
        }
        g.text = text;
        Ok(g)
    }

    fn add(&mut self, line: &str, start: usize) -> Result<()> {
        let f: Vec<&str> = line.splitn(7, '\t').collect();
        ensure!(f.len() == 7, "a town without its data: {line}");
        let town = self.lines.len() as u32;
        self.lines.push(start as u32);
        self.population.push(f[6].parse().unwrap_or(0));
        let mut seen: Vec<String> = Vec::new();
        for (alt, name) in names(f[2], f[3]).enumerate() {
            for key in variants(name) {
                if key.is_empty() || key.len() > u8::MAX as usize || seen.contains(&key) {
                    continue;
                }
                self.keys.push(Key {
                    start: self.arena.len() as u32,
                    len: key.len() as u8,
                    town,
                    alt: alt.min(u8::MAX as usize) as u8,
                });
                self.arena.push_str(&key);
                seen.push(key);
            }
        }
        Ok(())
    }

    fn town(&self, index: u32, alt: u8) -> Option<Town> {
        let rest = self.text.get(self.lines[index as usize] as usize..)?;
        let line = rest.split('\n').next()?;
        let f: Vec<&str> = line.splitn(7, '\t').collect();
        let (cc, admin) = (f.first()?, f.get(1)?);
        Some(Town {
            name: names(f.get(2)?, f.get(3)?).nth(alt as usize)?.to_string(),
            region: self.regions.get(&format!("{cc}.{admin}")).cloned(),
            country: self
                .countries
                .get(*cc)
                .cloned()
                .unwrap_or_else(|| cc.to_string()),
            lat: f.get(4)?.parse().ok()?,
            lon: f.get(5)?.parse().ok()?,
            population: f.get(6)?.parse().unwrap_or(0),
        })
    }

    fn search(&self, query: &str, limit: usize) -> Vec<Town> {
        let word = format!(" {query}");
        // The best way each town matches: its name is it (0), starts with it
        // (1) or has a word that does (2).
        let mut hits: Vec<(u8, u32, u8)> = Vec::new();
        let mut last = u32::MAX;
        for k in &self.keys {
            let start = k.start as usize;
            let key = &self.arena[start..start + k.len as usize];
            let rank = if key == query {
                0
            } else if key.starts_with(query) {
                1
            } else if key.contains(&word) {
                2
            } else {
                continue;
            };
            match hits.last_mut() {
                Some(hit) if k.town == last => {
                    if (rank, k.alt) < (hit.0, hit.2) {
                        (hit.0, hit.2) = (rank, k.alt);
                    }
                }
                _ => {
                    hits.push((rank, k.town, k.alt));
                    last = k.town;
                }
            }
        }
        hits.sort_by_key(|&(rank, town, _)| {
            (
                rank,
                std::cmp::Reverse(self.population[town as usize]),
                town,
            )
        });
        hits.into_iter()
            .filter_map(|(_, town, alt)| self.town(town, alt))
            .take(limit)
            .collect()
    }
}

/// The name of a town and its other names, as one line of the list has them.
fn names<'a>(name: &'a str, others: &'a str) -> impl Iterator<Item = &'a str> {
    std::iter::once(name).chain(others.split('|').filter(|o| !o.is_empty()))
}

fn load() -> &'static Gazetteer {
    static LIST: OnceLock<Gazetteer> = OnceLock::new();
    LIST.get_or_init(|| {
        Gazetteer::unpack().unwrap_or_else(|e| {
            log::error!("the list of towns cannot be read: {e}");
            Gazetteer::default()
        })
    })
}

/// Unpack the list now, so the first search does not wait for it.
pub fn warm_up() {
    load();
}

/// The towns whose name, or one of their other names, is what was typed or
/// starts with it or has a word that does, the largest first. An exact name
/// comes before the others. Case, accents and umlaut spellings do not matter
/// (`Zurich`, `Zürich`, `zuerich`).
pub fn search(query: &str, limit: usize) -> Vec<Town> {
    let query = fold(query, false);
    if query.chars().count() < MIN_QUERY || limit == 0 {
        return Vec::new();
    }
    load().search(&query, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(query: &str) -> Town {
        search(query, 5)
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("nothing for {query:?}"))
    }

    #[test]
    fn names_are_folded_for_looking_up() {
        assert_eq!(fold("Zürich", false), "zurich");
        assert_eq!(fold("Zürich", true), "zuerich");
        assert_eq!(fold("ZUERICH", true), "zuerich");
        assert_eq!(fold("Straße", false), "strasse");
        assert_eq!(fold("Strauß", true), "strauss");
        assert_eq!(fold("Tromsø", false), "tromso");
        assert_eq!(fold("Łódź", false), "lodz");
        assert_eq!(fold("Kraków", false), "krakow");
        assert_eq!(fold("St.-Gallen", false), "st gallen");
        assert_eq!(fold("  L'Aquila  ", false), "l aquila");
        assert_eq!(fold("Zu\u{308}rich", false), "zurich");
        assert_eq!(fold("...", false), "");
        assert_eq!(variants("Zürich"), ["zurich", "zuerich"]);
        assert_eq!(variants("Bern"), ["bern"]);
    }

    #[test]
    fn the_bundled_list_is_complete() {
        let g = load();
        assert!(g.lines.len() > 200_000, "{} towns", g.lines.len());
        assert!(g.countries.len() > 200);
        assert!(g.regions.len() > 3000);
        assert_eq!(g.countries["CH"], "Switzerland");
        assert!(g.keys.windows(2).all(|w| w[0].town <= w[1].town));
        assert!(g
            .keys
            .iter()
            .all(|k| (k.start as usize + k.len as usize) <= g.arena.len()));
    }

    #[test]
    fn zurich_is_found_however_it_is_typed() {
        for q in [
            "Zürich",
            "zurich",
            "ZURICH",
            "zuerich",
            "Zuerich",
            " zürich ",
            "Zu\u{308}rich",
        ] {
            let t = first(q);
            assert_eq!(
                (t.name.as_str(), t.country.as_str()),
                ("Zürich", "Switzerland"),
                "{q:?}"
            );
            assert!(
                (t.lat - 47.37).abs() < 0.05 && (t.lon - 8.55).abs() < 0.05,
                "{q:?}"
            );
            assert!(t.region.is_some(), "{q:?}");
        }
        // Part of a name finds it too, and a word in the middle of one.
        assert_eq!(first("Zuri").name, "Zürich");
        assert_eq!(first("Interlak").name, "Interlaken");
        assert!(search("Gallen", 10)
            .iter()
            .any(|t| t.name.contains("Gallen")));
    }

    #[test]
    fn a_town_is_found_by_its_other_names_and_answers_with_the_one_typed() {
        let t = first("München");
        assert_eq!(
            (t.name.as_str(), t.country.as_str()),
            ("München", "Germany")
        );
        assert_eq!(first("muenchen").name, "München");
        assert_eq!(first("Munich").name, "Munich");
        assert_eq!(first("Wien").name, "Wien");
        assert_eq!(first("Wien").country, "Austria");
        assert_eq!(first("Vienna").name, "Vienna");
        assert_eq!(first("Vienna").country, "Austria");
        assert_eq!(first("Cologne").name, "Cologne");
        assert_eq!(first("Köln").country, "Germany");
        assert_eq!(first("Koeln").country, "Germany");
        assert_eq!(first("Zurigo").name, "Zurigo");
        assert_eq!(first("Zurigo").country, "Switzerland");
    }

    #[test]
    fn an_exact_name_comes_before_a_longer_one_and_the_larger_town_before_the_smaller() {
        let found = search("Bern", 20);
        assert_eq!(found[0].name, "Bern");
        assert_eq!(found[0].country, "Switzerland");
        assert!(found.iter().skip(1).any(|t| t.name != "Bern"));
        let pops: Vec<u32> = found
            .iter()
            .take_while(|t| t.name == "Bern")
            .map(|t| t.population)
            .collect();
        assert!(pops.windows(2).all(|w| w[0] >= w[1]), "{pops:?}");
        // Several towns of one name: all there, with where they are.
        let neustadt = search("Neustadt", 50);
        let exact: Vec<_> = neustadt.iter().filter(|t| t.name == "Neustadt").collect();
        assert!(exact.len() > 5);
        assert!(exact.iter().all(|t| t.region.is_some()));
    }

    #[test]
    fn what_is_not_a_town_finds_nothing() {
        assert!(search("", 5).is_empty());
        assert!(search("z", 5).is_empty());
        assert!(search("...", 5).is_empty());
        assert!(search("xqzvwk", 5).is_empty());
        assert!(search("Zürich", 0).is_empty());
        assert_eq!(search("Bern", 3).len(), 3);
    }
}
