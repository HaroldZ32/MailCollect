//! Opaque keyset cursors for the frozen `(sentAt DESC, id DESC)` page order.
//!
//! `GET /api/messages` (§1.5 / §5.2 of `docs/rust/API_CONTRACT.md`) pages by
//! keyset, never by offset: the cursor carries the last item's `(sentAt, id)`
//! pair and the next page asks for rows strictly after it. A concurrent insert
//! therefore lands at the head of the list and can never duplicate or skip a
//! row on a later page.
//!
//! The wire form is `base64url("<sentAt>|<id>")` — the same shape as the v1.1
//! reference (`packages/core/src/store/cursor.ts`). Clients treat the cursor as
//! opaque and MUST echo it unchanged, so the encoding may change here without a
//! contract change. A malformed, truncated or non-base64 value decodes to
//! `None`, which every caller treats as "first page": an invalid cursor is
//! never an HTTP error (§1.5).
//!
//! The message repository keeps its own codec for now (its module documentation
//! says so); this module is the shared implementation that both listings can
//! converge on without changing the wire.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// Default page size of the message list and of local search (`§5.2`).
pub const DEFAULT_PAGE_LIMIT: u32 = 50;

/// Hard cap of the message list and of local search; larger requests are
/// clamped, never rejected (`§1.5`).
pub const MAX_PAGE_LIMIT: u32 = 200;

/// Longest cursor accepted before decoding; anything larger is malformed.
const MAX_CURSOR_LEN: usize = 4096;

/// The `(sentAt, id)` position of the last row on a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keyset {
    /// Send stamp of the last row (the frozen primary sort key).
    pub sent_at: String,
    /// Local id of the last row (the tie-breaker inside one second).
    pub id: String,
}

/// Encodes a keyset cursor. The result is opaque to clients.
///
/// An empty `sent_at` or `id` still encodes, but [`decode`] rejects it; the
/// caller must pass the values of a real row.
#[must_use]
pub fn encode(sent_at: &str, id: &str) -> String {
    URL_SAFE_NO_PAD.encode(format!("{sent_at}|{id}"))
}

/// Decodes a cursor. `None` means "treat this request as the first page".
///
/// A cursor is rejected when it is empty, longer than 4096 bytes, not valid
/// base64url, not UTF-8, carries no `|` separator, or has an empty side.
/// Those are all client errors the contract says to ignore, never a 500.
#[must_use]
pub fn decode(cursor: &str) -> Option<Keyset> {
    if cursor.is_empty() || cursor.len() > MAX_CURSOR_LEN {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(cursor).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (sent_at, id) = text.split_once('|')?;
    if sent_at.is_empty() || id.is_empty() {
        return None;
    }
    Some(Keyset {
        sent_at: sent_at.to_owned(),
        id: id.to_owned(),
    })
}

/// Resolves a requested page size: absent or `0` uses [`DEFAULT_PAGE_LIMIT`],
/// a positive value is clamped to [`MAX_PAGE_LIMIT`] (`§1.5`).
#[must_use]
pub fn page_limit(requested: Option<u32>) -> u32 {
    match requested {
        Some(limit) if limit > 0 => limit.min(MAX_PAGE_LIMIT),
        _ => DEFAULT_PAGE_LIMIT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trips() {
        let encoded = encode(
            "2026-11-12T02:17:31.551Z",
            "8f0c2a9e-1d4b-4c7a-9e2f-5b6d7c8e9f01",
        );
        let decoded = decode(&encoded).expect("decodes");
        assert_eq!(decoded.sent_at, "2026-11-12T02:17:31.551Z");
        assert_eq!(decoded.id, "8f0c2a9e-1d4b-4c7a-9e2f-5b6d7c8e9f01");
        assert_eq!(encode(&decoded.sent_at, &decoded.id), encoded);
    }

    #[test]
    fn malformed_cursors_decode_to_none() {
        assert_eq!(decode(""), None);
        assert_eq!(decode("not base64 !!"), None);
        assert_eq!(decode("bm8tc2VwYXJhdG9y"), None, "no separator");
        assert_eq!(decode(&URL_SAFE_NO_PAD.encode("|id")), None, "empty stamp");
        assert_eq!(decode(&URL_SAFE_NO_PAD.encode("stamp|")), None, "empty id");
        assert_eq!(decode(&"A".repeat(MAX_CURSOR_LEN + 1)), None, "overlong");
    }

    #[test]
    fn an_id_containing_a_separator_keeps_its_tail() {
        let decoded = decode(&encode("stamp", "id|tail")).expect("decodes");
        assert_eq!(decoded.id, "id|tail");
    }

    #[test]
    fn page_limit_defaults_and_clamps() {
        assert_eq!(page_limit(None), DEFAULT_PAGE_LIMIT);
        assert_eq!(page_limit(Some(0)), DEFAULT_PAGE_LIMIT);
        assert_eq!(page_limit(Some(1)), 1);
        assert_eq!(page_limit(Some(MAX_PAGE_LIMIT)), MAX_PAGE_LIMIT);
        assert_eq!(page_limit(Some(MAX_PAGE_LIMIT + 1)), MAX_PAGE_LIMIT);
    }
}
