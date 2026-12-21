use crate::{Alignment, Block, CodeBlock, Inline, ListItem};
use markstride::{Alignment as A, Event as E, Tag as T};
use senate_core::Mention;
use std::ops::Range;

struct Node<'a> {
    e: E<'a>,
    span: Range<usize>,
    kids: Vec<Node<'a>>,
}
fn read<'a>(
    events: &mut impl Iterator<Item = (E<'a>, Range<usize>)>,
    depth: usize,
) -> Option<Vec<Node<'a>>> {
    let mut result = vec![];
    while let Some((e, span)) = events.next() {
        if matches!(e, E::End) {
            break;
        }
        let kids = if matches!(e, E::Start(_)) {
            // Count open tags, including the innermost paragraph.
            if depth == 64 {
                return None;
            }
            read(events, depth + 1)?
        } else {
            vec![]
        };
        result.push(Node { e, span, kids });
    }
    Some(result)
}
fn inlines(nodes: &[Node], src: &str) -> Vec<Inline> {
    nested(nodes, src, true)
}
fn nested(nodes: &[Node], src: &str, bare: bool) -> Vec<Inline> {
    let mut out = Vec::with_capacity(nodes.len());
    let mut remaining = nodes;
    while let Some((n, rest)) = remaining.split_first() {
        let current = remaining;
        remaining = rest;
        if bare
            && let E::Text(t) = &n.e
            && t.contains("://")
        {
            remaining = &current[expand_prose(current, src, &mut out)..];
            continue;
        }
        let children = || nested(&n.kids, src, bare);
        out.push(match &n.e {
            E::Text(t) | E::Html(t) | E::InlineHtml(t) => Inline::Text(t.to_string()),
            E::Code(t) => Inline::Code(t.to_string()),
            E::HardBreak => Inline::HardBreak,
            E::SoftBreak => Inline::SoftBreak,
            E::Start(T::Strong) => Inline::Strong(children()),
            E::Start(T::Emphasis) => Inline::Emphasis(children()),
            E::Start(T::Strikethrough) => Inline::Strikethrough(children()),
            E::Start(T::Image { .. }) => {
                let mut caption = String::new();
                crate::terminal::plain_inlines(&children(), &mut caption);
                Inline::Text(caption)
            }
            E::Start(T::Link { dest_url, .. }) => {
                let raw = &src[n.span.clone()];
                if raw
                    .find(']')
                    .is_some_and(|i| raw[..=i].parse::<Mention>().is_ok())
                {
                    Inline::Text(raw.into())
                } else {
                    Inline::Link {
                        url: dest_url.to_string(),
                        content: nested(&n.kids, src, false),
                    }
                }
            }
            // An unexpected inline shape should remain inert and visible.
            _ => Inline::Text(src[n.span.clone()].to_owned()),
        });
    }
    out
}
fn text_block(tag: &T, kids: &[Node], src: &str) -> Block {
    let content = inlines(kids, src);
    match tag {
        T::Heading { level, .. } => Block::Heading {
            level: *level,
            content,
        },
        _ => Block::Paragraph(content),
    }
}

fn blocks(mut nodes: &[Node], src: &str) -> Vec<Block> {
    let mut out = vec![];
    while let Some((n, rest)) = nodes.split_first() {
        let cells = |row: &Node| {
            row.kids
                .iter()
                .map(|cell| inlines(&cell.kids, src))
                .collect()
        };
        let kids = &n.kids;
        let b = match &n.e {
            E::Rule => Block::ThematicBreak,
            E::Start(tag @ (T::Heading { .. } | T::Paragraph | T::HtmlBlock)) => {
                text_block(tag, kids, src)
            }
            E::Start(T::BlockQuote) => Block::Quote(blocks(kids, src)),
            E::Start(T::List(start)) => Block::List {
                start: start.map(|v| v as usize),
                tight: !kids
                    .iter()
                    .flat_map(|x| &x.kids)
                    .any(|x| matches!(x.e, E::Start(T::Paragraph))),
                items: kids
                    .iter()
                    .map(|item| {
                        let mut body = &item.kids[..];
                        let mut checked = None;
                        if let Some(Node {
                            e: E::TaskListMarker(v),
                            ..
                        }) = body.first()
                        {
                            checked = Some(*v);
                            body = &body[1..];
                        } else if let Some(Node {
                            // A trailing indented "-" can temporarily turn the first
                            // paragraph into a Setext heading. The leading task marker
                            // still belongs to this item, never to its inline text.
                            e: E::Start(tag @ (T::Paragraph | T::Heading { .. })),
                            kids,
                            ..
                        }) = body.first()
                            && let Some(Node {
                                e: E::TaskListMarker(v),
                                ..
                            }) = kids.first()
                        {
                            let mut parts = vec![text_block(tag, &kids[1..], src)];
                            parts.extend(blocks(&body[1..], src));
                            return ListItem {
                                checked: Some(*v),
                                blocks: parts,
                            };
                        }
                        ListItem {
                            checked,
                            blocks: blocks(body, src),
                        }
                    })
                    .collect(),
            },
            E::Start(T::Table(a)) => Block::Table {
                alignment: a
                    .iter()
                    .map(|a| match a {
                        A::Left => Alignment::Left,
                        A::Right => Alignment::Right,
                        A::Center => Alignment::Center,
                        A::None => Alignment::Default,
                    })
                    .collect(),
                header: kids.first().map(cells).unwrap_or_default(),
                rows: kids.iter().skip(1).map(cells).collect(),
            },
            E::Start(T::CodeBlock(kind)) => Block::Code(CodeBlock {
                fenced: kind.is_some(),
                language: match kind {
                    Some(t) => t.split_whitespace().next().map(String::from),
                    _ => None,
                },
                text: kids
                    .iter()
                    .map(|k| match &k.e {
                        E::Text(t) => t.as_ref(),
                        _ => &src[k.span.clone()],
                    })
                    .collect(),
            }),
            _ => {
                // Tight lists omit the paragraph wrapper.
                let count = nodes
                    .iter()
                    .take_while(|k| {
                        !matches!(
                            k.e,
                            E::Rule
                                | E::Start(
                                    T::List(_)
                                        | T::BlockQuote
                                        | T::CodeBlock(_)
                                        | T::Heading { .. }
                                        | T::Table(_)
                                        | T::Paragraph
                                        | T::HtmlBlock
                                )
                        )
                    })
                    .count();
                let count = count.max(1);
                out.push(Block::Paragraph(inlines(&nodes[..count], src)));
                nodes = &nodes[count..];
                continue;
            }
        };
        out.push(b);
        nodes = rest
    }
    out
}
pub(super) fn convert(block: &markstride::Block, src: &str) -> Option<Block> {
    let Some(tree) = read(&mut block.events(), 0) else {
        // Discard the entire partial tree before the bridge installs this entry.
        // Literal text bypasses link, image and syntax interpretation.
        return None;
    };
    let mut result = blocks(&tree, src);
    if result.len() == 1 {
        result.pop()
    } else {
        None
    }
}

fn expand_prose(current: &[Node], src: &str, out: &mut Vec<Inline>) -> usize {
    let Some((n, rest)) = current.split_first() else {
        return 0;
    };
    // Text events can omit an escape backslash or decode an entity.
    // Only bridge that single-byte gap, never a structural boundary.
    let mut end = n.span.end;
    let mut count = 1;
    for next in rest {
        if !matches!(next.e, E::Text(_))
            || !matches!(src.get(end..next.span.start), Some("" | "\\"))
        {
            break;
        }
        end = next.span.end;
        count += 1;
    }
    let run = &current[..count];

    let mut cursor = n.span.start;
    let mut events = run.iter().peekable();
    for (from, to) in
        super::url::ranges(&src[cursor..end], cursor).chain(std::iter::once((end, end)))
    {
        // Preserve the parser's cooked text outside matched ranges.
        while let Some(event) = events.peek() {
            if event.span.start >= from {
                break;
            }
            let a = cursor.max(event.span.start);
            let b = from.min(event.span.end);
            if a < b {
                let E::Text(text) = &event.e else {
                    events.next();
                    continue;
                };
                let value = if a == event.span.start && b == event.span.end {
                    text.as_ref()
                } else {
                    &src[a..b]
                };
                out.push(Inline::Text(value.into()));
            }
            if event.span.end > from {
                break;
            }
            events.next();
        }
        if from < to {
            let url = &src[from..to];
            out.push(Inline::Link {
                url: url.into(),
                content: vec![Inline::Text(url.into())],
            });
        }
        cursor = to;
    }

    count
}
