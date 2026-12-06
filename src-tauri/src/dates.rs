use std::sync::OnceLock;

use regex::Regex;

/// How sure a photo's date is. Stored as text in `images.date_precision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Precision {
    /// A known year, and maybe the month.
    #[default]
    Exact,
    /// Around that year: `c. 1975`.
    Circa,
    /// Somewhere in that decade; the year is the first of it: `1970s`.
    Decade,
}

impl Precision {
    pub fn parse(s: &str) -> Self {
        match s {
            "circa" => Precision::Circa,
            "decade" => Precision::Decade,
            _ => Precision::Exact,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Precision::Exact => "exact",
            Precision::Circa => "circa",
            Precision::Decade => "decade",
        }
    }
}

/// A photo's date as filed: year, month and how precise they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhotoDate {
    pub year: Option<i64>,
    pub month: Option<i64>,
    pub precision: Precision,
}

impl PhotoDate {
    /// Applies what each precision means: without a year nothing can be rough,
    /// a circa or decade date has no month, and a decade starts on a multiple of ten.
    pub fn new(year: Option<i64>, month: Option<i64>, precision: Precision) -> Self {
        let Some(y) = year else {
            return PhotoDate {
                year,
                month,
                precision: Precision::Exact,
            };
        };
        match precision {
            Precision::Exact => PhotoDate {
                year,
                month,
                precision,
            },
            Precision::Circa => PhotoDate {
                year,
                month: None,
                precision,
            },
            Precision::Decade => PhotoDate {
                year: Some(y - y.rem_euclid(10)),
                month: None,
                precision,
            },
        }
    }

    /// How a rough date reads in file metadata: `circa 1975` or `1970s`.
    /// An exact date needs no note.
    pub fn note(&self) -> Option<String> {
        let y = self.year?;
        match self.precision {
            Precision::Exact => None,
            Precision::Circa => Some(format!("circa {y}")),
            Precision::Decade => Some(format!("{y}s")),
        }
    }
}

fn year_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?ix)^(?:
                (?P<plain>\d{4})
              | (?:~|c\.?|ca\.?|circa)\s*(?P<circa>\d{4})
              | (?P<circa_q>\d{4})\s*\?
              | (?P<decade_x>\d{3})x
              | (?P<decade_s>\d{3})0'?s
            )$",
        )
        .unwrap()
    })
}

/// Read a year as typed or as named on a folder: `1975`, `~1975`, `c1975`,
/// `ca 1975`, `circa 1975` and `1975?` (around that year), `1970s` and `197x`
/// (that decade). Years outside 1800–2099 are rejected.
pub fn parse_year(s: &str) -> Option<(i64, Precision)> {
    let c = year_re().captures(s.trim())?;
    let num = |name: &str| c.name(name).and_then(|m| m.as_str().parse::<i64>().ok());
    let (year, precision) = if let Some(y) = num("plain") {
        (y, Precision::Exact)
    } else if let Some(y) = num("circa").or_else(|| num("circa_q")) {
        (y, Precision::Circa)
    } else {
        (
            num("decade_x").or_else(|| num("decade_s"))? * 10,
            Precision::Decade,
        )
    };
    (1800..=2099).contains(&year).then_some((year, precision))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_years() {
        use Precision::*;
        for (text, want) in [
            ("1975", Some((1975, Exact))),
            (" 1975 ", Some((1975, Exact))),
            ("~1975", Some((1975, Circa))),
            ("~ 1975", Some((1975, Circa))),
            ("c1975", Some((1975, Circa))),
            ("c. 1975", Some((1975, Circa))),
            ("C.1975", Some((1975, Circa))),
            ("ca 1975", Some((1975, Circa))),
            ("ca. 1975", Some((1975, Circa))),
            ("circa 1975", Some((1975, Circa))),
            ("Circa1975", Some((1975, Circa))),
            ("1975?", Some((1975, Circa))),
            ("1975 ?", Some((1975, Circa))),
            ("1970s", Some((1970, Decade))),
            ("1970S", Some((1970, Decade))),
            ("1970's", Some((1970, Decade))),
            ("197x", Some((1970, Decade))),
            ("197X", Some((1970, Decade))),
            ("180x", Some((1800, Decade))),
            ("209x", Some((2090, Decade))),
            ("2099", Some((2099, Exact))),
            ("", None),
            ("19", None),
            ("1975s", None),
            ("19x", None),
            ("1975x", None),
            ("1799", None),
            ("2100", None),
            ("210x", None),
            ("~", None),
            ("~19", None),
            ("x1975", None),
            ("1975??", None),
            ("circa", None),
            ("about 1975", None),
            ("1975 1980", None),
        ] {
            assert_eq!(parse_year(text), want, "{text:?}");
        }
    }

    #[test]
    fn dates_follow_their_precision() {
        use Precision::*;
        let date = |y, m, p| PhotoDate::new(y, m, p);
        assert_eq!(
            date(Some(1978), Some(6), Exact),
            PhotoDate {
                year: Some(1978),
                month: Some(6),
                precision: Exact
            }
        );
        assert_eq!(date(Some(1975), Some(6), Circa).month, None);
        let decade = date(Some(1975), Some(6), Decade);
        assert_eq!(
            (decade.year, decade.month, decade.precision),
            (Some(1970), None, Decade)
        );
        assert_eq!(date(Some(1970), None, Decade).year, Some(1970));
        // Nothing to be unsure about without a year.
        assert_eq!(date(None, None, Circa).precision, Exact);
        assert_eq!(
            date(None, Some(6), Decade),
            PhotoDate {
                year: None,
                month: Some(6),
                precision: Exact
            }
        );

        assert_eq!(date(Some(1978), Some(6), Exact).note(), None);
        assert_eq!(
            date(Some(1975), None, Circa).note().as_deref(),
            Some("circa 1975")
        );
        assert_eq!(
            date(Some(1975), None, Decade).note().as_deref(),
            Some("1970s")
        );
        assert_eq!(date(None, None, Exact).note(), None);
    }

    #[test]
    fn precision_round_trips_through_text() {
        for p in [Precision::Exact, Precision::Circa, Precision::Decade] {
            assert_eq!(Precision::parse(p.as_str()), p);
        }
        assert_eq!(Precision::parse("something else"), Precision::Exact);
        assert_eq!(Precision::parse(""), Precision::Exact);
    }
}
