//! Convert the selected portion of the rendered tree back to Markdown.

use std::fmt::Write as _;
use std::ops::Range;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, LinkType, Tag, TagEnd};

use super::{Inline, Item, Node, PARSER_OPTIONS};
use crate::selectable::{SpanStyle, range_in_block};

pub(super) fn selected_markdown(nodes: &[Node], range: Range<usize>) -> Option<String> {
    let mut events = Vec::new();
    let mut selection = Selection {
        range,
        offset: 0,
        prefix: "",
        suffix: "",
    };
    selection.nodes(nodes, &mut events);
    let mut markdown = selection.prefix.to_owned();
    if !events.is_empty()
        && let Err(error) = serialize(events, &mut markdown)
    {
        eprintln!("pi-gpui: failed to copy Markdown: {error}");
        return None;
    }
    markdown.push_str(selection.suffix);
    (!markdown.is_empty()).then_some(markdown)
}

fn serialize(
    mut events: Vec<Event<'_>>,
    output: &mut String,
) -> Result<(), pulldown_cmark_to_cmark::Error> {
    let trims_space = |tag| {
        matches!(
            tag,
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::TableCell
        )
    };
    let opens = |event: Option<&Event<'_>>| {
        matches!(event, Some(Event::SoftBreak))
            || matches!(event, Some(Event::Start(tag)) if trims_space(tag.to_end()))
    };
    let closes = |event: Option<&Event<'_>>| {
        matches!(event, Some(Event::SoftBreak))
            || matches!(event, Some(Event::End(tag)) if trims_space(*tag))
    };
    let mut table = false;
    let mut heading = false;
    for index in 0..events.len() {
        let encode_break =
            table || heading || opens(events[..index].last()) || closes(events.get(index + 1));
        match &mut events[index] {
            Event::Start(Tag::Heading { .. }) => heading = true,
            Event::End(TagEnd::Heading(_)) => heading = false,
            Event::Start(Tag::Table(_)) => table = true,
            Event::End(TagEnd::Table) => table = false,
            // Reference definitions keep pipes in URLs outside the table.
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                id,
                ..
            }) if table && dest_url.contains('|') => {
                *link_type = LinkType::Reference;
                *id = format!("link-{index}").into();
            }
            // A physical newline here would change the block or delimiter structure.
            event @ Event::SoftBreak if encode_break => {
                *event = Event::Text("\n".into());
            }
            _ => {}
        }
    }
    let mut source = String::new();
    let mut ranges = Vec::with_capacity(events.len());
    for (index, event) in events.iter().enumerate() {
        let start = source.len();
        // cmark joins adjacent text events, so both sides of an encoded
        // newline need source spellings too. Leave ordinary prose alone.
        let previous = events[..index].last();
        let next = events.get(index + 1);
        if let Event::Text(text) = event
            && (text.as_ref() == "\n"
                || matches!(previous, Some(Event::Text(_)))
                || matches!(next, Some(Event::Text(_)))
                || (opens(previous) && text.starts_with(char::is_whitespace))
                || (closes(next) && text.ends_with(char::is_whitespace)))
        {
            for (i, ch) in text.char_indices() {
                if (i == 0 || i + ch.len_utf8() == text.len()) && ch.is_whitespace() {
                    write!(source, "&#{};", ch as u32).unwrap();
                } else {
                    if ch.is_ascii_punctuation() {
                        source.push('\\');
                    }
                    source.push(ch);
                }
            }
        }
        ranges.push((source.len() > start).then_some(start..source.len()));
    }
    pulldown_cmark_to_cmark::cmark_with_source_range(
        events.into_iter().zip(ranges),
        &source,
        output,
        PARSER_OPTIONS,
    )?;
    Ok(())
}

struct Selection<'a> {
    range: Range<usize>,
    offset: usize,
    prefix: &'a str,
    suffix: &'a str,
}

impl<'a> Selection<'a> {
    fn take(&mut self, text: &str) -> Range<usize> {
        let range = range_in_block(self.range.clone(), self.offset, text.len());
        self.offset += text.len() + 1; // One separator per SelectableText in the group.
        range
    }

    // Markdown drops line breaks and trailing spaces at paragraph boundaries.
    // Keep clipped whitespace outside the events checked by the serializer.
    fn take_inline(&mut self, inline: &'a Inline) -> Range<usize> {
        let text = &inline.text;
        let start = self.offset;
        let mut range = self.take(text);
        let Some(selected) = text.get(range.clone()).filter(|s| !s.is_empty()) else {
            return 0..0;
        };
        let keep_space = |style: &SpanStyle| style.code || style.link.is_some();
        if start + range.end == self.range.end {
            let mut end = range.start + selected.trim_end().len();
            if end < range.end
                && let Some((span, _)) = inline.spans.iter().rev().find(|(span, style)| {
                    span.start < range.end && span.end > end && keep_space(style)
                })
            {
                end = span.end.min(range.end);
            }
            self.suffix = &text[end..range.end];
            range.end = end;
        }
        if start + range.start == self.range.start
            && selected.starts_with('\n')
            && !inline
                .spans
                .iter()
                .any(|(span, style)| span.contains(&range.start) && keep_space(style))
        {
            let selected = &text[range.clone()];
            self.prefix = &selected[..selected.len() - selected.trim_start_matches('\n').len()];
            range.start += self.prefix.len();
        }
        range
    }

    // Return the number of direct children kept, not counting nested blocks.
    fn nodes(&mut self, nodes: &'a [Node], events: &mut Vec<Event<'a>>) -> usize {
        let mut kept = 0;
        for node in nodes {
            if self.offset >= self.range.end {
                break;
            }
            let before = events.len();
            match node {
                Node::Paragraph { inline, tight } => {
                    let range = self.take_inline(inline);
                    if !range.is_empty() {
                        if !tight {
                            events.push(Event::Start(Tag::Paragraph));
                        }
                        inline_events(inline, range, events);
                        if !tight {
                            events.push(Event::End(TagEnd::Paragraph));
                        }
                    }
                }
                Node::Heading { level, inline } => {
                    let range = self.take_inline(inline);
                    if !range.is_empty() {
                        let level = [
                            HeadingLevel::H1,
                            HeadingLevel::H2,
                            HeadingLevel::H3,
                            HeadingLevel::H4,
                            HeadingLevel::H5,
                            HeadingLevel::H6,
                        ][usize::from(*level - 1)];
                        events.push(Event::Start(Tag::Heading {
                            level,
                            id: None,
                            classes: vec![],
                            attrs: vec![],
                        }));
                        inline_events(inline, range, events);
                        events.push(Event::End(TagEnd::Heading(level)));
                    }
                }
                // A picture is copied whole when any of its alt text is selected.
                Node::Image { inline, source, .. } => {
                    if !self.take(&inline.text).is_empty() {
                        events.extend([
                            Event::Start(Tag::Paragraph),
                            Event::Start(Tag::Image {
                                link_type: LinkType::Inline,
                                dest_url: source.as_str().into(),
                                title: "".into(),
                                id: "".into(),
                            }),
                            Event::Text(inline.text.as_str().into()),
                            Event::End(TagEnd::Image),
                            Event::End(TagEnd::Paragraph),
                        ]);
                    }
                }
                Node::Code { language, text } => {
                    let range = self.take(text);
                    if let Some(text) = text.get(range).filter(|text| !text.is_empty()) {
                        events.push(Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(
                            language.as_deref().unwrap_or_default().into(),
                        ))));
                        events.push(Event::Text(if text.ends_with('\n') {
                            text.into()
                        } else {
                            format!("{text}\n").into()
                        }));
                        events.push(Event::End(TagEnd::CodeBlock));
                    }
                }
                Node::Rule if self.range.start < self.offset => events.push(Event::Rule),
                Node::Rule => {}
                Node::Quote(children) => {
                    let mark = events.len();
                    events.push(Event::Start(Tag::BlockQuote(None)));
                    self.nodes(children, events);
                    close_nonempty(events, mark, TagEnd::BlockQuote(None));
                }
                Node::List { start, items } => self.list(*start, items, events),
                Node::Table { rows, header } => self.table(rows, *header, events),
            }
            kept += usize::from(events.len() > before);
        }
        kept
    }

    fn list(&mut self, start: Option<u64>, items: &'a [Item], events: &mut Vec<Event<'a>>) {
        let mark = events.len();
        events.push(Event::Start(Tag::List(start)));
        let mut single_block = false;
        for (index, item) in items.iter().enumerate() {
            if self.offset >= self.range.end {
                break;
            }
            let item_start = self.offset;
            let item_mark = events.len();
            events.push(Event::Start(Tag::Item));
            let kept = self.nodes(&item.children, events);
            let includes_label = match item.children.first() {
                // Empty tasks share the next item's offset. Keep only those
                // strictly inside the selection (the end is checked above).
                None => self.range.start < item_start,
                Some(Node::Paragraph { inline, .. }) => {
                    self.range.start < item_start + inline.text.len()
                }
                Some(_) => self.range.start <= item_start,
            };
            if let Some(checked) = item.task.filter(|_| includes_label) {
                let first = item_mark + 1;
                let paragraph = matches!(events.get(first), Some(Event::Start(Tag::Paragraph)));
                events.insert(
                    first + usize::from(paragraph),
                    Event::TaskListMarker(checked),
                );
            }
            if item.children.is_empty() && item.task.is_none() && includes_label {
                // An empty item still consumes an ordered list number.
                events.push(Event::End(TagEnd::Item));
            } else if !close_nonempty(events, item_mark, TagEnd::Item) {
                continue;
            }
            single_block = item_mark == mark + 1 && kept == 1;
            if item_mark == mark + 1 {
                events[mark] = Event::Start(Tag::List(start.map(|n| n + index as u64)));
            }
        }
        if single_block {
            match events[mark + 2] {
                // A nested list selected on its own needs no empty parent item.
                Event::Start(Tag::List(_)) => {
                    events.pop();
                    events.drain(mark..mark + 2);
                    return;
                }
                // A single paragraph cannot make a list loose. Keeping the tags
                // makes the serializer invent a hidden reference definition.
                Event::Start(Tag::Paragraph) => {
                    events.remove(events.len() - 2);
                    events.remove(mark + 2);
                }
                _ => {}
            }
        }
        close_nonempty(events, mark, TagEnd::List(start.is_some()));
    }

    fn table(&mut self, rows: &'a [Vec<Inline>], header: bool, events: &mut Vec<Event<'a>>) {
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut wrote_head = false;
        for (row, cells) in rows.iter().enumerate() {
            if self.offset >= self.range.end {
                break;
            }
            let mut row_events = Vec::new();
            for cell in cells {
                let range = self.take(&cell.text);
                row_events.push(Event::Start(Tag::TableCell));
                inline_events(cell, range, &mut row_events);
                row_events.push(Event::End(TagEnd::TableCell));
            }
            for _ in cells.len()..columns {
                self.take("");
                row_events.extend([Event::Start(Tag::TableCell), Event::End(TagEnd::TableCell)]);
            }
            // Include blank rows inside the selection, but not a row whose
            // final separator is the only selected byte.
            if self.range.start >= self.offset.saturating_sub(1) {
                continue;
            }
            let is_head = header && row == 0;
            if !wrote_head {
                events.push(Event::Start(Tag::Table(vec![Alignment::None; columns])));
                if !is_head {
                    events.push(Event::Start(Tag::TableHead));
                    for _ in 0..columns {
                        events
                            .extend([Event::Start(Tag::TableCell), Event::End(TagEnd::TableCell)]);
                    }
                    events.push(Event::End(TagEnd::TableHead));
                }
                wrote_head = true;
            }
            let tag = if is_head {
                Tag::TableHead
            } else {
                Tag::TableRow
            };
            let end = tag.to_end();
            events.push(Event::Start(tag));
            events.extend(row_events);
            events.push(Event::End(end));
        }
        if wrote_head {
            events.push(Event::End(TagEnd::Table));
        }
    }
}

fn close_nonempty(events: &mut Vec<Event<'_>>, start: usize, end: TagEnd) -> bool {
    if events.len() == start + 1 {
        events.pop();
        false
    } else {
        events.push(Event::End(end));
        true
    }
}

fn inline_events<'a>(inline: &'a Inline, range: Range<usize>, events: &mut Vec<Event<'a>>) {
    let mut cursor = range.start;
    let mut active = Vec::new();
    for (span, style) in &inline.spans {
        let start = span.start.max(cursor);
        let end = span.end.min(range.end);
        if start >= end {
            continue;
        }
        inline_run(inline.text.get(cursor..start), None, &mut active, events);
        if style
            .link
            .as_ref()
            .is_some_and(|(label_start, _)| *label_start == start)
        {
            // Adjacent labels can have the same destination and formatting.
            close_tags(&mut active, 0, events);
        }
        inline_run(
            inline.text.get(start..end),
            Some(style),
            &mut active,
            events,
        );
        cursor = end;
    }
    inline_run(
        inline.text.get(cursor..range.end),
        None,
        &mut active,
        events,
    );
    close_tags(&mut active, 0, events);
}

fn close_tags<'a>(active: &mut Vec<Tag<'a>>, keep: usize, events: &mut Vec<Event<'a>>) {
    events.extend(
        active
            .drain(keep..)
            .rev()
            .map(|tag| Event::End(tag.to_end())),
    );
}

fn inline_run<'a>(
    text: Option<&'a str>,
    style: Option<&'a SpanStyle>,
    active: &mut Vec<Tag<'a>>,
    events: &mut Vec<Event<'a>>,
) {
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return;
    };
    let mut tags = Vec::new();
    if let Some(style) = style {
        if let Some((_, link)) = &style.link {
            tags.push(Tag::Link {
                link_type: LinkType::Inline,
                dest_url: link.as_ref().into(),
                title: "".into(),
                id: "".into(),
            });
        }
        if style.bold {
            tags.push(Tag::Strong);
        }
        if style.italic {
            tags.push(Tag::Emphasis);
        }
        if style.strike {
            tags.push(Tag::Strikethrough);
        }
    }
    // Keep a link open across style changes in its label.
    let keep = active.iter().take_while(|tag| tags.contains(tag)).count();
    close_tags(active, keep, events);
    for tag in tags {
        if !active.contains(&tag) {
            events.push(Event::Start(tag.clone()));
            active.push(tag);
        }
    }
    if style.is_some_and(|style| style.code) {
        events.push(Event::Code(text.into()));
    } else {
        text_events(text, events);
    }
}

fn text_events<'a>(text: &'a str, events: &mut Vec<Event<'a>>) {
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            events.push(Event::SoftBreak);
        }
        if !line.is_empty() {
            events.push(Event::Text(line.into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::parse;

    #[test]
    fn copies_only_the_selected_markdown_with_its_formatting() {
        let source = "Skip **важный текст**.\n\n3. Not selected\n4. [x] keep [link](https://example.com)\n   - nested `value`\n\n```rust\nlet result = value;\nignore();\n```";
        let prefix = "Skip важный ";
        let selected = "текст.\nNot selected\nkeep link\nnested value\nlet result";
        let copied =
            selected_markdown(&parse(source), prefix.len()..prefix.len() + selected.len()).unwrap();
        assert_eq!(
            parse(&copied),
            parse(
                "**текст**.\n\n3. Not selected\n4. [x] keep [link](https://example.com)\n   - nested `value`\n\n```rust\nlet result\n```"
            )
        );
    }

    #[test]
    fn clipping_inside_inline_emphasis_keeps_copying() {
        let nodes = parse("**bold with *nested* text** then rest");
        for (start, end, expected) in [
            ("bold", "bold with", "**&#32;with**"),
            ("bold wi", "bold with", "**th**"),
            ("bold with ", "bold with nested", "***nested***"),
        ] {
            let copied = selected_markdown(&nodes, start.len()..end.len()).unwrap();
            assert_eq!(parse(&copied), parse(expected), "{copied}");
        }
    }

    #[test]
    fn preserves_whitespace_at_clipped_emphasis_boundaries() {
        let nodes = parse("foo **bar** baz");
        for (end, expected) in [(7, "**bar**"), (8, "**bar** "), (9, "**bar** b")] {
            assert_eq!(selected_markdown(&nodes, 4..end).unwrap(), expected);
        }
        let nodes = parse("one\n**two**\nthree");
        assert_eq!(selected_markdown(&nodes, 3..8).unwrap(), "\n**two**\n");
    }

    #[test]
    fn keeps_whitespace_inside_code_and_link_labels() {
        for (source, range, expected) in [
            ("` `", 0..1, "` `"),
            ("`a b`", 0..2, "`a `"),
            ("`a ` then", 0..3, "`a ` "),
            ("[**`a `** b](url)", 0..4, "[**`a `** b](url)"),
            ("[a b](url)", 0..2, "[a ](url)"),
            ("[a\nb](url)", 1..3, "[\nb](url)"),
        ] {
            assert_eq!(selected_markdown(&parse(source), range).unwrap(), expected);
        }
    }

    #[test]
    fn keeps_whitespace_inside_formatted_links() {
        for (source, range, expected) in [
            ("**[a ](url)**", 0..2, "**[a ](url)**"),
            ("*[ ](url)*", 0..1, "*[ ](url)*"),
            ("[~~a b~~](url)", 0..2, "~~[a ](url)~~"),
            ("[a **b c**](url)", 0..4, "[a **b&#32;**](url)"),
            ("[a **&#32;b**](url)", 0..3, "[a **&#32;**](url)"),
            ("[a **&#32;&#32;b**](url)", 0..4, "[a **&#32;&#32;**](url)"),
            ("[a **&nbsp;b**](url)", 0..4, "[a **&nbsp;**](url)"),
            ("[a **&nbsp;b**](url)", 0..5, "[a **&nbsp;b**](url)"),
            ("[**`foo` bar**](url)", 0..4, "[**`foo`&#32;**](url)"),
        ] {
            let copied = selected_markdown(&parse(source), range).unwrap();
            assert_eq!(parse(&copied), parse(expected), "{copied}");
        }
    }

    #[test]
    fn escaped_text_next_to_clipped_bold_space() {
        for (source, expected, len) in [
            (
                "[**&amp;amp;&#32;word**](url)",
                "[**&amp;amp;&#32;**](url)",
                6,
            ),
            (r"[**\<b> word**](url)", r"[**\<b>&#32;**](url)", 4),
        ] {
            let copied = selected_markdown(&parse(source), 0..len).expect(source);
            assert_eq!(parse(&copied), parse(expected), "{copied}");
        }
    }

    #[test]
    fn space_before_break_in_formatted_label() {
        let nodes = parse("[**a&#32;\nb**](url)");
        let copied = selected_markdown(&nodes, 0..4).unwrap();
        assert_eq!(parse(&copied), nodes, "{copied}");
    }

    #[test]
    fn encoded_breaks_do_not_split_blocks_or_change_heading_level() {
        for source in ["> **a&#10;&#10;b**", "### a&#10;b"] {
            let nodes = parse(source);
            let copied = selected_markdown(&nodes, 0..usize::MAX).expect(source);
            assert_eq!(parse(&copied), nodes, "{copied}");
        }
    }

    #[test]
    fn table_preserves_spaces_at_cell_edges_alongside_formatted_breaks() {
        let nodes = parse("|a|b|\n|-|-|\n|**first&#10;second**|next&#32;|\n|z|w|");
        let copied =
            selected_markdown(&nodes, 0.."a\nb\nfirst\nsecond\nnext \nz\nw".len()).unwrap();
        assert_eq!(parse(&copied), nodes, "{copied}");
    }

    #[test]
    fn decoded_newline_in_a_cell_does_not_create_a_row() {
        for cell in ["first&#10;second", "&#10;", "**a&#10;b**"] {
            let nodes = parse(&format!("| A | B |\n|---|---|\n| {cell} | next |"));
            let copied = selected_markdown(&nodes, 0..usize::MAX).unwrap();
            assert_eq!(parse(&copied), nodes, "{copied}");
        }
    }

    #[test]
    fn link_boundaries_are_independent_of_styles_and_urls() {
        for (source, len, count) in [
            ("[**code `x`** and y](url)", 12, 1),
            ("[`a`](url)[`b`](url)", 2, 2),
        ] {
            let nodes = parse(source);
            let copied = selected_markdown(&nodes, 0..len).unwrap();
            assert_eq!(copied.matches("](url)").count(), count, "{copied}");
            assert_eq!(parse(&copied), nodes);
        }
    }

    #[test]
    fn preserves_unicode_space_after_emphasis() {
        let copied = selected_markdown(&parse("**a\u{a0}b**"), 0..3).unwrap();
        assert_eq!(copied, "**a**\u{a0}");
    }

    #[test]
    fn pipe_in_table_destination_does_not_split_the_row() {
        for label in ["click", "**click**"] {
            let nodes = parse(&format!(
                "|a|b|\n|-|-|\n|[{label}](https://e.test/a&#124;b)|next|"
            ));
            let copied = selected_markdown(&nodes, 0..14).unwrap();
            assert_eq!(parse(&copied), nodes, "{copied}");
        }
    }

    #[test]
    fn empty_ordered_item_keeps_its_number() {
        let nodes = parse("3. before\n4.\n5. after");
        assert_eq!(parse(&selected_markdown(&nodes, 0..12).unwrap()), nodes);
        assert_eq!(selected_markdown(&nodes, 7..12).unwrap(), "5. after");
    }

    #[test]
    fn preserves_the_original_number_when_skipping_list_items() {
        let nodes = parse("3. first\n4. second\n5. last");
        let copied = selected_markdown(&nodes, "first\n".len().."first\nsecond".len()).unwrap();
        assert_eq!(parse(&copied), parse("4. second"));
    }

    #[test]
    fn copies_nested_items_without_the_unselected_parent_text() {
        let nodes = parse("- [x] parent\n  - [ ] nested");
        let copied = selected_markdown(&nodes, "parent\n".len().."parent\nnested".len()).unwrap();
        assert_eq!(parse(&copied), parse("- [ ] nested"));
    }

    #[test]
    fn full_tasks_keep_their_marker_before_non_paragraph_blocks() {
        for body in ["> done", "# done", "- done", "```sh\n  done\n  ```"] {
            let nodes = parse(&format!("- [x] before\n- [x]\n  {body}\n- [ ] after"));
            let copied = selected_markdown(&nodes, 0.."before\ndone\nafter".len()).unwrap();
            assert_eq!(parse(&copied), nodes, "{copied}");
        }
    }

    #[test]
    fn empty_tasks_are_kept_only_between_selected_items() {
        let nodes = parse("- [x] before\n- [x]\n- [ ]\n- [ ] after");
        let copied = selected_markdown(&nodes, 0..12).unwrap();
        assert_eq!(parse(&copied), nodes, "{copied}");
        assert_eq!(selected_markdown(&nodes, 0..7).unwrap(), "* [x] before");
        assert_eq!(selected_markdown(&nodes, 7..12).unwrap(), "* [ ] after");
    }

    #[test]
    fn a_single_loose_item_needs_no_placeholder() {
        let nodes = parse("- first\n\n- second");
        let copied = selected_markdown(&nodes, 6..12).unwrap();
        assert_eq!(copied, "* second");
        assert_eq!(parse(&selected_markdown(&nodes, 0..12).unwrap()), nodes);
    }

    #[test]
    fn preserves_blank_rows_between_selected_table_rows() {
        let nodes = parse("| A | B |\n|---|---|\n| x | y |\n| | |\n| z | w |");
        let copied = selected_markdown(&nodes, 0.."A\nB\nx\ny\n\n\nz\nw".len()).unwrap();
        assert_eq!(parse(&copied), nodes);
    }

    #[test]
    fn copies_selected_table_cells_without_unselected_cell_text() {
        let nodes = parse("| a | b |\n|---|---|\n| left | right |");
        let copied =
            selected_markdown(&nodes, "a\nb\nleft\n".len().."a\nb\nleft\nright".len()).unwrap();
        assert_eq!(parse(&copied), parse("|  |  |\n|---|---|\n|  | right |"));
    }

    #[test]
    fn copies_a_standalone_picture_as_an_image() {
        let nodes = parse("Before\n\n![A cat](cat.png)\n\nAfter");
        let copied = selected_markdown(&nodes, 0.."Before\nA cat\nAfter".len()).unwrap();
        assert_eq!(parse(&copied), nodes, "{copied}");
        let copied = selected_markdown(&nodes, "Before\nA ".len().."Before\nA cat".len());
        assert_eq!(copied.as_deref(), Some("![A cat](cat.png)"));
    }
}
