//! Release versions: `X.Y.Z` with an optional `-pre` part, ordered by the
//! semantic versioning rules.

use std::cmp::Ordering;
use std::fmt;

/// A parsed release version. Its text form holds only ASCII digits,
/// letters, `.` and `-`, so it is safe inside a URL path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<Ident>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Ident {
    Numeric(u64),
    Alpha(String),
}

impl Ord for Ident {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Alpha(a), Self::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Ident {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Version {
    /// Parse `X.Y.Z` or `X.Y.Z-pre`; `None` for anything else, a leading
    /// `v` included.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut numbers = core.split('.').map(number);
        let (Some(Some(major)), Some(Some(minor)), Some(Some(patch)), None) = (
            numbers.next(),
            numbers.next(),
            numbers.next(),
            numbers.next(),
        ) else {
            return None;
        };
        let pre = match pre {
            None => Vec::new(),
            Some(pre) => pre
                .split('.')
                .map(|part| {
                    if part.is_empty()
                        || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    {
                        None
                    } else if part.bytes().all(|b| b.is_ascii_digit()) {
                        number(part).map(Ident::Numeric)
                    } else {
                        Some(Ident::Alpha(part.to_owned()))
                    }
                })
                .collect::<Option<Vec<_>>>()?,
        };
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// Parse a release tag, `vX.Y.Z` or `vX.Y.Z-pre`.
    #[must_use]
    pub fn from_tag(tag: &str) -> Option<Self> {
        tag.strip_prefix('v').and_then(Self::parse)
    }

    /// The release tag, `v` and the version.
    #[must_use]
    pub fn tag(&self) -> String {
        format!("v{self}")
    }
}

/// Digits only, no sign and no leading zero, as the tag check in the release
/// workflows accepts them.
fn number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if text.len() > 1 && text.starts_with('0') {
        return None;
    }
    text.parse().ok()
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        for (index, ident) in self.pre.iter().enumerate() {
            f.write_str(if index == 0 { "-" } else { "." })?;
            match ident {
                Ident::Numeric(value) => write!(f, "{value}")?,
                Ident::Alpha(value) => f.write_str(value)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Version;

    fn v(text: &str) -> Version {
        Version::parse(text).expect(text)
    }

    #[test]
    fn versions_order_by_semver_and_not_by_text() {
        assert!(v("0.1.10") > v("0.1.9"));
        assert!(v("0.2.0") > v("0.1.99"));
        assert!(v("1.0.0") > v("1.0.0-rc.1"));
        assert!(v("1.0.0-rc.2") > v("1.0.0-rc.1"));
        assert!(v("1.0.0-rc.10") > v("1.0.0-rc.9"));
        assert!(v("1.0.0-beta") > v("1.0.0-alpha.1"));
        assert!(v("1.0.0-alpha.1") > v("1.0.0-alpha"));
        assert_eq!(v("0.1.4").cmp(&v("0.1.4")), std::cmp::Ordering::Equal);
    }

    #[test]
    fn only_plain_tags_parse_so_a_tag_is_safe_in_a_url() {
        assert_eq!(
            Version::from_tag("v0.1.4").map(|v| v.tag()),
            Some("v0.1.4".to_owned())
        );
        assert_eq!(
            Version::from_tag("v1.2.3-rc.1").map(|v| v.to_string()),
            Some("1.2.3-rc.1".to_owned())
        );
        for bad in [
            "0.1.4",
            "v0.1",
            "v0.1.4.5",
            "v01.1.4",
            "v0.1.4-",
            "v0.1.4-rc..1",
            "v0.1.4/../../x",
            "v0.1.4-a/b",
            "v0.1.4?x=1",
            "v0.1.4%2F",
            "v+1.0.0",
            "v0.1.4 ",
        ] {
            assert!(Version::from_tag(bad).is_none(), "{bad} must not parse");
        }
    }
}
