//! Senate host adapter for the pinned Markstride source. No resolver or I/O.
//! The Senate host owns permissions, identity, style and resource policy.
use crate::{Block, BlockId, Document, Entry, Inline};
use std::sync::Arc;
mod adapt;
mod url;

/// This is the existing public Document::parse/update seam. Derive positional
/// IDs from source, never from transient parser IDs or rendered display width.
pub(crate) fn document(text: &str) -> Document {
    let source = markstride::Document::new(text);
    let bytes = text.as_bytes();
    let (mut at, mut line, mut bol) = (0, 1, 0);
    let mut blocks = Vec::with_capacity(source.blocks().len());
    for b in source.blocks() {
        let span = b.range();
        while at < span.start {
            if bytes[at] == b'\n' || (bytes[at] == b'\r' && bytes.get(at + 1) != Some(&b'\n')) {
                line += 1;
                bol = at + 1;
            }
            at += 1;
        }
        let body = adapt::convert(b, text).unwrap_or_else(|| {
            // Keep deep or unrepresentable input readable and entirely inert.
            Block::Paragraph(vec![Inline::Text(text[span.clone()].to_owned())])
        });
        blocks.push(Entry {
            id: BlockId {
                line,
                column: span.start - bol + 1,
            },
            // The host counts the source through the last content byte,
            // excluding a final line terminator. Keep code literals intact.
            source_len: text[span].trim_end_matches(['\r', '\n']).len(),
            block: Arc::new(body),
        });
    }
    Document {
        blocks,
        open_fence: source.fences() == markstride::Fences::Open,
    }
}

#[cfg(test)]
mod tasks;
