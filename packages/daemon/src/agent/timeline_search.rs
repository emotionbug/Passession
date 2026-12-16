use super::Timeline;
use anyhow::Result;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use serde_json::{Value, json};

fn searchable_count(text: &str, pattern: &regex::Regex) -> usize {
    let mut count = 0;
    let mut block = String::new();
    let mut image_depth: usize = 0;
    // markdown-it enables tables/strikethrough but disables raw HTML. HTML parser
    // events are consequently visible text here rather than executable markup.
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let mut flush = |block: &mut String| {
        if !block.is_empty() {
            count += pattern.find_iter(block).count();
            block.clear();
        }
    };
    for event in Parser::new_ext(text, options) {
        match event {
            Event::Start(Tag::Image { .. }) => image_depth += 1,
            Event::End(TagEnd::Image) => image_depth = image_depth.saturating_sub(1),
            _ if image_depth > 0 => {}
            Event::Start(
                Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::CodeBlock(_)
                | Tag::Item
                | Tag::TableCell,
            ) => flush(&mut block),
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::CodeBlock
                | TagEnd::Item
                | TagEnd::TableCell,
            ) => flush(&mut block),
            Event::Text(text) | Event::Code(text) | Event::Html(text) | Event::InlineHtml(text) => {
                block.push_str(&text)
            }
            Event::SoftBreak | Event::HardBreak => block.push('\n'),
            Event::Rule => flush(&mut block),
            _ => {}
        }
    }
    flush(&mut block);
    count
}

// Normalize only as far as the preview can display. A pasted log can have
// millions of words; neither its tail nor a word index is needed here.
fn prompt_preview(text: &str) -> String {
    let mut preview = String::new();
    let mut units = 0;
    let mut space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = !preview.is_empty();
            continue;
        }
        if space {
            preview.push(' ');
            units += 1;
            space = false;
        }
        preview.push(ch);
        units += ch.len_utf16();
        if units > 120 {
            return crate::activity::utf16_prefix(&preview, 119) + "…";
        }
    }
    preview
}

impl Timeline {
    /// Streams user and assistant rows after the cursor in projection order.
    pub fn search(&self, options: &Value) -> Result<Value> {
        let query = options["query"].as_str().unwrap_or("").trim();
        let mut locations: Vec<Value> = Vec::new();
        if query.is_empty() {
            return Ok(json!({"epoch":self.epoch,"locations":locations,"nextCursor":null}));
        }
        let pattern = regex::RegexBuilder::new(
            &query
                .split_whitespace()
                .map(regex::escape)
                .collect::<Vec<_>>()
                .join("\\s+"),
        )
        .case_insensitive(true)
        .build()?;
        let cursor = options["cursor"].as_i64().unwrap_or(0);
        let mut next = Value::Null;
        self.search_rows(cursor, |row| {
            let seq = row["seqEnd"].as_i64().unwrap_or(0);
            let role = match row["item"]["type"].as_str() {
                Some("user_message") => "user",
                Some("assistant_message") => "assistant",
                _ => return Ok(true),
            };
            let text = row["item"]["text"].as_str().unwrap_or_default();
            if text.is_empty() || crate::activity::usage_only(&row["item"]) {
                return Ok(true);
            }
            let stripped;
            let raw = if text.contains('\r') {
                stripped = text.replace('\r', "");
                stripped.as_str()
            } else {
                text
            };
            let count = if role == "assistant" {
                searchable_count(raw, &pattern)
            } else {
                pattern.find_iter(raw).count()
            };
            if count == 0 {
                return Ok(true);
            }
            // One matching lookahead distinguishes a full final page from one
            // with a continuation without reading any further message bodies.
            if locations.len() == 200 {
                next = locations.last().map_or(Value::Null, |v| v["seq"].clone());
                return Ok(false);
            }
            locations.push(json!({"seq":seq,"role":role,"count":count}));
            Ok(true)
        })?;
        Ok(json!({"epoch":self.epoch,"locations":locations,"nextCursor":next}))
    }
    /// Streams user rows; stored rows are decoded one at a time.
    pub fn prompts(&self) -> Result<Value> {
        let mut prompts = Vec::new();
        self.scan(&["user_message"], |row| {
            let preview = prompt_preview(row["item"]["text"].as_str().unwrap_or_default());
            prompts.push(json!({"seq":row["seq"],"timestamp":row["timestamp"],"preview":preview}));
            Ok(true)
        })?;
        Ok(json!({"epoch":self.epoch,"prompts":prompts}))
    }
}
