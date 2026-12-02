//! Text normalization and address parsing for rule matching (AC-M1-12).
//!
//! Mail text arrives in whatever form its sender used: fullwidth Latin from a
//! CJK input method, compatibility ideographs, `NO-BREAK SPACE`, decomposed
//! accents and either case. Rule comparison must see one form, so every string
//! operator goes through [`normalize_text`], and every address through
//! [`normalize_address`].
//!
//! The frozen rule is "NFKC + ASCII case-insensitive + email lowercase + CJK
//! substring":
//!
//! * [`nfkc`] applies the NFKC compatibility fold for the blocks that occur in
//!   mail text and then composes the canonical sequences it carries tables for
//!   (ASCII base + combining mark, and Hangul jamo). The covered blocks are
//!   fullwidth/halfwidth ASCII and symbol forms (`U+FF00..=U+FFEF`),
//!   compatibility spaces (`U+00A0`, `U+1680`, `U+2000..=U+200A`, `U+202F`,
//!   `U+205F`, `U+3000`), ligatures, letterlike symbols, super/subscripts,
//!   Roman numerals, enclosed alphanumerics (`U+2460..=U+24EA`) and halfwidth
//!   katakana punctuation. Characters outside those blocks pass through
//!   unchanged, and both sides of a comparison go through this module, so the
//!   folded form stays consistent even where it is not the strict NFKC form.
//! * [`fold_case`] lowers each character with the Unicode simple mapping plus
//!   the full-fold cases that matter for mail: `ß`/`ẞ` -> `ss`, final sigma ->
//!   `σ`, dotted capital `İ` -> `i` + combining dot.
//! * [`collapse_whitespace`] turns every run of whitespace (spaces, tabs,
//!   newlines and the compatibility spaces above) into one space and trims.
//! * [`matches_whole_word`] gives the `wholeWord` operator its split behaviour:
//!   ASCII needs token boundaries (`Li` does not match `Lion`), non-ASCII (CJK)
//!   matches as a whitespace-insensitive substring (`张三` matches `张三丰`),
//!   because Chinese has no word boundaries.
//!
//! The compatibility/composition tables mirror `mc-store::normalize` (the
//! search lane's fold, AC-M1-11). They are duplicated rather than shared
//! because `mc-rules` never depends on the storage crate; both implementations
//! are generated from Unicode 16.0.0 (`unicodedata`), never hand-maintained.
//! Keeping the two folds identical is deliberate: a search hit and a rule match
//! must agree about what one piece of text is.

/// NFKC compatibility replacements outside the algorithmic ranges.
const COMPAT: &[(u32, &str)] = &[
    (0x00A8, " \u{308}"),
    (0x00AA, "a"),
    (0x00AF, " \u{304}"),
    (0x00B2, "2"),
    (0x00B3, "3"),
    (0x00B4, " \u{301}"),
    (0x00B5, "\u{3BC}"),
    (0x00B8, " \u{327}"),
    (0x00B9, "1"),
    (0x00BA, "o"),
    (0x00BC, "1\u{2044}4"),
    (0x00BD, "1\u{2044}2"),
    (0x00BE, "3\u{2044}4"),
    (0x017F, "s"),
    (0x2011, "\u{2010}"),
    (0x2017, " \u{333}"),
    (0x2024, "."),
    (0x2025, ".."),
    (0x2026, "..."),
    (0x2033, "\u{2032}\u{2032}"),
    (0x2034, "\u{2032}\u{2032}\u{2032}"),
    (0x2036, "\u{2035}\u{2035}"),
    (0x2037, "\u{2035}\u{2035}\u{2035}"),
    (0x203C, "!!"),
    (0x203E, " \u{305}"),
    (0x2047, "??"),
    (0x2048, "?!"),
    (0x2049, "!?"),
    (0x2057, "\u{2032}\u{2032}\u{2032}\u{2032}"),
    (0x2070, "0"),
    (0x2071, "i"),
    (0x2074, "4"),
    (0x2075, "5"),
    (0x2076, "6"),
    (0x2077, "7"),
    (0x2078, "8"),
    (0x2079, "9"),
    (0x207A, "+"),
    (0x207B, "\u{2212}"),
    (0x207C, "="),
    (0x207D, "("),
    (0x207E, ")"),
    (0x207F, "n"),
    (0x2080, "0"),
    (0x2081, "1"),
    (0x2082, "2"),
    (0x2083, "3"),
    (0x2084, "4"),
    (0x2085, "5"),
    (0x2086, "6"),
    (0x2087, "7"),
    (0x2088, "8"),
    (0x2089, "9"),
    (0x208A, "+"),
    (0x208B, "\u{2212}"),
    (0x208C, "="),
    (0x208D, "("),
    (0x208E, ")"),
    (0x2090, "a"),
    (0x2091, "e"),
    (0x2092, "o"),
    (0x2093, "x"),
    (0x2094, "\u{259}"),
    (0x2095, "h"),
    (0x2096, "k"),
    (0x2097, "l"),
    (0x2098, "m"),
    (0x2099, "n"),
    (0x209A, "p"),
    (0x209B, "s"),
    (0x209C, "t"),
    (0x2103, "\u{B0}C"),
    (0x2109, "\u{B0}F"),
    (0x2116, "No"),
    (0x2120, "SM"),
    (0x2121, "TEL"),
    (0x2122, "TM"),
    (0x2126, "\u{3A9}"),
    (0x212A, "K"),
    (0x212B, "\u{C5}"),
    (0x213B, "FAX"),
    (0x2160, "I"),
    (0x2161, "II"),
    (0x2162, "III"),
    (0x2163, "IV"),
    (0x2164, "V"),
    (0x2165, "VI"),
    (0x2166, "VII"),
    (0x2167, "VIII"),
    (0x2168, "IX"),
    (0x2169, "X"),
    (0x216A, "XI"),
    (0x216B, "XII"),
    (0x216C, "L"),
    (0x216D, "C"),
    (0x216E, "D"),
    (0x216F, "M"),
    (0x2170, "i"),
    (0x2171, "ii"),
    (0x2172, "iii"),
    (0x2173, "iv"),
    (0x2174, "v"),
    (0x2175, "vi"),
    (0x2176, "vii"),
    (0x2177, "viii"),
    (0x2178, "ix"),
    (0x2179, "x"),
    (0x217A, "xi"),
    (0x217B, "xii"),
    (0x217C, "l"),
    (0x217D, "c"),
    (0x217E, "d"),
    (0x217F, "m"),
    (0xFB00, "ff"),
    (0xFB01, "fi"),
    (0xFB02, "fl"),
    (0xFB03, "ffi"),
    (0xFB04, "ffl"),
    (0xFB05, "st"),
    (0xFB06, "st"),
    (0xFF61, "\u{3002}"),
    (0xFF62, "\u{300C}"),
    (0xFF63, "\u{300D}"),
    (0xFF64, "\u{3001}"),
    (0xFF65, "\u{30FB}"),
    (0xFFE0, "\u{A2}"),
    (0xFFE1, "\u{A3}"),
    (0xFFE2, "\u{AC}"),
    (0xFFE3, " \u{304}"),
    (0xFFE4, "\u{A6}"),
    (0xFFE5, "\u{A5}"),
    (0xFFE6, "\u{20A9}"),
];

/// Canonical compositions this module can undo: `(base, mark) -> composed`.
const COMPOSE: &[(u32, u32, u32)] = &[
    (0x0041, 0x0300, 0x00C0),
    (0x0041, 0x0301, 0x00C1),
    (0x0041, 0x0302, 0x00C2),
    (0x0041, 0x0303, 0x00C3),
    (0x0041, 0x0304, 0x0100),
    (0x0041, 0x0306, 0x0102),
    (0x0041, 0x0307, 0x0226),
    (0x0041, 0x0308, 0x00C4),
    (0x0041, 0x030A, 0x00C5),
    (0x0041, 0x030C, 0x01CD),
    (0x0041, 0x030F, 0x0200),
    (0x0041, 0x0311, 0x0202),
    (0x0041, 0x0328, 0x0104),
    (0x0042, 0x0307, 0x1E02),
    (0x0043, 0x0301, 0x0106),
    (0x0043, 0x0302, 0x0108),
    (0x0043, 0x0307, 0x010A),
    (0x0043, 0x030C, 0x010C),
    (0x0043, 0x0327, 0x00C7),
    (0x0044, 0x0307, 0x1E0A),
    (0x0044, 0x030C, 0x010E),
    (0x0044, 0x0327, 0x1E10),
    (0x0045, 0x0300, 0x00C8),
    (0x0045, 0x0301, 0x00C9),
    (0x0045, 0x0302, 0x00CA),
    (0x0045, 0x0303, 0x1EBC),
    (0x0045, 0x0304, 0x0112),
    (0x0045, 0x0306, 0x0114),
    (0x0045, 0x0307, 0x0116),
    (0x0045, 0x0308, 0x00CB),
    (0x0045, 0x030C, 0x011A),
    (0x0045, 0x030F, 0x0204),
    (0x0045, 0x0311, 0x0206),
    (0x0045, 0x0327, 0x0228),
    (0x0045, 0x0328, 0x0118),
    (0x0046, 0x0307, 0x1E1E),
    (0x0047, 0x0301, 0x01F4),
    (0x0047, 0x0302, 0x011C),
    (0x0047, 0x0304, 0x1E20),
    (0x0047, 0x0306, 0x011E),
    (0x0047, 0x0307, 0x0120),
    (0x0047, 0x030C, 0x01E6),
    (0x0047, 0x0327, 0x0122),
    (0x0048, 0x0302, 0x0124),
    (0x0048, 0x0307, 0x1E22),
    (0x0048, 0x0308, 0x1E26),
    (0x0048, 0x030C, 0x021E),
    (0x0048, 0x0327, 0x1E28),
    (0x0049, 0x0300, 0x00CC),
    (0x0049, 0x0301, 0x00CD),
    (0x0049, 0x0302, 0x00CE),
    (0x0049, 0x0303, 0x0128),
    (0x0049, 0x0304, 0x012A),
    (0x0049, 0x0306, 0x012C),
    (0x0049, 0x0307, 0x0130),
    (0x0049, 0x0308, 0x00CF),
    (0x0049, 0x030C, 0x01CF),
    (0x0049, 0x030F, 0x0208),
    (0x0049, 0x0311, 0x020A),
    (0x0049, 0x0328, 0x012E),
    (0x004A, 0x0302, 0x0134),
    (0x004B, 0x0301, 0x1E30),
    (0x004B, 0x030C, 0x01E8),
    (0x004B, 0x0327, 0x0136),
    (0x004C, 0x0301, 0x0139),
    (0x004C, 0x030C, 0x013D),
    (0x004C, 0x0327, 0x013B),
    (0x004D, 0x0301, 0x1E3E),
    (0x004D, 0x0307, 0x1E40),
    (0x004E, 0x0300, 0x01F8),
    (0x004E, 0x0301, 0x0143),
    (0x004E, 0x0303, 0x00D1),
    (0x004E, 0x0307, 0x1E44),
    (0x004E, 0x030C, 0x0147),
    (0x004E, 0x0327, 0x0145),
    (0x004F, 0x0300, 0x00D2),
    (0x004F, 0x0301, 0x00D3),
    (0x004F, 0x0302, 0x00D4),
    (0x004F, 0x0303, 0x00D5),
    (0x004F, 0x0304, 0x014C),
    (0x004F, 0x0306, 0x014E),
    (0x004F, 0x0307, 0x022E),
    (0x004F, 0x0308, 0x00D6),
    (0x004F, 0x030B, 0x0150),
    (0x004F, 0x030C, 0x01D1),
    (0x004F, 0x030F, 0x020C),
    (0x004F, 0x0311, 0x020E),
    (0x004F, 0x031B, 0x01A0),
    (0x004F, 0x0328, 0x01EA),
    (0x0050, 0x0301, 0x1E54),
    (0x0050, 0x0307, 0x1E56),
    (0x0052, 0x0301, 0x0154),
    (0x0052, 0x0307, 0x1E58),
    (0x0052, 0x030C, 0x0158),
    (0x0052, 0x030F, 0x0210),
    (0x0052, 0x0311, 0x0212),
    (0x0052, 0x0327, 0x0156),
    (0x0053, 0x0301, 0x015A),
    (0x0053, 0x0302, 0x015C),
    (0x0053, 0x0307, 0x1E60),
    (0x0053, 0x030C, 0x0160),
    (0x0053, 0x0327, 0x015E),
    (0x0054, 0x0307, 0x1E6A),
    (0x0054, 0x030C, 0x0164),
    (0x0054, 0x0327, 0x0162),
    (0x0055, 0x0300, 0x00D9),
    (0x0055, 0x0301, 0x00DA),
    (0x0055, 0x0302, 0x00DB),
    (0x0055, 0x0303, 0x0168),
    (0x0055, 0x0304, 0x016A),
    (0x0055, 0x0306, 0x016C),
    (0x0055, 0x0308, 0x00DC),
    (0x0055, 0x030A, 0x016E),
    (0x0055, 0x030B, 0x0170),
    (0x0055, 0x030C, 0x01D3),
    (0x0055, 0x030F, 0x0214),
    (0x0055, 0x0311, 0x0216),
    (0x0055, 0x031B, 0x01AF),
    (0x0055, 0x0328, 0x0172),
    (0x0056, 0x0303, 0x1E7C),
    (0x0057, 0x0300, 0x1E80),
    (0x0057, 0x0301, 0x1E82),
    (0x0057, 0x0302, 0x0174),
    (0x0057, 0x0307, 0x1E86),
    (0x0057, 0x0308, 0x1E84),
    (0x0058, 0x0307, 0x1E8A),
    (0x0058, 0x0308, 0x1E8C),
    (0x0059, 0x0300, 0x1EF2),
    (0x0059, 0x0301, 0x00DD),
    (0x0059, 0x0302, 0x0176),
    (0x0059, 0x0303, 0x1EF8),
    (0x0059, 0x0304, 0x0232),
    (0x0059, 0x0307, 0x1E8E),
    (0x0059, 0x0308, 0x0178),
    (0x005A, 0x0301, 0x0179),
    (0x005A, 0x0302, 0x1E90),
    (0x005A, 0x0307, 0x017B),
    (0x005A, 0x030C, 0x017D),
    (0x0061, 0x0300, 0x00E0),
    (0x0061, 0x0301, 0x00E1),
    (0x0061, 0x0302, 0x00E2),
    (0x0061, 0x0303, 0x00E3),
    (0x0061, 0x0304, 0x0101),
    (0x0061, 0x0306, 0x0103),
    (0x0061, 0x0307, 0x0227),
    (0x0061, 0x0308, 0x00E4),
    (0x0061, 0x030A, 0x00E5),
    (0x0061, 0x030C, 0x01CE),
    (0x0061, 0x030F, 0x0201),
    (0x0061, 0x0311, 0x0203),
    (0x0061, 0x0328, 0x0105),
    (0x0062, 0x0307, 0x1E03),
    (0x0063, 0x0301, 0x0107),
    (0x0063, 0x0302, 0x0109),
    (0x0063, 0x0307, 0x010B),
    (0x0063, 0x030C, 0x010D),
    (0x0063, 0x0327, 0x00E7),
    (0x0064, 0x0307, 0x1E0B),
    (0x0064, 0x030C, 0x010F),
    (0x0064, 0x0327, 0x1E11),
    (0x0065, 0x0300, 0x00E8),
    (0x0065, 0x0301, 0x00E9),
    (0x0065, 0x0302, 0x00EA),
    (0x0065, 0x0303, 0x1EBD),
    (0x0065, 0x0304, 0x0113),
    (0x0065, 0x0306, 0x0115),
    (0x0065, 0x0307, 0x0117),
    (0x0065, 0x0308, 0x00EB),
    (0x0065, 0x030C, 0x011B),
    (0x0065, 0x030F, 0x0205),
    (0x0065, 0x0311, 0x0207),
    (0x0065, 0x0327, 0x0229),
    (0x0065, 0x0328, 0x0119),
    (0x0066, 0x0307, 0x1E1F),
    (0x0067, 0x0301, 0x01F5),
    (0x0067, 0x0302, 0x011D),
    (0x0067, 0x0304, 0x1E21),
    (0x0067, 0x0306, 0x011F),
    (0x0067, 0x0307, 0x0121),
    (0x0067, 0x030C, 0x01E7),
    (0x0067, 0x0327, 0x0123),
    (0x0068, 0x0302, 0x0125),
    (0x0068, 0x0307, 0x1E23),
    (0x0068, 0x0308, 0x1E27),
    (0x0068, 0x030C, 0x021F),
    (0x0068, 0x0327, 0x1E29),
    (0x0069, 0x0300, 0x00EC),
    (0x0069, 0x0301, 0x00ED),
    (0x0069, 0x0302, 0x00EE),
    (0x0069, 0x0303, 0x0129),
    (0x0069, 0x0304, 0x012B),
    (0x0069, 0x0306, 0x012D),
    (0x0069, 0x0308, 0x00EF),
    (0x0069, 0x030C, 0x01D0),
    (0x0069, 0x030F, 0x0209),
    (0x0069, 0x0311, 0x020B),
    (0x0069, 0x0328, 0x012F),
    (0x006A, 0x0302, 0x0135),
    (0x006A, 0x030C, 0x01F0),
    (0x006B, 0x0301, 0x1E31),
    (0x006B, 0x030C, 0x01E9),
    (0x006B, 0x0327, 0x0137),
    (0x006C, 0x0301, 0x013A),
    (0x006C, 0x030C, 0x013E),
    (0x006C, 0x0327, 0x013C),
    (0x006D, 0x0301, 0x1E3F),
    (0x006D, 0x0307, 0x1E41),
    (0x006E, 0x0300, 0x01F9),
    (0x006E, 0x0301, 0x0144),
    (0x006E, 0x0303, 0x00F1),
    (0x006E, 0x0307, 0x1E45),
    (0x006E, 0x030C, 0x0148),
    (0x006E, 0x0327, 0x0146),
    (0x006F, 0x0300, 0x00F2),
    (0x006F, 0x0301, 0x00F3),
    (0x006F, 0x0302, 0x00F4),
    (0x006F, 0x0303, 0x00F5),
    (0x006F, 0x0304, 0x014D),
    (0x006F, 0x0306, 0x014F),
    (0x006F, 0x0307, 0x022F),
    (0x006F, 0x0308, 0x00F6),
    (0x006F, 0x030B, 0x0151),
    (0x006F, 0x030C, 0x01D2),
    (0x006F, 0x030F, 0x020D),
    (0x006F, 0x0311, 0x020F),
    (0x006F, 0x031B, 0x01A1),
    (0x006F, 0x0328, 0x01EB),
    (0x0070, 0x0301, 0x1E55),
    (0x0070, 0x0307, 0x1E57),
    (0x0072, 0x0301, 0x0155),
    (0x0072, 0x0307, 0x1E59),
    (0x0072, 0x030C, 0x0159),
    (0x0072, 0x030F, 0x0211),
    (0x0072, 0x0311, 0x0213),
    (0x0072, 0x0327, 0x0157),
    (0x0073, 0x0301, 0x015B),
    (0x0073, 0x0302, 0x015D),
    (0x0073, 0x0307, 0x1E61),
    (0x0073, 0x030C, 0x0161),
    (0x0073, 0x0327, 0x015F),
    (0x0074, 0x0307, 0x1E6B),
    (0x0074, 0x0308, 0x1E97),
    (0x0074, 0x030C, 0x0165),
    (0x0074, 0x0327, 0x0163),
    (0x0075, 0x0300, 0x00F9),
    (0x0075, 0x0301, 0x00FA),
    (0x0075, 0x0302, 0x00FB),
    (0x0075, 0x0303, 0x0169),
    (0x0075, 0x0304, 0x016B),
    (0x0075, 0x0306, 0x016D),
    (0x0075, 0x0308, 0x00FC),
    (0x0075, 0x030A, 0x016F),
    (0x0075, 0x030B, 0x0171),
    (0x0075, 0x030C, 0x01D4),
    (0x0075, 0x030F, 0x0215),
    (0x0075, 0x0311, 0x0217),
    (0x0075, 0x031B, 0x01B0),
    (0x0075, 0x0328, 0x0173),
    (0x0076, 0x0303, 0x1E7D),
    (0x0077, 0x0300, 0x1E81),
    (0x0077, 0x0301, 0x1E83),
    (0x0077, 0x0302, 0x0175),
    (0x0077, 0x0307, 0x1E87),
    (0x0077, 0x0308, 0x1E85),
    (0x0077, 0x030A, 0x1E98),
    (0x0078, 0x0307, 0x1E8B),
    (0x0078, 0x0308, 0x1E8D),
    (0x0079, 0x0300, 0x1EF3),
    (0x0079, 0x0301, 0x00FD),
    (0x0079, 0x0302, 0x0177),
    (0x0079, 0x0303, 0x1EF9),
    (0x0079, 0x0304, 0x0233),
    (0x0079, 0x0307, 0x1E8F),
    (0x0079, 0x0308, 0x00FF),
    (0x0079, 0x030A, 0x1E99),
    (0x007A, 0x0301, 0x017A),
    (0x007A, 0x0302, 0x1E91),
    (0x007A, 0x0307, 0x017C),
    (0x007A, 0x030C, 0x017E),
];

/// The first Hangul leading-consonant jamo (`U+1100`).
const HANGUL_L_BASE: u32 = 0x1100;
/// Number of leading-consonant jamo.
const HANGUL_L_COUNT: u32 = 19;
/// The first Hangul vowel jamo (`U+1161`).
const HANGUL_V_BASE: u32 = 0x1161;
/// Number of vowel jamo.
const HANGUL_V_COUNT: u32 = 21;
/// The first Hangul trailing-consonant jamo (`U+11A8`); `U+11A7` means none.
const HANGUL_T_BASE: u32 = 0x11A7;
/// Number of trailing-consonant slots, including "none".
const HANGUL_T_COUNT: u32 = 28;
/// The first precomposed Hangul syllable (`U+AC00`).
const HANGUL_S_BASE: u32 = 0xAC00;

/// NFKC-folded text: compatibility forms replaced, canonical sequences
/// composed. The result is stable: folding an already folded string returns it
/// unchanged.
///
/// # Examples
///
/// ```
/// use mc_rules::normalize::nfkc;
///
/// assert_eq!(nfkc("ＦＵＬＬ　ｗｉｄｔｈ"), "FULL width");
/// assert_eq!(nfkc("e\u{0301}"), "é");
/// ```
#[must_use]
pub fn nfkc(input: &str) -> String {
    let mut folded = String::with_capacity(input.len());
    for character in input.chars() {
        push_compat(&mut folded, character);
    }
    compose(&folded)
}

/// Case-folded text: lowercase plus the full-fold special cases.
///
/// # Examples
///
/// ```
/// use mc_rules::normalize::fold_case;
///
/// assert_eq!(fold_case("HELLO"), "hello");
/// assert_eq!(fold_case("Straße"), "strasse");
/// ```
#[must_use]
pub fn fold_case(input: &str) -> String {
    let mut folded = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            'ß' | 'ẞ' => folded.push_str("ss"),
            'ς' => folded.push('σ'),
            'İ' => {
                folded.push('i');
                folded.push('\u{307}');
            }
            _ => folded.extend(character.to_lowercase()),
        }
    }
    folded
}

/// Collapses every run of whitespace to one space and trims both ends.
///
/// # Examples
///
/// ```
/// use mc_rules::normalize::collapse_whitespace;
///
/// assert_eq!(collapse_whitespace("  a \n\t b  "), "a b");
/// ```
#[must_use]
pub fn collapse_whitespace(input: &str) -> String {
    let mut collapsed = String::with_capacity(input.len());
    let mut pending_space = false;
    for character in input.chars() {
        if character.is_whitespace() {
            pending_space = !collapsed.is_empty();
            continue;
        }
        if pending_space {
            collapsed.push(' ');
            pending_space = false;
        }
        collapsed.push(character);
    }
    collapsed
}

/// The engine-wide comparison form: [`nfkc`], then [`fold_case`], then
/// [`collapse_whitespace`].
///
/// Every string operator compares through this one function, so `ＡＢＣ`
/// matches `abc`, `Cafe\u{301}` matches `Café`, `Straße` matches `STRASSE` and
/// runs of spaces/newlines compare as a single space.
///
/// # Examples
///
/// ```
/// use mc_rules::normalize::normalize_text;
///
/// assert_eq!(normalize_text("  ＣＡＦÉ \n Report "), "café report");
/// ```
#[must_use]
pub fn normalize_text(input: &str) -> String {
    collapse_whitespace(&fold_case(&nfkc(input)))
}

/// One parsed address: the canonical address, its display name and its domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAddress {
    /// Lowercased, NFKC-folded address (the whole input when it is not an
    /// address).
    pub address: String,
    /// Display name exactly as written (empty when there was no `<...>` part).
    pub display: String,
    /// Lowercased domain after the last `@`; empty when there is none.
    pub domain: String,
}

/// Parses `"张三 <A@B.com>"` into its address, display name and domain.
///
/// The first `<...>` pair wins; the display name is the text before it, and a
/// bare address has an empty display name. The address itself is NFKC-folded
/// and case-folded so `Ａ＠Ｂ．ＣＯＭ` and `a@b.com` agree.
///
/// # Examples
///
/// ```
/// use mc_rules::normalize::parse_address;
///
/// let parsed = parse_address("张三 <A@B.com>");
/// assert_eq!(parsed.address, "a@b.com");
/// assert_eq!(parsed.display, "张三");
/// assert_eq!(parsed.domain, "b.com");
/// ```
#[must_use]
pub fn parse_address(raw: &str) -> ParsedAddress {
    let trimmed = raw.trim();
    let angled = trimmed.find('<').and_then(|open| {
        trimmed[open + 1..].find('>').map(|close| {
            (
                trimmed[..open].trim(),
                trimmed[open + 1..open + 1 + close].trim(),
            )
        })
    });
    let (display, inner) = match angled {
        Some((display, inner)) => (display.to_owned(), inner),
        None => (String::new(), trimmed),
    };
    let address = fold_case(&nfkc(inner.trim()));
    let domain = address
        .rfind('@')
        .map(|at| address[at + 1..].to_owned())
        .unwrap_or_default();
    ParsedAddress {
        address,
        display,
        domain,
    }
}

/// The comparison form of an address: [`parse_address`]'s canonical address.
#[must_use]
pub fn normalize_address(raw: &str) -> String {
    parse_address(raw).address
}

/// Local-part markers that make a sender a no-reply bot (R4's original rule:
/// `/no-?reply|do-not-reply|notification|bounce/i`, lowercased, substring).
const NO_REPLY_MARKERS: &[&str] = &[
    "noreply",
    "no-reply",
    "do-not-reply",
    "notification",
    "bounce",
];

/// Whether the sender address is a no-reply bot (`from.isNoReply`).
///
/// Only the local part is inspected, never the domain, matching the frozen R4
/// semantics. An empty address is not a no-reply sender.
#[must_use]
pub fn is_no_reply_sender(from_email: &str) -> bool {
    let address = normalize_address(from_email);
    let local = address.split('@').next().unwrap_or(address.as_str());
    !local.is_empty() && NO_REPLY_MARKERS.iter().any(|marker| local.contains(marker))
}

/// Whether `needle` occurs in `haystack` as a whole word (`wholeWord`).
///
/// ASCII needles need token boundaries: `Li` matches `ask Li now` but not
/// `Lion`, and `_`/digits count as word characters. A needle containing any
/// non-ASCII character (CJK) is compared as a whitespace-insensitive substring
/// instead, because Chinese has no word boundaries: `张三` matches `张三丰`.
/// Both sides are normalized with [`normalize_text`] first; an empty needle
/// never matches.
///
/// # Examples
///
/// ```
/// use mc_rules::normalize::matches_whole_word;
///
/// assert!(matches_whole_word("ask Li now", "Li"));
/// assert!(!matches_whole_word("Lion", "Li"));
/// assert!(matches_whole_word("张三丰", "张三"));
/// ```
#[must_use]
pub fn matches_whole_word(haystack: &str, needle: &str) -> bool {
    let text = normalize_text(haystack);
    let word = normalize_text(needle);
    if word.is_empty() {
        return false;
    }
    if !word.is_ascii() {
        let stripped_text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let stripped_word: String = word.chars().filter(|c| !c.is_whitespace()).collect();
        return stripped_text.contains(&stripped_word);
    }
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(found) = text.get(from..).and_then(|tail| tail.find(&word)) {
        let start = from + found;
        let end = start + word.len();
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        // Advance one character past the failed start; `word` is ASCII, so the
        // next match can only begin at or after the next char boundary.
        from = start + text[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// The characters that count as part of an ASCII token for
/// [`matches_whole_word`] (the TS regex used `[a-z0-9_]`).
fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
}

/// Applies the compatibility mapping for one character.
fn push_compat(out: &mut String, character: char) {
    let code = u32::from(character);
    match code {
        // Fullwidth ASCII variants (U+FF01..=U+FF5E) are ASCII + 0xFEE0.
        0xFF01..=0xFF5E => push_code(out, code - 0xFEE0, character),
        // Compatibility spaces all fold to U+0020.
        0x00A0 | 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000 => out.push(' '),
        // Enclosed alphanumerics (NFKC: the enclosed form, not the symbol).
        0x2460..=0x2473 => push_number(out, code - 0x2460 + 1),
        0x2474..=0x2487 => {
            out.push('(');
            push_number(out, code - 0x2474 + 1);
            out.push(')');
        }
        0x2488..=0x249B => {
            push_number(out, code - 0x2488 + 1);
            out.push('.');
        }
        0x249C..=0x24B5 => {
            out.push('(');
            push_code(out, code - 0x249C + u32::from(b'a'), character);
            out.push(')');
        }
        0x24B6..=0x24CF => push_code(out, code - 0x24B6 + u32::from(b'A'), character),
        0x24D0..=0x24E9 => push_code(out, code - 0x24D0 + u32::from(b'a'), character),
        0x24EA => out.push('0'),
        _ => match COMPAT.binary_search_by_key(&code, |&(key, _)| key) {
            Ok(index) => match COMPAT.get(index) {
                Some(&(_, replacement)) => out.push_str(replacement),
                None => out.push(character),
            },
            Err(_) => out.push(character),
        },
    }
}

/// Pushes `code` as a character, falling back to the original on a
/// non-character value (impossible for the ranges used, but no panic).
fn push_code(out: &mut String, code: u32, fallback: char) {
    out.push(char::from_u32(code).unwrap_or(fallback));
}

/// Pushes a decimal integer without a formatter import.
fn push_number(out: &mut String, value: u32) {
    out.push_str(&value.to_string());
}

/// Composes the canonical sequences this module carries tables for.
fn compose(input: &str) -> String {
    let characters: Vec<char> = input.chars().collect();
    let mut composed = String::with_capacity(input.len());
    let mut index = 0;
    while let Some(&character) = characters.get(index) {
        if let Some((syllable, consumed)) = compose_hangul(&characters, index) {
            composed.push(syllable);
            index += consumed;
            continue;
        }
        if let (Some(&base), Some(&mark)) = (characters.get(index), characters.get(index + 1))
            && let Some(character) = compose_pair(base, mark)
        {
            composed.push(character);
            index += 2;
            continue;
        }
        composed.push(character);
        index += 1;
    }
    composed
}

/// Composes `base` + `mark` when the pair is in [`COMPOSE`].
fn compose_pair(base: char, mark: char) -> Option<char> {
    let key = (u32::from(base), u32::from(mark));
    let index = COMPOSE
        .binary_search_by(|probe| (probe.0, probe.1).cmp(&key))
        .ok()?;
    let &(_, _, composed) = COMPOSE.get(index)?;
    char::from_u32(composed)
}

/// Composes a Hangul jamo sequence at `index` into its syllable, returning the
/// syllable and how many characters it consumed.
fn compose_hangul(characters: &[char], index: usize) -> Option<(char, usize)> {
    let lead = u32::from(characters.get(index).copied()?).checked_sub(HANGUL_L_BASE)?;
    if lead >= HANGUL_L_COUNT {
        return None;
    }
    let vowel = u32::from(*characters.get(index + 1)?).checked_sub(HANGUL_V_BASE)?;
    if vowel >= HANGUL_V_COUNT {
        return None;
    }
    let mut syllable = HANGUL_S_BASE + (lead * HANGUL_V_COUNT + vowel) * HANGUL_T_COUNT;
    let mut consumed = 2;
    if let Some(&tail) = characters.get(index + 2) {
        let tail_index = u32::from(tail)
            .checked_sub(HANGUL_T_BASE)
            .unwrap_or(u32::MAX);
        if (1..HANGUL_T_COUNT).contains(&tail_index) {
            syllable += tail_index;
            consumed = 3;
        }
    }
    char::from_u32(syllable).map(|character| (character, consumed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_fullwidth_forms_and_compatibility_spaces() {
        assert_eq!(nfkc("Ｈｅｌｌｏ　ｗｏｒｌｄ"), "Hello world");
        assert_eq!(nfkc("a\u{00A0}b\u{2003}c\u{3000}d"), "a b c d");
        assert_eq!(nfkc("ＦＵＬＬ　ｗｉｄｔｈ"), "FULL width");
    }

    #[test]
    fn folds_ligatures_symbols_and_enclosed_forms() {
        assert_eq!(nfkc("ﬁle ﬂow"), "file flow");
        assert_eq!(nfkc("™ № ℃"), "TM No °C");
        assert_eq!(nfkc("①②⑳"), "1220");
        assert_eq!(nfkc("（Ａ）"), "(A)");
        assert_eq!(nfkc("Ⓐⓐ"), "Aa");
    }

    #[test]
    fn composes_decomposed_latin_and_hangul() {
        assert_eq!(nfkc("Cafe\u{301}"), "Café");
        assert_eq!(nfkc("a\u{308}"), "ä");
        assert_eq!(nfkc("\u{1100}\u{1161}"), "가");
        assert_eq!(nfkc("\u{1100}\u{1161}\u{11A8}"), "각");
    }

    #[test]
    fn case_folding_covers_the_full_fold_special_cases() {
        assert_eq!(fold_case("HELLO"), "hello");
        assert_eq!(fold_case("Straße"), "strasse");
        assert_eq!(fold_case("ΟΔΟΣ"), "οδοσ");
        assert_eq!(fold_case("İstanbul"), "i\u{307}stanbul");
    }

    #[test]
    fn normalize_text_is_the_one_comparison_form() {
        assert_eq!(normalize_text("  ＣＡＦÉ \n\t Report "), "café report");
        assert_eq!(normalize_text("Weekly\u{3000}Report"), "weekly report");
        assert_eq!(normalize_text("STRASSE"), "strasse");
        assert_eq!(normalize_text(""), "");
        // Idempotent: normalizing an already normalized value changes nothing.
        let once = normalize_text("  Ａ  B ");
        assert_eq!(normalize_text(&once), once);
    }

    #[test]
    fn parses_angled_addresses_and_bare_addresses() {
        let parsed = parse_address("张三 <A@B.com>");
        assert_eq!(parsed.address, "a@b.com");
        assert_eq!(parsed.display, "张三");
        assert_eq!(parsed.domain, "b.com");

        let bare = parse_address("  Alice@Example.COM ");
        assert_eq!(bare.address, "alice@example.com");
        assert_eq!(bare.display, "");
        assert_eq!(bare.domain, "example.com");

        let no_domain = parse_address("local-part");
        assert_eq!(no_domain.address, "local-part");
        assert_eq!(no_domain.domain, "");
    }

    #[test]
    fn fullwidth_addresses_fold_to_ascii() {
        assert_eq!(
            normalize_address("ＡＬＩＣＥ＠ＥＸＡＭＰＬＥ．ＣＯＭ"),
            "alice@example.com"
        );
        assert_eq!(normalize_address("  bob@example.com  "), "bob@example.com");
    }

    #[test]
    fn detects_no_reply_senders_by_local_part() {
        for address in [
            "no-reply@example.com",
            "noreply@example.com",
            "do-not-reply@example.com",
            "notifications@example.com",
            "bounce+123@example.com",
            "NO-REPLY@example.com",
        ] {
            assert!(is_no_reply_sender(address), "expected no-reply: {address}");
        }
        for address in [
            "alice@example.com",
            "bob@example.com",
            "not-reply-bot@example.com",
        ] {
            assert!(
                !is_no_reply_sender(address),
                "unexpected no-reply: {address}"
            );
        }
        assert!(!is_no_reply_sender(""));
    }

    #[test]
    fn whole_word_requires_ascii_token_boundaries() {
        assert!(matches_whole_word("ask Li now", "Li"));
        assert!(matches_whole_word("Li", "li"));
        assert!(!matches_whole_word("Lion", "Li"));
        assert!(!matches_whole_word("li_", "li"));
        assert!(!matches_whole_word("xli", "li"));
        assert!(matches_whole_word("x-li", "li"), "hyphen is a boundary");
        assert!(!matches_whole_word("anything", ""));
        assert!(
            matches_whole_word("Ａ ask Li", "li"),
            "input is normalized first"
        );
    }

    #[test]
    fn whole_word_treats_cjk_as_a_substring() {
        assert!(matches_whole_word("张三丰", "张三"));
        assert!(
            matches_whole_word("张 三 丰", "张三"),
            "whitespace is ignored"
        );
        assert!(
            matches_whole_word("通知：张三丰", "张 三"),
            "names with spaces match"
        );
        assert!(!matches_whole_word("李四", "张三"));
    }
}
