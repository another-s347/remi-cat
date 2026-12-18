//! Native mention handling; never infer a recipient from a plain name.
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// Plain prose mentions are invalid IM output, even when a name is known.
/// Code is literal content; email addresses are not recipient mentions.
pub(super) fn has_plain_mentions(text: &str) -> bool {
    let mut code_depth = 0usize;
    let mut mention_link = false;
    let mut prose = String::new();
    for event in Parser::new_ext(text, Options::all()) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => code_depth += 1,
            Event::End(TagEnd::CodeBlock) => {
                code_depth = code_depth.saturating_sub(1);
                prose.push(' ');
            }
            Event::Start(Tag::Link { dest_url, .. }) if dest_url.starts_with("remi-mention:") => {
                mention_link = true;
                if prose.ends_with('@') {
                    prose.pop();
                }
                prose.push(' ');
            }
            Event::End(TagEnd::Link) => mention_link = false,
            Event::Text(value) if code_depth == 0 && !mention_link => prose.push_str(&value),
            Event::Code(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::End(TagEnd::Paragraph) => prose.push(' '),
            _ => {}
        }
    }
    // Inspect visible prose, so emphasis or escaping cannot disguise a bare mention.
    prose.match_indices('@').any(|(start, _)| {
        let previous = prose[..start].chars().next_back();
        let next = prose[start + 1..].chars().next();
        !previous.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/'))
            && next.is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_mentions_are_forbidden_without_resolving_names() {
        for text in [
            "@Alice 请查收",
            "@未知用户",
            "你好，@张三",
            "你好@张三",
            "@**Alice**",
            "@all",
            "@所有人",
            r"\@Alice",
            "> @Alice",
            "[联系 @Alice](https://example.test)",
        ] {
            assert!(has_plain_mentions(text), "{text}");
        }
    }

    #[test]
    fn structured_mentions_code_and_email_are_allowed() {
        for text in [
            "@[Alice](remi-mention:u0)",
            "@[所有人](remi-mention:all)",
            "`@Alice`",
            "```text\n@张三\n```",
            "alice@example.com",
            "https://example.test/@Alice",
        ] {
            assert!(!has_plain_mentions(text), "{text}");
        }
    }
}
