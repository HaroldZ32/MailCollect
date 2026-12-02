//! Mailbox shortcuts and the visible binding list.

use iced::advanced::widget::{
    Operation, operate,
    operation::{Focusable, Outcome},
};
use iced::keyboard::{self, Key, Modifiers, key::Named};
use iced::widget::{button, column, container, row, text};
use iced::{Element, Event, Length, Rectangle, Subscription, Task, event};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Open,
    Compose,
    Reply,
    Archive,
    Search,
    NextUnread,
    Clear,
    Help,
}

pub fn subscription() -> Subscription<Command> {
    event::listen_with(|event, status, _| {
        if status == event::Status::Captured {
            return None;
        }
        if let Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            modifiers,
            repeat: false,
            ..
        }) = event
        {
            return command(&key, modifiers);
        }
        None
    })
}

fn command(key: &Key, mods: Modifiers) -> Option<Command> {
    if mods.is_empty() {
        return match key.as_ref() {
            Key::Named(Named::Escape) => Some(Command::Clear),
            Key::Named(Named::F1) => Some(Command::Help),
            _ => None,
        };
    }
    if !mods.command() || mods.alt() {
        return None;
    }
    let Key::Character(key) = key.as_ref() else {
        return None;
    };
    match (key.to_ascii_lowercase().as_str(), mods.shift()) {
        ("f", false) => Some(Command::Search),
        ("o", true) => Some(Command::Open),
        ("n", true) => Some(Command::Compose),
        ("r", true) => Some(Command::Reply),
        ("a", true) => Some(Command::Archive),
        ("j", true) => Some(Command::NextUnread),
        _ => None,
    }
}

// Text input may ignore a modified key without giving up focus. Query the real
// widget tree before executing any shortcut, including after pointer tabbing.
pub fn focus_guard() -> Task<bool> {
    struct Focused(bool);
    impl Operation<bool> for Focused {
        fn focusable(
            &mut self,
            _: Option<&iced::advanced::widget::Id>,
            _: Rectangle,
            widget: &mut dyn Focusable,
        ) {
            self.0 |= widget.is_focused();
        }
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<bool>)) {
            if !self.0 {
                visit(self);
            }
        }
        fn finish(&self) -> Outcome<bool> {
            Outcome::Some(self.0)
        }
    }
    operate(Focused(false))
}

pub fn help<T: Clone + 'static>(close: T) -> Element<'static, T> {
    let modifier = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl"
    };
    let mut panel = column![
        row![
            text("邮件快捷键").size(17).width(Length::Fill),
            button("关闭")
                .style(crate::theme::ghost_button)
                .on_press(close)
        ]
        .align_y(iced::Center)
    ]
    .spacing(6);
    for (keys, label) in [
        (format!("{modifier}+⇧+O"), "在收件箱打开选中或首封邮件"),
        (format!("{modifier}+⇧+N"), "打开撰写"),
        (format!("{modifier}+⇧+R"), "回复当前阅读邮件"),
        (format!("{modifier}+⇧+A"), "归档收件箱中明确选中的邮件"),
        (format!("{modifier}+F"), "聚焦收件箱搜索框"),
        (format!("{modifier}+⇧+J"), "打开当前视图中的下一封未读"),
        ("Esc".to_owned(), "关闭帮助或清除快筛。编辑时先退出输入焦点"),
        ("F1".to_owned(), "显示或关闭邮件快捷键"),
    ] {
        panel = panel.push(
            row![
                text(keys).size(13).width(Length::Fixed(114.0)),
                text(label).size(13)
            ]
            .spacing(8),
        );
    }
    container(panel)
        .style(crate::theme::card_style)
        .padding(12)
        .width(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn destructive_binding_needs_the_exact_modified_key() {
        let key = Key::Character("a".into());
        let modifiers = if cfg!(target_os = "macos") {
            Modifiers::LOGO
        } else {
            Modifiers::CTRL
        };
        assert_eq!(
            command(&key, modifiers | Modifiers::SHIFT),
            Some(Command::Archive)
        );
        assert_eq!(command(&key, modifiers), None);
        assert_eq!(
            command(&key, modifiers | Modifiers::SHIFT | Modifiers::ALT),
            None
        );
        assert_eq!(command(&key, Modifiers::empty()), None);
    }
}
