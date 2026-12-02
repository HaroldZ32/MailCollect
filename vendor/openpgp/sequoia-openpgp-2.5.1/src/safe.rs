//! Safely displays various data types from untrusted sources.

use std::borrow::Cow;
use std::fmt;

/// Safely displays values.
///
/// This type MUST be used to display attacker controlled strings,
/// such as:
///
///  - user IDs
///  - literal data's file name
///  - regular expressions
///  - notation data, both name and value
///  - preferred key server
///  - policy URI
///  - signer's user ID
///  - reason for revocation
pub struct Safe<'a>(Cow<'a, str>);

impl<'a> Safe<'a> {
    fn maybe_escape(&'a self, always_quote: bool) -> Option<String> {
        // XXX: Better detect dodgy strings and better sanitize them.
        // I bet there is a crate for that.  For now, this is better
        // than the status quo, and it encodes intent.
        if always_quote || self.0.chars().any(char::is_control) {
            Some(format!("{:?}", self.0))
        } else {
            None
        }
    }

    /// Escapes the string, if necessary.
    ///
    /// If escaping is necessary or `always_quote` is `true`, then the
    /// string is put in quotes.
    fn escape(&'a self, always_quote: bool) -> Cow<'a, str> {
        if let Some(s) = self.maybe_escape(always_quote) {
            Cow::Owned(s)
        } else {
            Cow::Borrowed(self.0.as_ref())
        }
    }

    fn into_escape(self, always_quote: bool) -> Cow<'a, str> {
        if let Some(s) = self.maybe_escape(always_quote) {
            Cow::Owned(s)
        } else {
            self.0
        }
    }

    /// Returns what would be formatted using "{}", but avoids a heap
    /// allocation, if possible.
    pub(crate) fn display(&'a self) -> Cow<'a, str> {
        self.escape(false)
    }

    /// Like `display`, but takes ownership of the `Safe`.
    pub(crate) fn into_display(self) -> Cow<'a, str> {
        self.into_escape(false)
    }

    /// Returns what would be formatted using "{:?}", but avoids a
    /// heap allocation, if possible.
    ///
    /// Note: this is just "{}", but unconditionally in quotes.
    pub(crate) fn debug(&'a self) -> String {
        // escape(true) always returns an owned string.
        self.escape(true).into_owned()
    }
}

impl fmt::Display for Safe<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.display())
    }
}

impl fmt::Debug for Safe<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.debug())
    }
}

impl<'a> From<&'a str> for Safe<'a> {
    fn from(s: &'a str) -> Self {
        Self(Cow::Borrowed(s))
    }
}

impl<'a> From<String> for Safe<'a> {
    fn from(s: String) -> Self {
        Self(Cow::Owned(s))
    }
}

impl<'a> From<Cow<'a, str>> for Safe<'a> {
    fn from(s: Cow<'a, str>) -> Self {
        match s {
            Cow::Borrowed(s) => Safe::from(s),
            Cow::Owned(s) => Safe::from(s),
        }
    }
}

impl<'a> From<&'a String> for Safe<'a> {
    fn from(s: &'a String) -> Self {
        Self(Cow::Borrowed(&s[..]))
    }
}

impl<'a> From<&'a [u8]> for Safe<'a> {
    fn from(s: &'a [u8]) -> Self {
        Self(String::from_utf8_lossy(s))
    }
}

impl<'a> From<Vec<u8>> for Safe<'a> {
    fn from(s: Vec<u8>) -> Self {
        // XXX: Switch to this when our MSRV is 1.99 or later.
        //Self(Cow::Owned(String::from_utf8_lossy_owned(s)))
        Self(Cow::Owned(String::from_utf8_lossy(&s[..]).into_owned()))
    }
}

impl<'a> From<Cow<'a, [u8]>> for Safe<'a> {
    fn from(s: Cow<'a, [u8]>) -> Self {
        match s {
            Cow::Borrowed(s) => Safe::from(s),
            Cow::Owned(s) => Safe::from(s),
        }
    }
}

impl<'a> From<&'a Vec<u8>> for Safe<'a> {
    fn from(s: &'a Vec<u8>) -> Self {
        Self::from(&s[..])
    }
}

#[cfg(test)]
mod test {
    use super::*;

    quickcheck! {
        fn no_double_quoting(s: [char; 4]) -> bool {
            let s: String = s.iter().collect();
            let s2 = format!("{}", Safe::from(&s));
            // Safely encoding a string a second time should be
            // idempotent.
            let s3 = format!("{}", Safe::from(&s2));

            s2 == s3
        }
    }

    #[test]
    fn escape_dangerous_characters() {
        assert_eq!(format!("{}", Safe::from("a")), "a");
        assert_eq!(format!("{}", Safe::from("")), "");

        // New line.
        assert_eq!(format!("{}", Safe::from("a\nb")), "\"a\\nb\"");

        // Null.
        assert_eq!(format!("{}", Safe::from("\x00")), "\"\\0\"");

        // \x00 = null, \x07 = bell, \x08 = backspace, \x0d = carriage
        // return, \x1b = ESC (ANSI escape prefix for terminal
        // manipulation).
        assert_eq!(format!("{}", Safe::from("\x00\x07\x08\x0d\x1b")),
                   "\"\\0\\u{7}\\u{8}\\r\\u{1b}\"");
    }

    // Debug is like display, but unconditionally adds double quotes.
    #[test]
    fn debug_escape_dangerous_characters() {
        assert_eq!(format!("{:?}", Safe::from("a")), "\"a\"");
        assert_eq!(format!("{:?}", Safe::from("")), "\"\"");

        // New line.
        assert_eq!(format!("{:?}", Safe::from("a\nb")), "\"a\\nb\"");

        // Null.
        assert_eq!(format!("{:?}", Safe::from("\x00")), "\"\\0\"");

        // Quote.
        // " => "\""
        assert_eq!(format!("{:?}", Safe::from("\"")), "\"\\\"\"");
        // a"b => "a\"b"
        assert_eq!(format!("{:?}", Safe::from("a\"b")), "\"a\\\"b\"");

        // \x00 = null, \x07 = bell, \x08 = backspace, \x0d = carriage
        // return, \x1b = ESC (ANSI escape prefix for terminal
        // manipulation).
        assert_eq!(format!("{:?}", Safe::from("\x00\x07\x08\x0d\x1b")),
                   "\"\\0\\u{7}\\u{8}\\r\\u{1b}\"");
    }
}
