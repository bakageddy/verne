//! Regular expressions for the queries: row filters (a match anywhere in the text, as a filter
//! row matches) and skip patterns and exclude lists (the whole text, as Java's
//! `Matcher.matches`, which Eclipse MAT uses for both). `regex-lite`'s syntax, which is Java's
//! for the patterns these take (classes, packages, alternatives).

use crate::objects::QueryError;

/// A compiled regular expression.
#[derive(Debug, Clone)]
pub struct Pattern {
    re: regex_lite::Regex,
    source: String,
    whole: bool,
}

impl Pattern {
    /// Matches when the pattern occurs anywhere in the text.
    pub fn find(source: &str) -> Result<Self, QueryError> {
        Self::compile(source, source, false)
    }

    /// Matches when the pattern matches the whole text.
    pub fn whole(source: &str) -> Result<Self, QueryError> {
        Self::compile(source, &format!("^(?:{source})$"), true)
    }

    fn compile(source: &str, re: &str, whole: bool) -> Result<Self, QueryError> {
        let re = regex_lite::Regex::new(re).map_err(|e| QueryError::BadPattern {
            pattern: source.to_owned(),
            reason: e.to_string(),
        })?;
        Ok(Self {
            re,
            source: source.to_owned(),
            whole,
        })
    }

    /// The text the pattern stands for when it has no special characters, and whether it
    /// must be the whole text: such a pattern can be searched for without the regular
    /// expression.
    pub fn literal(&self) -> Option<(&str, bool)> {
        let special = |c: char| "\\.+*?()|[]{}^$#&-~".contains(c);
        (!self.source.chars().any(special)).then_some((self.source.as_str(), self.whole))
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.re.is_match(text)
    }

    /// The pattern as given.
    pub fn as_str(&self) -> &str {
        &self.source
    }
}

/// Eclipse MAT's default skip pattern (immediate dominators, big drops, the leak report):
/// JDK and JVM classes.
pub const JDK_CLASSES: &str = r"java\..*|javax\..*|com\.sun\..*|sun\..*|jdk\..*";

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{JDK_CLASSES, Pattern};

    #[test]
    fn find_and_whole_matches() {
        let f = Pattern::find("Map").unwrap();
        assert!(f.is_match("java.util.HashMap$Node"));
        let w = Pattern::whole("Map").unwrap();
        assert!(!w.is_match("java.util.HashMap"));
        let jdk = Pattern::whole(JDK_CLASSES).unwrap();
        assert!(jdk.is_match("java.lang.String"));
        assert!(jdk.is_match("jdk.internal.misc.Unsafe"));
        assert!(!jdk.is_match("javafx.scene.Node"));
        assert!(!jdk.is_match("com.example.java.Thing"));
        assert!(Pattern::find("(").is_err());
        assert_eq!(jdk.as_str(), JDK_CLASSES);
        assert_eq!(jdk.literal(), None);
        assert_eq!(f.literal(), Some(("Map", false)));
        assert_eq!(w.literal(), Some(("Map", true)));
        assert_eq!(Pattern::find("a.b").unwrap().literal(), None);
    }
}
