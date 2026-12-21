use crate::{Block, Color, Document, Format, RenderCache, Terminal};

fn render(d: &Document) -> String {
    let mut out = String::new();
    RenderCache::new(Terminal::new(78, Color::None)).render_document(d, Format::Terminal, &mut out);
    out
}

/// These are content assertions. No old-backend oracle.
#[test]
fn task_markers_belong_to_the_item_while_the_heading_is_provisional() {
    for (m, check) in [('x', true), ('X', true), (' ', false)] {
        let mut d = Document::default();
        let prefix = format!("- [{m}] a\n  -");
        for suffix in ["", " child", "", " child\n  - another\n\nnext"] {
            d.update(&format!("{prefix}{suffix}"));
            let Block::List { items, .. } = d.blocks()[0].block.as_ref() else {
                panic!("expected a list")
            };
            assert_eq!(items[0].checked, Some(check));
            let body = render(&d);
            assert!(body.contains(if check { '☑' } else { '☐' }));
            assert!(body.contains('a'));
            assert_eq!(
                body.matches("child").count(),
                usize::from(!suffix.is_empty())
            );
            if suffix.ends_with("next") {
                assert!(body.contains("another") && body.contains("next"))
            }
        }
    }
}
#[test]
fn streaming_nested_tasks_keep_text_and_keep_accepting_input() {
    for m in ['x', ' ', 'X'] {
        let text = format!("> ```rs\n> x\n> ```\n\n- [{m}] hi\n  - nested\n\nnext");
        let mut d = Document::default();
        for (i, c) in text.char_indices() {
            let prefix = &text[..i + c.len_utf8()];
            d.update(prefix);
            let body = render(&d);
            for word in ["hi", "nested", "next"] {
                if prefix.contains(word) {
                    assert_eq!(body.matches(word).count(), 1, "{prefix:?} {body:?}");
                }
            }
        }
        let full = render(&Document::parse(&text));
        assert_eq!(render(&d), full);
        assert!(full.contains(if m == ' ' { '☐' } else { '☑' }));
    }
}
#[test]
fn literals_and_open_fences_survive_until_closed() {
    let mut d = Document::parse("> ~~~rs\n> [x]: /inside\n");
    assert!(d.has_open_fence());
    d.update("> ~~~rs\n> [x]: /inside\n> ~~~");
    assert!(!d.has_open_fence());
    let Block::Quote(body) = d.blocks()[0].block.as_ref() else {
        panic!("quote")
    };
    let Block::Code(code) = &body[0] else {
        panic!("code")
    };
    assert_eq!(code.text, "[x]: /inside\n");
}
