use jiff::{SignedDuration, Timestamp};

use crate::{
    A4_HEIGHT_PT, Calendar, CalendarEntry, Document, MARGIN_PT, Mail, PdfDocument, ProjectionError,
    RenderError, paginate,
};

fn mail(body: &str) -> Document<'_> {
    Document::Mail(Mail {
        subject: "项目邮件",
        sender: "林宁",
        recipients: "周航",
        sent_at: "2026-11-12 10:00 +0800",
        body,
        attachment_names: &["项目清单.pdf"],
    })
}

#[test]
fn layout_and_output_are_multipage_and_repeatable() {
    let body = "蓝鲸项目回顾与测试结果。\r\n".repeat(100);
    let layout = paginate(mail(&body)).expect("layout");
    assert!(layout.pages().len() >= 3);
    for page in layout.pages() {
        assert!(!page.lines().is_empty());
        assert!(page.lines().iter().all(|line| {
            line.baseline_pt >= MARGIN_PT
                && line.baseline_pt < A4_HEIGHT_PT - MARGIN_PT
                && !line.text.contains('\r')
        }));
    }
    let first = PdfDocument::from_layout(&layout).expect("same layout renders");
    let second = PdfDocument::render(mail(&body)).expect("direct rendering");
    assert_eq!(first.as_bytes(), second.as_bytes());
    assert!(first.as_bytes().starts_with(b"%PDF-"));
    assert!(first.as_bytes().trim_ascii_end().ends_with(b"%%EOF"));
}

#[test]
fn stored_time_uses_selected_timezone_for_each_occurrence_endpoint() {
    let start: Timestamp = "2026-11-01T05:30:00Z".parse().expect("fixture timestamp");
    let entries = [CalendarEntry {
        title: "纽约秋季例会",
        start,
        end: start
            .checked_add(SignedDuration::from_hours(1))
            .expect("fixture duration"),
        location: "会议室",
        notes: "议程",
    }];
    let from = start
        .checked_sub(SignedDuration::from_hours(2))
        .expect("fixture duration");
    let to = start
        .checked_add(SignedDuration::from_hours(2))
        .expect("fixture duration");
    let calendar = Calendar::new(from, to, "America/New_York", &entries).expect("range");
    let layout = paginate(Document::Calendar(calendar)).expect("layout");
    let lines = layout.pages().iter().flat_map(|page| page.lines().iter());
    assert!(
        lines
            .into_iter()
            .any(|line| line.text.contains("01:30 -0400 至 2026-11-01 01:30 -0500"))
    );
    assert!(matches!(
        Calendar::new(from, from, "UTC", &entries),
        Err(ProjectionError::Range)
    ));
    assert!(matches!(
        Calendar::new(
            from,
            from.checked_add(SignedDuration::from_hours(24 * (367)))
                .expect("fixture duration"),
            "UTC",
            &entries
        ),
        Err(ProjectionError::Range)
    ));
    assert!(matches!(
        Calendar::new(from, to, "unknown/location", &entries),
        Err(ProjectionError::Timezone)
    ));
}

#[test]
fn open_type_shaping_preserves_combining_clusters_and_pdf_width() {
    let shaper = crate::shape::Shaper::new().expect("bundled font");
    let text = "office 中文 e\u{301}";
    let example = shaper.line(text).expect("mixed-script shaping");
    assert!(
        example
            .glyphs
            .iter()
            .all(|glyph| glyph.glyph_id.to_u32() != 0)
    );
    assert!(
        example
            .glyphs
            .iter()
            .any(|glyph| text.get(glyph.text_range.clone()) == Some("e\u{301}"))
    );
    assert!(
        example.glyphs.len() < text.chars().count(),
        "combining marks and ligatures use shaped clusters"
    );
    let content = text.repeat(240);
    let pages = paginate(mail(&content)).expect("mixed paragraphs");
    for line in pages.pages().iter().flat_map(|page| page.lines()) {
        assert!(line.shape.width(line.style.size()) <= crate::A4_WIDTH_PT - 2.0 * MARGIN_PT);
        assert!(line.shape.glyphs.iter().all(|glyph| {
            line.text
                .get(glyph.text_range.clone())
                .is_some_and(|cluster| !cluster.is_empty())
        }));
    }
}

#[test]
fn page_and_pathological_cluster_limits_reject_without_partial_output() {
    let many_lines = "正文\n".repeat(10_000);
    assert!(matches!(
        paginate(mail(&many_lines)),
        Err(RenderError::Limit)
    ));
    let cluster = format!("a{}", "\u{0301}".repeat(3000));
    assert!(matches!(paginate(mail(&cluster)), Err(RenderError::Limit)));
}
