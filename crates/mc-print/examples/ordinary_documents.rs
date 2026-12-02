use std::{error::Error, fmt::Write as _, path::Path};

use jiff::{SignedDuration, Timestamp};
use mc_print::{Calendar, CalendarEntry, Document, Mail, PdfDocument, paginate};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let destination = args
        .next()
        .ok_or("usage: ordinary_documents <output directory> [CUPS socket] [queue]")?;
    let destination = Path::new(&destination);
    std::fs::create_dir_all(destination)?;
    let mut body = String::from("项目邮件正文。所有内容来自合成夹具。\n\n");
    for row in 1..=66 {
        writeln!(
            body,
            "第 {row:02} 项：请确认蓝鲸计划的进度，记录测试结果，并在下一次复盘会议前提交。"
        )?;
    }
    let mail = Document::Mail(Mail {
        subject: "蓝鲸项目 · 邮件打印验收",
        sender: "林宁 <lin@example.invalid>",
        recipients: "周航 <zhou@example.invalid>",
        sent_at: "2026-11-12 10:00 +0800",
        body: &body,
        attachment_names: &["项目清单.pdf", "验收记录.txt"],
    });
    let mail_layout = paginate(mail)?;
    let mail_pdf = PdfDocument::from_layout(&mail_layout)?;
    println!(
        "mail layout pages={} bytes={}",
        mail_layout.pages().len(),
        mail_pdf.as_bytes().len()
    );
    std::fs::write(destination.join("mail-cjk.pdf"), mail_pdf.as_bytes())?;

    let start: Timestamp = "2026-11-01T05:30:00Z".parse()?;
    let titles = (1..=21)
        .map(|index| format!("日程 {index:02} · 项目讨论"))
        .collect::<Vec<_>>();
    let mut entries = vec![CalendarEntry {
        title: "跨越纽约夏令时边界",
        start,
        end: start.checked_add(SignedDuration::from_hours(1))?,
        location: "纽约 · 项目组",
        notes: "相同钟面时间的两个偏移必须可区分。",
    }];
    for (index, title) in titles.iter().enumerate() {
        let occurrence =
            start.checked_add(SignedDuration::from_hours(24 * (1 + i64::try_from(index)?)))?;
        entries.push(CalendarEntry {
            title,
            start: occurrence,
            end: occurrence.checked_add(SignedDuration::from_hours(1))?,
            location: "纸面审阅会议室",
            notes: "对照项目计划和交付记录。",
        });
    }
    let calendar = Calendar::new(
        start.checked_sub(SignedDuration::from_hours(24))?,
        start.checked_add(SignedDuration::from_hours(31 * 24))?,
        "America/New_York",
        &entries,
    )?;
    let calendar_layout = paginate(Document::Calendar(calendar))?;
    let calendar_pdf = PdfDocument::from_layout(&calendar_layout)?;
    println!(
        "calendar layout pages={} bytes={}",
        calendar_layout.pages().len(),
        calendar_pdf.as_bytes().len()
    );
    std::fs::write(
        destination.join("calendar-cjk.pdf"),
        calendar_pdf.as_bytes(),
    )?;
    if let Some(socket) = args.next() {
        let queue = args
            .next()
            .and_then(|name| name.into_string().ok())
            .ok_or("missing fixture queue")?;
        submit(Path::new(&socket), &queue, &mail_pdf)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn submit(socket: &Path, queue: &str, pdf: &PdfDocument) -> Result<(), Box<dyn Error>> {
    use mc_print::{Copies, Cups, PrintError};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let cups = Cups::with_local_socket(socket)?;
        let printers = cups.printers().await;
        assert!(
            printers.system_available
                && printers
                    .items
                    .iter()
                    .any(|item| item.id == queue && item.is_default)
        );
        assert!(matches!(
            cups.submit("-o", Copies::try_from(1)?, pdf).await,
            Err(PrintError::UnknownPrinter)
        ));
        assert!(matches!(
            cups.submit("not-present-queue", Copies::try_from(1)?, pdf)
                .await,
            Err(PrintError::UnknownPrinter)
        ));
        let received = cups.submit(queue, Copies::try_from(2)?, pdf).await?;
        println!(
            "CUPS accepted {} (two copies, fixture scheduler only)",
            received.as_str()
        );
        Ok(())
    })
}

#[cfg(not(target_os = "linux"))]
fn submit(_socket: &Path, _queue: &str, _pdf: &PdfDocument) -> Result<(), Box<dyn Error>> {
    Err("the CUPS fixture requires Linux".into())
}
