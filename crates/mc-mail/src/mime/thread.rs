//! RFC 5322 reply structure (`References` / `In-Reply-To`) helpers.
//!
//! Thread *assembly* belongs to the consumer (`mc-pipeline` / the M2 thread
//! lane); this module only normalises the three fields and answers "which
//! message does this one reply to". Message ids are kept without their angle
//! brackets because that is the form a stored `thread_id` and a map key use.

/// A message's reply structure, with angle brackets already stripped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadRefs {
    /// This message's own `Message-ID`.
    pub message_id: Option<String>,
    /// `In-Reply-To` ids, in header order (normally exactly one).
    pub in_reply_to: Vec<String>,
    /// `References` ids, oldest ancestor first (RFC 5322 field order).
    pub references: Vec<String>,
}

impl ThreadRefs {
    /// Build the refs from already-decoded header strings.
    ///
    /// `in_reply_to` and `references` are raw field values; a field may hold
    /// several ids separated by whitespace.
    #[must_use]
    pub fn from_headers(
        message_id: Option<&str>,
        in_reply_to: Option<&str>,
        references: Option<&str>,
    ) -> Self {
        Self {
            message_id: message_id.and_then(normalize_message_id),
            in_reply_to: in_reply_to.map(parse_reference_list).unwrap_or_default(),
            references: references.map(parse_reference_list).unwrap_or_default(),
        }
    }

    /// Whether this message replies to anything at all.
    #[must_use]
    pub fn is_reply(&self) -> bool {
        !self.in_reply_to.is_empty() || !self.references.is_empty()
    }

    /// The v1.1 thread hint: `In-Reply-To` first, then the first `References`
    /// id (the oldest ancestor). Kept for behaviour parity with
    /// `packages/core/src/mail/message.ts`.
    #[must_use]
    pub fn thread_hint(&self) -> Option<&str> {
        self.in_reply_to
            .first()
            .or_else(|| self.references.first())
            .map(String::as_str)
    }

    /// The nearest ancestor: `In-Reply-To` first, then the *last* `References`
    /// id. This is the id a thread assembler links the message to.
    #[must_use]
    pub fn parent_id(&self) -> Option<&str> {
        self.in_reply_to
            .first()
            .or_else(|| self.references.last())
            .map(String::as_str)
    }

    /// Every id this message points at, nearest first.
    pub fn ancestors(&self) -> impl Iterator<Item = &str> {
        self.in_reply_to
            .iter()
            .chain(self.references.iter())
            .map(String::as_str)
    }

    /// Whether this message is a reply to (or a descendant of) `candidate`.
    ///
    /// A message never links to itself, even when a broken sender put its own
    /// id in `References`.
    #[must_use]
    pub fn links_to(&self, candidate: &str) -> bool {
        let Some(candidate) = normalize_message_id(candidate) else {
            return false;
        };
        if self.message_id.as_deref() == Some(candidate.as_str()) {
            return false;
        }
        self.ancestors().any(|id| id == candidate)
    }
}

/// Normalise one message id: trim, strip one pair of angle brackets, reject an
/// empty or whitespace-bearing result.
#[must_use]
pub fn normalize_message_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty() || inner.chars().any(char::is_whitespace) {
        return None;
    }
    Some(inner.to_owned())
}

/// Split a `References` / `In-Reply-To` field value into normalised ids.
#[must_use]
pub fn parse_reference_list(raw: &str) -> Vec<String> {
    raw.split_whitespace()
        .filter_map(normalize_message_id)
        .collect()
}

/// The stable fallback id used when a sender omitted `Message-ID`.
///
/// Local to the account and the server-side uid, so re-syncing the same message
/// keeps the same de-duplication key (v1.1 parity).
#[must_use]
pub fn stable_message_id(account_id: &str, uid: &str) -> String {
    format!("<{account_id}.{uid}@mailcollect.local>")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_normalised_without_brackets() {
        assert_eq!(normalize_message_id("<a@b>").as_deref(), Some("a@b"));
        assert_eq!(normalize_message_id("  <a@b>  ").as_deref(), Some("a@b"));
        assert_eq!(normalize_message_id("a@b").as_deref(), Some("a@b"));
        assert_eq!(normalize_message_id("<>"), None);
        assert_eq!(normalize_message_id("   "), None);
        assert_eq!(
            normalize_message_id("<a b>"),
            None,
            "id may not hold a space"
        );
    }

    #[test]
    fn reference_lists_split_and_drop_noise() {
        assert_eq!(
            parse_reference_list("<a@x> <b@x>\r\n\t<c@x>"),
            vec!["a@x", "b@x", "c@x"]
        );
        assert!(parse_reference_list("   ").is_empty());
    }

    #[test]
    fn hint_prefers_in_reply_to_then_first_reference() {
        let refs = ThreadRefs::from_headers(
            Some("<me@x>"),
            Some("<parent@x>"),
            Some("<root@x> <parent@x>"),
        );
        assert_eq!(refs.thread_hint(), Some("parent@x"));
        assert_eq!(refs.parent_id(), Some("parent@x"));
        assert!(refs.is_reply());

        let only_references =
            ThreadRefs::from_headers(Some("<me@x>"), None, Some("<root@x> <mid@x>"));
        assert_eq!(only_references.thread_hint(), Some("root@x"));
        assert_eq!(
            only_references.parent_id(),
            Some("mid@x"),
            "the nearest ancestor is the last reference"
        );

        let first = ThreadRefs::default();
        assert_eq!(first.thread_hint(), None);
        assert!(!first.is_reply());
    }

    #[test]
    fn links_to_never_matches_the_message_itself() {
        let refs = ThreadRefs::from_headers(Some("<me@x>"), None, Some("<root@x> <me@x>"));
        assert!(refs.links_to("<root@x>"));
        assert!(!refs.links_to("me@x"), "a message cannot be its own parent");
        assert!(!refs.links_to("other@x"));
        assert!(!refs.links_to(""));
    }

    #[test]
    fn stable_fallback_id_is_account_scoped() {
        assert_eq!(
            stable_message_id("acc-1", "42"),
            "<acc-1.42@mailcollect.local>"
        );
    }
}
