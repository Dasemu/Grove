//! Markdown (READMEs, pull request and issue bodies, comments) to display lines.
//!
//! The GUI renders with [`NO_WRAP`] and lets each prose line wrap to the available width
//! (`MdText` in `forge.slint` sizes itself from the wrapped text); `wrap` stays for callers that
//! need a fixed column. Inline styling (bold, italics, links) is flattened; block structure
//! (headings, lists, quotes, code, rules) is kept as the line `kind`.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// No wrapping here: the UI wraps prose to its width (`MdText`).
pub const NO_WRAP: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// `h1`, `h2`, `h3`, `p`, `li`, `quote`, `code`, `hr`, `gap`.
    pub kind: &'static str,
    pub text: String,
}

fn line(kind: &'static str, text: impl Into<String>) -> Line {
    Line {
        kind,
        text: text.into(),
    }
}

/// Greedy word wrap at `width` characters; words longer than `width` are cut.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(10);
    let mut out = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let mut word = word.to_string();
        while word.chars().count() > width {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            let head: String = word.chars().take(width).collect();
            word = word.chars().skip(width).collect();
            out.push(head);
        }
        let need = cur.chars().count() + usize::from(!cur.is_empty()) + word.chars().count();
        if need > width && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(&word);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Renders `src` into display lines wrapped at `width`.
pub fn render(src: &str, width: usize) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    let mut buf = String::new();
    // What the text being collected becomes when its block ends.
    let mut kind: &'static str = "p";
    let mut list_depth: Vec<Option<u64>> = Vec::new();
    // Per open list item: whether its bullet was already printed (before a nested list).
    let mut item_done: Vec<bool> = Vec::new();
    let mut quote = 0usize;
    let mut in_code = false;
    let mut code = String::new();
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;

    let flush = |out: &mut Vec<Line>, buf: &mut String, kind: &'static str, prefix: &str| {
        let text = buf.trim().to_string();
        buf.clear();
        if text.is_empty() {
            return;
        }
        let w = width.saturating_sub(prefix.chars().count());
        for (i, l) in wrap(&text, w).into_iter().enumerate() {
            let p = if i == 0 {
                prefix.to_string()
            } else {
                " ".repeat(prefix.chars().count())
            };
            out.push(line(kind, format!("{p}{l}")));
        }
    };
    let gap = |out: &mut Vec<Line>| {
        if out.last().is_some_and(|l| l.kind != "gap") {
            out.push(line("gap", ""));
        }
    };

    for ev in Parser::new_ext(src, opts) {
        match ev {
            Event::Start(Tag::Heading { level, .. }) => {
                gap(&mut out);
                kind = match level {
                    HeadingLevel::H1 => "h1",
                    HeadingLevel::H2 => "h2",
                    _ => "h3",
                };
            }
            Event::End(TagEnd::Heading(_)) => {
                flush(&mut out, &mut buf, kind, "");
                kind = "p";
            }
            Event::Start(Tag::Paragraph) => {
                if list_depth.is_empty() && quote == 0 {
                    gap(&mut out);
                }
            }
            Event::End(TagEnd::Paragraph) => {
                if list_depth.is_empty() {
                    let (k, p) = if quote > 0 {
                        ("quote", "│ ")
                    } else {
                        ("p", "")
                    };
                    flush(&mut out, &mut buf, k, p);
                } else {
                    buf.push(' ');
                }
            }
            Event::Start(Tag::List(first)) => {
                if list_depth.is_empty() {
                    gap(&mut out);
                } else if item_done.last() == Some(&false) {
                    // A nested list ends the parent item's text: print it with its bullet.
                    let indent = "  ".repeat(list_depth.len() - 1);
                    let b = bullet(&mut list_depth);
                    flush(&mut out, &mut buf, "li", &format!("{indent}{b}"));
                    if let Some(d) = item_done.last_mut() {
                        *d = true;
                    }
                }
                list_depth.push(first);
            }
            Event::End(TagEnd::List(_)) => {
                list_depth.pop();
            }
            Event::Start(Tag::Item) => {
                buf.clear();
                item_done.push(false);
            }
            Event::End(TagEnd::Item) => {
                let depth = list_depth.len().max(1);
                let indent = "  ".repeat(depth - 1);
                if item_done.pop() == Some(true) {
                    flush(&mut out, &mut buf, "li", &format!("{indent}  "));
                } else {
                    let b = bullet(&mut list_depth);
                    flush(&mut out, &mut buf, "li", &format!("{indent}{b}"));
                }
            }
            Event::TaskListMarker(done) => buf.push_str(if done { "[x] " } else { "[ ] " }),
            Event::Start(Tag::BlockQuote(_)) => {
                gap(&mut out);
                quote += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                quote = quote.saturating_sub(1);
            }
            Event::Start(Tag::CodeBlock(k)) => {
                gap(&mut out);
                in_code = true;
                code.clear();
                if let CodeBlockKind::Fenced(lang) = k
                    && !lang.is_empty()
                {
                    out.push(line("code", format!("── {lang}")));
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code = false;
                for l in code.trim_end_matches('\n').lines() {
                    out.push(line("code", l.replace('\t', "    ")));
                }
                code.clear();
            }
            Event::Start(Tag::Table(_)) => gap(&mut out),
            Event::End(TagEnd::TableRow) | Event::End(TagEnd::TableHead) => {
                let row = buf.trim().trim_end_matches('|').trim().to_string();
                buf.clear();
                out.push(line("code", row));
            }
            Event::End(TagEnd::TableCell) => buf.push_str(" | "),
            Event::Rule => {
                gap(&mut out);
                out.push(line("hr", ""));
            }
            Event::Text(t) => {
                if in_code {
                    code.push_str(&t);
                } else {
                    buf.push_str(&t);
                }
            }
            Event::Code(t) => {
                buf.push('`');
                buf.push_str(&t);
                buf.push('`');
            }
            Event::SoftBreak => buf.push(' '),
            Event::HardBreak => {
                let (k, p) = if quote > 0 {
                    ("quote", "│ ")
                } else {
                    ("p", "")
                };
                if list_depth.is_empty() {
                    flush(&mut out, &mut buf, k, p);
                } else {
                    buf.push(' ');
                }
            }
            Event::Html(h) | Event::InlineHtml(h) => {
                // Shown as text, minus the tags (`<br>`, `<img>`, details blocks...).
                let stripped = strip_tags(&h);
                if !stripped.trim().is_empty() {
                    buf.push_str(&stripped);
                }
            }
            Event::FootnoteReference(r) => buf.push_str(&format!("[{r}]")),
            Event::Start(Tag::Image { dest_url, .. }) => {
                buf.push_str(&format!("[image: {dest_url}] "));
            }
            _ => {}
        }
    }
    flush(&mut out, &mut buf, "p", "");
    while out.first().is_some_and(|l| l.kind == "gap") {
        out.remove(0);
    }
    while out.last().is_some_and(|l| l.kind == "gap") {
        out.pop();
    }
    out
}

/// The next bullet of the innermost list (`• ` or `N. `).
fn bullet(lists: &mut [Option<u64>]) -> String {
    match lists.last_mut() {
        Some(Some(n)) => {
            let b = format!("{n}. ");
            *n += 1;
            b
        }
        _ => "• ".to_string(),
    }
}

fn strip_tags(h: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in h.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(v: &[Line]) -> Vec<&str> {
        v.iter().map(|l| l.kind).collect()
    }

    #[test]
    fn headings_paragraphs_lists_and_code_become_lines() {
        let md = "# Title\n\nSome **bold** text.\n\n- one\n- two\n\n```rust\nfn x() {}\n```\n";
        let l = render(md, 80);
        assert_eq!(
            kinds(&l),
            ["h1", "gap", "p", "gap", "li", "li", "gap", "code", "code"]
        );
        assert_eq!(l[2].text, "Some bold text.");
        assert_eq!(l[4].text, "• one");
        assert_eq!(l[8].text, "fn x() {}");
    }

    #[test]
    fn long_paragraphs_wrap_at_the_column() {
        let l = render(&"word ".repeat(50), 20);
        assert!(l.len() > 5);
        assert!(l.iter().all(|x| x.text.chars().count() <= 20));
    }

    #[test]
    fn ordered_lists_count_and_nested_items_indent() {
        let l = render("1. a\n2. b\n   - c\n", 80);
        let texts: Vec<&str> = l.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(texts, ["1. a", "2. b", "  • c"]);
    }
}
