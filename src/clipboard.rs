//! Read GPaste's current history and keep a stable snapshot while choosing.

use crate::session::{View, PAGE_SIZE};
use std::time::Duration;
use zbus::Connection;

const MAX_ITEMS: usize = 20;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const PREVIEW_CHARS: usize = 48;
const TEXT_KIND: u32 = 1;

pub(crate) async fn recent_text() -> Vec<String> {
    compio::time::timeout(Duration::from_secs(1), async {
        let connection = Connection::session().await?;
        let reply = connection
            .call_method(
                Some("org.gnome.GPaste"),
                "/org/gnome/GPaste",
                Some("org.gnome.GPaste3"),
                "GetHistory",
                &(),
            )
            .await?;
        let body = reply.body();
        let items: Vec<(&str, &str, u32, bool, Vec<&str>)> = body.deserialize()?;
        Ok::<_, zbus::Error>(
            items
                .into_iter()
                .filter_map(|(_, text, kind, _, _)| {
                    (kind == TEXT_KIND && !text.is_empty() && text.len() <= MAX_TEXT_BYTES)
                        .then_some(text)
                })
                .take(MAX_ITEMS)
                .map(str::to_owned)
                .collect(),
        )
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default()
}

pub(crate) struct History {
    text: Vec<String>,
    pub(crate) view: View,
}

impl History {
    pub(crate) fn new(text: Vec<String>) -> Self {
        let view = View {
            preedit: String::new(),
            candidates: text.iter().map(|text| preview(text)).collect(),
            spans: vec![0; text.len()],
            cursor: 0,
            caret: 0,
            reading: String::new(),
            page_size: PAGE_SIZE,
            show_lookup: !text.is_empty(),
        };
        Self { text, view }
    }

    pub(crate) fn move_cursor(&mut self, offset: isize) {
        self.view.cursor = self
            .view
            .cursor
            .saturating_add_signed(offset)
            .min(self.text.len().saturating_sub(1));
    }

    pub(crate) fn page(&mut self, direction: isize) {
        let start = self.view.cursor / PAGE_SIZE * PAGE_SIZE;
        let next = start.saturating_add_signed(direction * PAGE_SIZE as isize);
        if next < self.text.len() {
            self.view.cursor = (next + self.view.cursor % PAGE_SIZE).min(self.text.len() - 1);
        }
    }

    pub(crate) fn selected(&self, slot: Option<usize>) -> Option<String> {
        let index = match slot {
            Some(slot) if slot < PAGE_SIZE => self.view.cursor / PAGE_SIZE * PAGE_SIZE + slot,
            Some(_) => return None,
            None => self.view.cursor,
        };
        self.text.get(index).cloned()
    }
}

fn preview(text: &str) -> String {
    let mut chars = text.chars();
    let mut preview: String = chars
        .by_ref()
        .take(PREVIEW_CHARS)
        .map(|ch| match ch {
            '\n' => '↵',
            '\t' => '⇥',
            ch if ch.is_control() => '�',
            ch => ch,
        })
        .collect();
    if chars.next().is_some() {
        preview.push('…');
    }
    preview
}
