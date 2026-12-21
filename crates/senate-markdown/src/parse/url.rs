// Absolute source offsets for non-overlapping bare URLs within one prose run.
pub fn ranges(text: &str, base: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut offset = 0;
    std::iter::from_fn(move || {
        let (start, end) = next(&text[offset..])?;
        let result = (base + offset + start, base + offset + end);
        offset += end;
        Some(result)
    })
}

fn invalid_host(host: &str) -> bool {
    host.rsplit('.').take(2).any(|part| part.contains('_'))
}

fn next(text: &str) -> Option<(usize, usize)> {
    for (colon, _) in text.match_indices("://") {
        let start = text[..colon]
            .trim_end_matches(|c: char| c.is_ascii_alphabetic())
            .len();
        if !["http", "https", "ftp"]
            .iter()
            .any(|s| text[start..colon].eq_ignore_ascii_case(s))
        {
            continue;
        }
        let tail = &text[colon + 3..];
        if !tail.starts_with(char::is_alphanumeric) {
            continue;
        }
        // A slash cannot be peeled as terminal punctuation. If the raw
        // host is invalid and a slash follows it in this token, reject
        // before walking the whole path. In a chain of rejected schemes
        // the next :// bounds this lookahead. Without a slash, defer
        // rejection so terminal underscores can still be peeled.
        let host_end = tail
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '<' | '/' | ':' | '?' | '#'))
            .unwrap_or(tail.len());
        if invalid_host(&tail[..host_end])
            && tail[host_end..]
                .bytes()
                .take_while(|b| !b.is_ascii_whitespace() && *b != b'<')
                .any(|b| b == b'/')
        {
            continue;
        }
        let mut path = tail
            .split(|c: char| c.is_ascii_whitespace() || c == '<')
            .next()
            .unwrap_or_default();
        let mut excess = path
            .matches(')')
            .count()
            .saturating_sub(path.matches('(').count());
        loop {
            path = path.trim_end_matches(['?', '!', '.', ',', ':', '*', '_', '~', '\'', '"']);
            if let Some(before) = path.strip_suffix(';') {
                // A trailing named entity belongs to prose. A semicolon inside
                // a query stays part of the raw destination.
                let prefix = before.trim_end_matches(|c: char| c.is_ascii_alphabetic());
                path = if prefix.len() < before.len() {
                    prefix.strip_suffix('&').unwrap_or(before)
                } else {
                    before
                };
                continue;
            }
            if excess == 0 || !path.ends_with(')') {
                break;
            }
            path = &path[..path.len() - 1];
            excess -= 1;
        }
        // Validate the host only after peeling the entire punctuation suffix.
        // An underscore before a path or query still belongs to the host.
        let host = path.split(['/', ':', '?', '#']).next().unwrap_or_default();
        if invalid_host(host) {
            continue;
        }
        return Some((start, colon + 3 + path.len()));
    }
    None
}

#[test]
fn invalid_chain_then_valid() {
    for delim in ["/", ":", "?", "#"] {
        let input = format!(
            "{}https://last.invalid",
            format!("https://a_b{delim}").repeat(2048)
        );
        let hits = ranges(&input, 0)
            .map(|(a, z)| &input[a..z])
            .collect::<Vec<_>>();
        assert_eq!(hits, ["https://last.invalid"]);
    }
    for suffix in ["_!", "_?", "_:", "_! ", "_!<a"] {
        let input = format!("https://a{suffix}");
        assert_eq!(ranges(&input, 0).collect::<Vec<_>>(), [(0, 9)]);
    }
}
