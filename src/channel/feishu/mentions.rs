//! Only authorized structured references may produce native notifications.
pub(super) fn inert_mentions(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for (i, part) in text.split('<').enumerate() {
        if i != 0 {
            let tag = part.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("at"))
                && part[2..].starts_with(char::is_whitespace);
            safe.push_str(if tag { "&lt;" } else { "<" });
        }
        safe.push_str(part);
    }
    safe
}
