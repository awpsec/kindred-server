//! Repair accidental search links in generated mail before review. Never visit
//! a link or infer a protocol for an address typed as plain text.
use reqwest::Url;
use serde_json::Value;
use std::{
    net::{IpAddr, SocketAddr},
    ops::Range,
};

/// Only message bodies are eligible. Do not walk arbitrary JSON (in particular
/// attachment content, recipient records, and provider-specific metadata).
pub fn clean_input(input: &mut Value) -> bool {
    fn body(value: &mut Value, html: bool) -> bool {
        if let Value::String(text) = value {
            if let Some(fixed) = clean(text, html) {
                *text = fixed;
                return true;
            }
        }
        false
    }
    fn envelope(value: &mut Value) -> bool {
        let mut changed = false;
        for &key in crate::connector_edits::EMAIL_BODY_KEYS.iter() {
            let html = crate::connector_edits::html_body(value, key);
            if let Some(field) = value.get_mut(key) {
                changed |= body(field, html);
            }
        }
        if let Some(graph) = value.get_mut("body") {
            let html = graph["contentType"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("html"));
            if let Some(content) = graph.get_mut("content") {
                changed |= body(content, html);
            }
        }
        changed
    }
    let mut changed = envelope(input);
    if let Some(message) = input.get_mut("message").filter(|m| m.is_object()) {
        changed |= envelope(message);
    }
    changed
}

/// A remote draft is immutable locally. Flag it for correction at the source.
pub fn needs_review(body: &str) -> bool {
    clean(body, false).is_some()
}

const SEARCH: &str = "google.com/search?";

enum Target {
    Address(String),
    Web(String),
    Host(String),
}

/// A search is only a candidate if its *entire* search term is one address.
/// Decode the outer query once, preserving the target's own URL encoding.
fn target(link: &str) -> Option<Target> {
    let link = link.replace("&amp;", "&");
    let link = if link.split_once('?')?.0.contains("://") {
        link
    } else {
        format!("https://{}", link.trim_start_matches("//"))
    };
    let url = Url::parse(&link).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !matches!(url.host_str(), Some("google.com" | "www.google.com"))
        || url.path() != "/search"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let mut terms = url
        .query_pairs()
        .filter(|(key, _)| key == "q" || key.is_empty());
    let (key, value) = terms.next()?;
    if terms.next().is_some() {
        return None;
    }
    // Some generated links have ?=<address>?=<noise> or ?q=<ip>?=<noise>.
    let literal = value
        .split_once("?=")
        .map_or(value.as_ref(), |(address, _)| address);
    if literal.parse::<IpAddr>().is_ok() || literal.parse::<SocketAddr>().is_ok() {
        return Some(Target::Address(literal.to_owned()));
    }
    let value = if key.is_empty() {
        literal
    } else {
        value.as_ref()
    };
    if value.contains(['<', '>', '"', '\'', '\\', '(', ')', '\x60'])
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        // A bare DNS name is ambiguous (e.g. a filename). Only unwrap it
        // where the visible link label exactly repeats the term.
        let host = value.split(['/', '?', '#']).next()?;
        if !host.contains('.')
            || !host.split('.').all(|part| {
                !part.is_empty()
                    && !part.starts_with('-')
                    && !part.ends_with('-')
                    && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return None;
        }
        return Some(Target::Host(value.to_owned()));
    };
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        || rest.starts_with('/')
    {
        return None;
    }
    let direct = Url::parse(value).ok()?;
    if direct.host_str().is_none()
        || !direct.username().is_empty()
        || direct.password().is_some()
        || value.to_ascii_lowercase().contains(SEARCH)
    {
        return None;
    }
    Some(Target::Web(value.to_owned()))
}

// Keep text and attributes separate, even when an unrelated attribute
// contains a quoted ">" or something resembling an href.
fn tags(lower: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut cursor = 0;
    std::iter::from_fn(move || {
        loop {
            let open = cursor + lower[cursor..].find('<')?;
            cursor = open + 1;
            let rest = &lower[cursor..];
            if rest.starts_with("https://")
                || rest.starts_with("http://")
                || !rest
                    .starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'))
            {
                continue;
            }
            let mut quote = None;
            for (i, c) in rest.char_indices() {
                match (quote, c) {
                    (None, '>') => {
                        cursor += i + 1;
                        return Some(open..cursor);
                    }
                    (None, '"' | '\'') => quote = Some(c),
                    (Some(q), _) if c == q => quote = None,
                    _ => (),
                }
            }
            cursor = lower.len();
            return Some(open..cursor);
        }
    })
}

fn anchor(
    lower: &str,
    tag: &Range<usize>,
    link: &Range<usize>,
) -> Option<(Range<usize>, Range<usize>)> {
    let attrs = lower[tag.start..link.start].strip_prefix("<a")?;
    if !attrs.starts_with(char::is_whitespace) {
        return None;
    }
    let quote = attrs.chars().last().filter(|c| matches!(c, '"' | '\''))?;
    let before = attrs
        .strip_suffix(quote)?
        .trim_end()
        .strip_suffix('=')?
        .trim_end()
        .strip_suffix("href")?;
    if !before.ends_with(char::is_whitespace) || !lower[link.end..].starts_with(quote) {
        return None;
    }
    // Check that "href" is outside all previous quoted attribute values.
    let mut quoted = None;
    for c in before.chars() {
        if quoted == Some(c) {
            quoted = None;
        } else if quoted.is_none() && matches!(c, '"' | '\'') {
            quoted = Some(c);
        }
    }
    if quoted.is_some() {
        return None;
    }
    let close = tag.end + lower[tag.end..].find("</a>")?;
    if lower[tag.end..close].contains("<a ") {
        return None;
    }
    Some((tag.start..close + 4, tag.end..close))
}

fn clean(text: &str, html: bool) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let mut tags = tags(&lower).peekable();
    let mut out = String::new();
    let mut copied = 0;
    for (host, _) in lower.match_indices(SEARCH) {
        if host < copied {
            continue;
        }
        let before = &lower[..host];
        let before = before.strip_suffix("www.").unwrap_or(before);
        let before = before
            .strip_suffix("https://")
            .or_else(|| before.strip_suffix("http://"))
            .or_else(|| before.strip_suffix("//"))
            .unwrap_or(before);
        let start = before.len();
        if start < copied {
            continue;
        }
        let token = text[start..]
            .split(|c: char| c.is_whitespace() || "<>\"'\x60".contains(c))
            .next()?
            .trim_end_matches(['.', ',', ';', '!', ')', ']', '}']);
        let end = start + token.len();
        let mut range = start..end;
        while tags.peek().is_some_and(|r| r.end <= start) {
            tags.next();
        }
        let mut as_html = html;
        let mut label = None;
        if let Some(tag) = tags.peek().filter(|r| r.contains(&start)) {
            let Some(anchor) = anchor(&lower, tag, &range) else {
                continue;
            };
            as_html = true;
            label = Some(anchor);
        } else if let Some(prefix) = before.strip_suffix("](") {
            let Some(open) = prefix.rfind('[') else {
                continue;
            };
            if prefix[..open].ends_with('!') || !text[end..].starts_with(')') {
                continue;
            }
            label = Some((open..end + 1, open + 1..prefix.len()));
        } else {
            let boundary = before.trim_end_matches(['(', '[', '{', '"', '\'', '<']);
            if !boundary.is_empty()
                && !boundary.ends_with(char::is_whitespace)
                && !boundary.ends_with('>')
            {
                continue;
            }
        }
        if label
            .as_ref()
            .is_some_and(|(whole, _)| whole.start < copied)
        {
            continue;
        }
        let replacement = match target(token) {
            Some(Target::Web(url)) => {
                let direct = if as_html {
                    url.replace('&', "&amp;")
                } else {
                    url
                };
                if let Some((whole, visible)) = label.filter(|(_, v)| &text[v.clone()] == token) {
                    range = whole;
                    let (first, second) = if visible.start < start {
                        (visible, start..end)
                    } else {
                        (start..end, visible)
                    };
                    format!(
                        "{}{}{}{}{}",
                        &text[range.start..first.start],
                        direct,
                        &text[first.end..second.start],
                        direct,
                        &text[second.end..range.end]
                    )
                } else {
                    direct
                }
            }
            Some(Target::Host(host)) => {
                let Some((whole, visible)) = label else {
                    continue;
                };
                let caption = &text[visible];
                if caption.trim().replace("&amp;", "&") != host {
                    continue;
                }
                range = whole;
                caption.to_owned()
            }
            Some(Target::Address(address)) => {
                if let Some((whole, visible)) = label {
                    range = whole;
                    let caption = &text[visible.clone()];
                    if caption.is_empty() || lower[visible].contains(SEARCH) {
                        address
                    } else if caption.contains(&address) {
                        caption.to_owned()
                    } else {
                        format!("{caption} ({address})")
                    }
                } else {
                    if start > copied && before.ends_with('<') && text[end..].starts_with('>') {
                        range = start - 1..end + 1;
                    }
                    address
                }
            }
            None => continue,
        };
        out.push_str(&text[copied..range.start]);
        out.push_str(&replacement);
        copied = range.end;
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&text[copied..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accidental_ip_links_become_literals_in_all_body_alternatives() {
        let wrapper = "https://www.google.com/search?client=mail&q=10.0.0.1&sourceid=abc";
        let mut mail = json!({
            "to":"reader@example.org",
            "subject":wrapper,
            "body_text": format!("🔎 Check {wrapper}, then google.com/search?=10.0.0.1?=aiuih1289jnd1."),
            "htmlBody": format!("<p><A class=\"hint\" HREF = '{}'><b>10.0.0.1</b></A></p>", wrapper.replace('&', "&amp;")),
            "attachments": [{"name":"logo.png","content":wrapper}],
            "metadata":{"body":wrapper}
        });
        assert!(needs_review(mail["htmlBody"].as_str().unwrap()));
        assert!(clean_input(&mut mail));
        assert_eq!(mail["body_text"], "🔎 Check 10.0.0.1, then 10.0.0.1.");
        assert_eq!(mail["htmlBody"], "<p><b>10.0.0.1</b></p>");
        assert_eq!(mail["subject"], wrapper);
        assert_eq!(mail["attachments"][0]["content"], wrapper);
        assert_eq!(mail["metadata"]["body"], wrapper);
        assert!(!clean_input(&mut mail));
        assert!(!needs_review(mail["htmlBody"].as_str().unwrap()));
    }

    #[test]
    fn restores_graph_links_without_losing_query_or_double_decoding() {
        let wrapper = "https://google.com/search?q=https%3A%2F%2Fexample.org%2Fview%3Fx%3D1%26v%3DA%252FB&amp;ved=tracking";
        let mut mail = json!({"message":{
            "body":{"contentType":"HTML","content": format!("<a href=\"{wrapper}\" title=\"View\">Report</a>")},
            "attachments":[{"content":wrapper}]
        }});
        assert!(clean_input(&mut mail));
        assert_eq!(
            mail["message"]["body"]["content"],
            "<a href=\"https://example.org/view?x=1&amp;v=A%2FB\" title=\"View\">Report</a>"
        );
        assert_eq!(mail["message"]["attachments"][0]["content"], wrapper);
        assert!(!clean_input(&mut mail));
    }

    #[test]
    fn markdown_autolinks_and_plain_text() {
        let mut mail = json!({
            "body": "[10.0.0.1](https://www.google.com/search?q=10.0.0.1) and [details](https://google.com/search?q=https://example.org/info).",
            "message": "<http://google.com/search?q=2001%3Adb8%3A%3A1> or https://www.google.com/search?q=192.0.2.1:443",
            "plaintextBody":"google.com/search?q=https://example.org/doc&source=foo"
        });
        assert!(clean_input(&mut mail));
        assert_eq!(
            mail["body"],
            "10.0.0.1 and [details](https://example.org/info)."
        );
        assert_eq!(mail["message"], "2001:db8::1 or 192.0.2.1:443");
        assert_eq!(mail["plaintextBody"], "https://example.org/doc");
    }

    #[test]
    fn unwraps_exact_host_labels_and_noisy_ip_queries() {
        let mut mail = json!({
            "body":"[reports.example.org/files](https://www.google.com/search?q=reports.example.org%2Ffiles) or google.com/search?q=10.0.0.1?=junk",
            "body_html":"<a href='https://www.google.com/search?q=reports.example.org'>reports.example.org</a>",
            "html_body":"<a href='https://google.com/search?q=https://example.org/report'>https://google.com/search?q=https://example.org/report</a>",
        });
        assert!(clean_input(&mut mail));
        assert_eq!(mail["body"], "reports.example.org/files or 10.0.0.1");
        assert_eq!(mail["body_html"], "reports.example.org");
        assert_eq!(
            mail["html_body"],
            "<a href='https://example.org/report'>https://example.org/report</a>"
        );
    }

    #[test]
    fn leaves_searches_files_unrelated_hosts_and_untrusted_values_unchanged() {
        for original in [
            "https://www.google.com/search?q=10.0.0.1+help",
            "https://www.google.com/search?q=site%3Aexample.org",
            "https://www.google.com/search?q=release.pdf",
            "https://example.org/?url=(https://google.com/search?q=10.0.0.1)",
            "https://www.google.com/search?q=example.org",
            "[search](https://www.google.com/search?q=example.org)",
            r#"<a title="see > https://google.com/search?q=10.0.0.1" href="https://example.org/">text</a>"#,
            r#"<a data-label="try href='https://google.com/search?q=10.0.0.1'">text</a>"#,
            r#"<a data-href="https://google.com/search?q=10.0.0.1">text</a>"#,
            "https://www.google.com/search?q=10.0.0.1&q=another",
            "https://www.google.com/url?q=https://example.org/",
            "https://www.google.com/search?q=foo%40example.org",
            "https://notgoogle.com/search?q=10.0.0.1",
            "https://example.org/google.com/search?q=10.0.0.1",
            "https://example.org/?redirect=https://www.google.com/search?q=10.0.0.1",
            "https://google.com/search?q=javascript%3Aalert(1)",
            "https://google.com/search?q=file%3A%2F%2F%2Ftmp%2Fdoc",
            "https://google.com/search?q=https%3A%2F%2Fname%40example.org",
            "https://google.com/search?q=https://example.org/%22bad",
            "https://google.com/search?q=https://example.org/%0D%0A",
            "https://example.org/?q=10.0.0.1 and 10.0.0.1",
            "<img src=\"https://www.google.com/search?q=10.0.0.1\">",
            "![Image](https://www.google.com/search?q=10.0.0.1)",
        ] {
            let mut mail = json!({"body":original});
            assert!(!needs_review(original), "{original}");
            assert!(!clean_input(&mut mail), "{original}");
            assert_eq!(mail["body"], original);
        }
    }
}
