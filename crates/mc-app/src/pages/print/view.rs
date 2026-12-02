use iced::{
    Element, Length,
    widget::{
        button, column, container, image, pick_list, row, scrollable, space, text, text_input,
    },
};

use super::{Delivery, Message, Preview, PrintPage};
use crate::theme;

impl PrintPage {
    pub fn view(&self) -> Element<'_, Message> {
        if self.target.is_none() {
            return container(text("从邮件阅读页打开打印预览。"))
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .into();
        }
        let ready = matches!(self.active, Preview::Ready(_));
        let mut content = column![
            row![
                button("返回")
                    .style(theme::ghost_button)
                    .on_press(Message::Back),
                text(&self.label).size(18),
                space::horizontal(),
                button("重新加载")
                    .style(theme::ghost_button)
                    .on_press_maybe(
                        (!matches!(self.active, Preview::Loading)
                            && !matches!(self.delivery, Delivery::Sending)
                            && !self.export_pending)
                            .then_some(Message::Reload)
                    )
            ]
            .spacing(12)
        ]
        .spacing(12);
        let export = row![
            text_input("输入 PDF 保存的绝对路径", &self.path)
                .on_input(Message::Path)
                .on_submit(Message::Export),
            button("保存 PDF")
                .style(theme::ghost_button)
                .on_press_maybe((ready && !self.export_pending).then_some(Message::Export))
        ]
        .spacing(8);
        content = content.push(export).push(self.queue());
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if self.saved_pdf.is_some() {
            content = content.push(
                button("在系统中打开 PDF 以打印")
                    .style(theme::ghost_button)
                    .on_press(Message::OpenSystemPdf),
            );
        }
        if let Some(notice) = &self.notice {
            let (label, color) = match notice {
                Ok(label) => (label, theme::TOKENS.text),
                Err(label) => (label, theme::TOKENS.danger),
            };
            content = content.push(text(label).color(color));
        }
        match &self.active {
            Preview::Empty => content.push(text("请选择一封邮件。")),
            Preview::Loading => content.push(text("正在生成 PDF 页面…")),
            Preview::Failed(error) => content.push(text(error).color(theme::TOKENS.danger)),
            Preview::Ready(loaded) => {
                let next = self.page + 1;
                let count = loaded.raster.pages;
                content
                    .push(
                        row![
                            button("上一页").style(theme::ghost_button).on_press_maybe(
                                (self.page > 0 && !self.page_loading)
                                    .then(|| Message::Page(self.page.saturating_sub(1)))
                            ),
                            text(format!("第 {next} / {count} 页")),
                            button("下一页").style(theme::ghost_button).on_press_maybe(
                                (next < count && !self.page_loading).then_some(Message::Page(next))
                            ),
                        ]
                        .spacing(10),
                    )
                    .push(
                        scrollable(
                            container(
                                image(loaded.raster.handle.clone()).width(Length::Fixed(595.0)),
                            )
                            .center_x(Length::Fill)
                            .padding(12),
                        )
                        .height(Length::Fill),
                    )
            }
        }
        .into()
    }

    fn queue(&self) -> Element<'_, Message> {
        match &self.delivery {
            Delivery::Sending => text("正在提交打印作业…").into(),
            Delivery::Accepted(id) => row![
                text(format!("本机队列已受理：{id}")),
                button("再次打印")
                    .style(theme::ghost_button)
                    .on_press(Message::NewRequest)
            ]
            .spacing(8)
            .into(),
            Delivery::ReviewQueue(error) => column![
                text(error).color(theme::TOKENS.danger),
                text("请先核查本机打印队列。"),
                button("已核查，可新建打印请求")
                    .style(theme::ghost_button)
                    .on_press(Message::NewRequest)
            ]
            .spacing(6)
            .into(),
            Delivery::Ready if self.printers.is_empty() => {
                text("没有可用的本机打印队列。可以继续导出 PDF。").into()
            }
            Delivery::Ready => row![
                pick_list(
                    self.printers.clone(),
                    self.selected.clone(),
                    Message::SelectPrinter
                )
                .placeholder("选择打印机"),
                text_input("份数", &self.copies)
                    .on_input(Message::Copies)
                    .width(Length::Fixed(55.0)),
                button("提交打印")
                    .style(theme::primary_button)
                    .on_press_maybe(
                        (self.selected.is_some() && matches!(self.active, Preview::Ready(_)))
                            .then_some(Message::Print)
                    )
            ]
            .spacing(8)
            .into(),
        }
    }
}
