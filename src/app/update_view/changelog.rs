//! Markdown release-notes parser and GPUI changelog renderer.

use super::super::*;
use gpui::{AnyElement, HighlightStyle};
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChangelogBlock {
    Heading { level: u8, text: String },
    Bullet { text: String },
    Paragraph { text: String },
    Spacer,
}

/// Remove trailing GitHub release download boilerplate paragraphs.
pub(super) fn sanitize_release_notes(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let mut kept = Vec::new();
    for line in normalized.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_lowercase();
        if lower.starts_with("для установки скачайте") {
            break;
        }
        kept.push(line);
    }
    while kept.last().is_some_and(|line| line.trim().is_empty()) {
        kept.pop();
    }
    kept.join("\n")
}

/// Parse Markdown release notes into display blocks.
pub(super) fn parse_changelog_blocks(raw: &str) -> Vec<ChangelogBlock> {
    let cleaned = sanitize_release_notes(raw);
    let mut blocks = Vec::new();
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !matches!(blocks.last(), None | Some(ChangelogBlock::Spacer)) {
                blocks.push(ChangelogBlock::Spacer);
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("### ") {
            blocks.push(ChangelogBlock::Heading {
                level: 3,
                text: rest.trim().to_string(),
            });
        } else if let Some(rest) = trimmed.strip_prefix("## ") {
            blocks.push(ChangelogBlock::Heading {
                level: 2,
                text: rest.trim().to_string(),
            });
        } else if let Some(rest) = trimmed.strip_prefix("# ") {
            blocks.push(ChangelogBlock::Heading {
                level: 1,
                text: rest.trim().to_string(),
            });
        } else if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            blocks.push(ChangelogBlock::Bullet {
                text: rest.trim().to_string(),
            });
        } else {
            blocks.push(ChangelogBlock::Paragraph {
                text: trimmed.to_string(),
            });
        }
    }
    if matches!(blocks.last(), Some(ChangelogBlock::Spacer)) {
        blocks.pop();
    }
    blocks
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpanKind {
    Bold,
    Code,
    Link,
}

/// Parse inline `**bold**`, `` `code` ``, and `[label](url)` spans into plain
/// text plus UTF-8 byte ranges.
pub(super) fn parse_inline_spans(input: &str) -> (String, Vec<(Range<usize>, SpanKind)>) {
    let mut out = String::with_capacity(input.len());
    let mut spans = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("**") {
            if let Some(end) = after.find("**") {
                if end > 0 {
                    let start_byte = out.len();
                    out.push_str(&after[..end]);
                    spans.push((start_byte..out.len(), SpanKind::Bold));
                    rest = &after[end + 2..];
                    continue;
                }
            }
        }
        if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`') {
                if end > 0 {
                    let start_byte = out.len();
                    out.push_str(&after[..end]);
                    spans.push((start_byte..out.len(), SpanKind::Code));
                    rest = &after[end + 1..];
                    continue;
                }
            }
        }
        if rest.starts_with('[') {
            if let Some(close_bracket) = rest[1..].find(']') {
                let label = &rest[1..1 + close_bracket];
                let after_bracket = &rest[1 + close_bracket + 1..];
                if let Some(url_part) = after_bracket.strip_prefix('(') {
                    if let Some(close_paren) = url_part.find(')') {
                        let url = &url_part[..close_paren];
                        if !label.is_empty() && !url.contains(char::is_whitespace) {
                            let start_byte = out.len();
                            out.push_str(label);
                            spans.push((start_byte..out.len(), SpanKind::Link));
                            rest = &url_part[close_paren + 1..];
                            continue;
                        }
                    }
                }
            }
        }
        let mut chars = rest.chars();
        if let Some(ch) = chars.next() {
            out.push(ch);
            rest = chars.as_str();
        }
    }
    (out, spans)
}

fn styled_line(text: &str, base_color: u32, p: theme::Palette) -> AnyElement {
    let (plain, spans) = parse_inline_spans(text);
    if spans.is_empty() {
        return div()
            .text_color(ink(base_color))
            .child(plain)
            .into_any_element();
    }
    let highlights: Vec<(Range<usize>, HighlightStyle)> = spans
        .into_iter()
        .map(|(range, kind)| {
            let style = match kind {
                SpanKind::Bold => HighlightStyle {
                    font_weight: Some(gpui::FontWeight::BOLD),
                    color: Some(ink(p.fg).into()),
                    ..Default::default()
                },
                SpanKind::Code => HighlightStyle {
                    background_color: Some(ink(p.selection).into()),
                    color: Some(ink(p.fg).into()),
                    ..Default::default()
                },
                SpanKind::Link => HighlightStyle {
                    color: Some(ink(p.story_accent).into()),
                    ..Default::default()
                },
            };
            (range, style)
        })
        .collect();
    div()
        .text_color(ink(base_color))
        .child(gpui::StyledText::new(plain).with_highlights(highlights))
        .into_any_element()
}

/// Render Markdown release notes cleanly in GPUI elements.
pub(super) fn render_changelog(raw: &str, p: theme::Palette) -> AnyElement {
    let blocks = parse_changelog_blocks(raw);
    let mut column = div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .text_size(px(12.))
        .line_height(px(17.));
    for (idx, block) in blocks.into_iter().enumerate() {
        match block {
            ChangelogBlock::Heading { level, text } => {
                let (plain, _) = parse_inline_spans(&text);
                let size = if level == 1 { 13.5 } else { 12.5 };
                column = column.child(
                    div()
                        .when(idx > 0, |el| el.pt(px(4.)))
                        .text_size(px(size))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(ink(p.fg))
                        .child(plain),
                );
            }
            ChangelogBlock::Bullet { text } => {
                column = column.child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(ink(p.story_accent))
                                .child("•"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .child(styled_line(&text, p.fg, p)),
                        ),
                );
            }
            ChangelogBlock::Paragraph { text } => {
                column = column.child(styled_line(&text, p.muted, p));
            }
            ChangelogBlock::Spacer => {
                column = column.child(div().h(px(2.)));
            }
        }
    }
    column.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_trailing_download_boilerplate_and_parses_markdown() {
        let raw = "\
## Что нового в 0.3.1\n\
- Исправлен **быстрый** дифф через `VXZS`\n\
* Подробнее в [журнале](https://example.invalid/notes)\n\
\n\
Для установки скачайте VoxHold-Setup.exe\n\
или portable ZIP.";
        let cleaned = sanitize_release_notes(raw);
        assert!(!cleaned.contains("Для установки скачайте"));
        let blocks = parse_changelog_blocks(raw);
        assert_eq!(
            blocks,
            vec![
                ChangelogBlock::Heading {
                    level: 2,
                    text: "Что нового в 0.3.1".into()
                },
                ChangelogBlock::Bullet {
                    text: "Исправлен **быстрый** дифф через `VXZS`".into()
                },
                ChangelogBlock::Bullet {
                    text: "Подробнее в [журнале](https://example.invalid/notes)".into()
                },
            ]
        );
    }

    #[test]
    fn parses_inline_bold_code_and_link_byte_ranges() {
        let (plain, spans) =
            parse_inline_spans("Патч **v2** и `zstd` ([PR](https://example.invalid))");
        assert_eq!(plain, "Патч v2 и zstd (PR)");
        assert_eq!(spans.len(), 3);
        assert_eq!(&plain[spans[0].0.clone()], "v2");
        assert_eq!(spans[0].1, SpanKind::Bold);
        assert_eq!(&plain[spans[1].0.clone()], "zstd");
        assert_eq!(spans[1].1, SpanKind::Code);
        assert_eq!(&plain[spans[2].0.clone()], "PR");
        assert_eq!(spans[2].1, SpanKind::Link);
    }
}
