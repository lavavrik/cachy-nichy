use anyhow::{Context, Result};
use chrono::NaiveDate;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewsItem {
    pub title: String,
    pub link: String,
    pub date: NaiveDate,
    pub body_text: String,
}

/// Parse the Arch Linux news RSS feed.
pub fn parse_rss(xml: &str) -> Result<Vec<NewsItem>> {
    use quick_xml::Reader;
    use quick_xml::events::Event;

    let mut reader = Reader::from_str(xml);
    let mut items = Vec::new();
    let mut in_item = false;
    let mut field: Option<String> = None;
    let (mut title, mut link, mut desc, mut date) =
        (String::new(), String::new(), String::new(), String::new());
    loop {
        match reader.read_event().context("malformed RSS")? {
            Event::Start(e) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if name == "item" {
                    in_item = true;
                    title.clear();
                    link.clear();
                    desc.clear();
                    date.clear();
                } else if in_item {
                    field = Some(name);
                }
            }
            Event::End(e) => {
                if e.name().as_ref() == b"item" {
                    in_item = false;
                    // An item with an unparseable date is skipped, not fatal.
                    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(date.trim()) {
                        items.push(NewsItem {
                            title: title.trim().to_string(),
                            link: link.trim().to_string(),
                            date: dt.date_naive(),
                            body_text: html_to_text(&desc),
                        });
                    }
                }
                field = None;
            }
            Event::Text(t) => push_text(
                &mut field,
                in_item,
                &mut [&mut title, &mut link, &mut desc, &mut date],
                &t.decode()?,
            ),
            Event::CData(t) => push_text(
                &mut field,
                in_item,
                &mut [&mut title, &mut link, &mut desc, &mut date],
                &t.decode()?,
            ),
            Event::GeneralRef(r) => {
                let name = r.decode()?;
                let s = if let Some(c) = r.resolve_char_ref()? {
                    c.to_string()
                } else if let Some(s) = quick_xml::escape::resolve_predefined_entity(&name) {
                    s.to_string()
                } else {
                    format!("&{name};")
                };
                push_text(
                    &mut field,
                    in_item,
                    &mut [&mut title, &mut link, &mut desc, &mut date],
                    &s,
                );
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(items)
}

fn push_text(field: &mut Option<String>, in_item: bool, bufs: &mut [&mut String; 4], s: &str) {
    if !in_item {
        return;
    }
    let idx = match field.as_deref() {
        Some("title") => 0,
        Some("link") => 1,
        Some("description") => 2,
        Some("pubDate") => 3,
        _ => return,
    };
    bufs[idx].push_str(s);
}

/// Reduce an HTML fragment to plain text; block tags become newlines.
fn html_to_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after = &rest[lt + 1..];
        let Some(gt) = after.find('>') else {
            rest = "";
            break;
        };
        let tag = after[..gt].trim_start_matches('/').trim_end_matches('/');
        let tag = tag
            .split(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        match tag.as_str() {
            "p" | "br" | "div" | "ul" | "ol" | "pre" | "h1" | "h2" | "h3" | "h4" => out.push('\n'),
            "li" if !after.starts_with('/') => out.push_str("\n- "),
            _ => {}
        }
        rest = &after[gt + 1..];
    }
    out.push_str(rest);
    let text = decode_entities(&out);
    // Trim lines, keep at most one blank line between paragraphs.
    let mut result = String::new();
    let mut blank = 0;
    for line in text.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank += 1;
            continue;
        }
        if !result.is_empty() {
            result.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        result.push_str(line.trim_start());
    }
    result
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let decoded = after.find(';').filter(|&e| e <= 10).and_then(|e| {
            let name = &after[..e];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => name.strip_prefix('#').and_then(|n| {
                    match n.strip_prefix(['x', 'X']) {
                        Some(h) => u32::from_str_radix(h, 16).ok(),
                        None => n.parse().ok(),
                    }
                    .and_then(char::from_u32)
                }),
            };
            ch.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &after[e + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

const FEED_URL: &str = "https://archlinux.org/feeds/news/";

/// Download and parse the Arch news feed (15 s timeout).
pub async fn fetch() -> Result<Vec<NewsItem>> {
    tokio::task::spawn_blocking(|| -> Result<Vec<NewsItem>> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .build()
            .into();
        let body = agent
            .get(FEED_URL)
            .call()
            .context("fetching Arch news")?
            .body_mut()
            .read_to_string()
            .context("reading Arch news")?;
        parse_rss(&body)
    })
    .await?
}

/// Items published on or after `last_update_run` (all items if `None`).
pub fn unread(items: &[NewsItem], last_update_run: Option<NaiveDate>) -> Vec<&NewsItem> {
    items
        .iter()
        .filter(|i| last_update_run.is_none_or(|d| i.date >= d))
        .collect()
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '_' | '-')
}

/// True if `rest` (the text right after a match) continues the word. A trailing
/// `. + - _` only continues it when followed by an alphanumeric character.
fn continues_word(rest: &str) -> bool {
    let mut it = rest.chars();
    match it.next() {
        Some(c) if c.is_ascii_alphanumeric() => true,
        Some('+' | '.' | '_' | '-') => it.next().is_some_and(|c| c.is_ascii_alphanumeric()),
        _ => false,
    }
}

/// Items whose title contains `pkg` as a whole word (case-insensitive).
/// Names shorter than 3 characters never match.
pub fn mentions<'a>(items: &'a [NewsItem], pkg: &str) -> Vec<&'a NewsItem> {
    if pkg.chars().count() < 3 {
        return Vec::new();
    }
    let needle = pkg.to_lowercase();
    items
        .iter()
        .filter(|i| {
            let hay = i.title.to_lowercase();
            hay.match_indices(&needle).any(|(s, m)| {
                let before = hay[..s].chars().next_back();
                !before.is_some_and(is_word_char) && !continues_word(&hay[s + m.len()..])
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn item(title: &str, date: NaiveDate) -> NewsItem {
        NewsItem {
            title: title.into(),
            link: String::new(),
            date,
            body_text: String::new(),
        }
    }

    #[test]
    fn parses_fixture_rss() {
        let xml = include_str!("../tests/fixtures/news.xml");
        let items = parse_rss(xml).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(
            items[0].title,
            "Update to php ≥ 8.5.12 and/or php-legacy ≥ 8.3.36 to prevent remote code execution"
        );
        assert_eq!(items[0].date, d(2026, 10, 21));
        assert!(items[0].link.starts_with("https://archlinux.org/news/"));
        assert_eq!(
            items[2].title,
            "Mkinitcpio >=42 requires manual intervention for TPM2-based unlocking of LUKS devices"
        );
        assert_eq!(items[2].date, d(2026, 9, 22));
        // HTML reduced to text, paragraphs kept.
        let body = &items[0].body_text;
        assert!(!body.contains('<') && !body.contains("&lt;"), "{body}");
        assert!(body.contains("php ≥ 8.5.12"));
        assert!(body.contains("\n\n"), "{body:?}");
        assert!(items[2].body_text.contains("`0-7`") || items[2].body_text.contains("0-7"));
    }

    #[test]
    fn bad_date_skips_item_and_unknown_entity_is_kept() {
        let xml = "<rss><channel>\
<item><title>bad</title><link>l</link><description>x</description><pubDate>nope</pubDate></item>\
<item><title>T &foo; U</title><link>l2</link><description>d</description><pubDate>Wed, 21 Oct 2026 13:58:42 +0000</pubDate></item>\
</channel></rss>";
        let items = parse_rss(xml).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "T &foo; U");
    }

    #[test]
    fn unread_since_last_run() {
        let items = vec![item("a", d(2026, 10, 21)), item("b", d(2026, 9, 22))];
        let u = unread(&items, Some(d(2026, 10, 1)));
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].title, "a");
        assert_eq!(unread(&items, Some(d(2026, 10, 21))).len(), 1);
        assert_eq!(unread(&items, None).len(), 2);
    }

    #[test]
    fn mentions_whole_words_only() {
        let items = vec![item(
            "Mesa 25.3 requires manual intervention",
            d(2026, 1, 1),
        )];
        assert_eq!(mentions(&items, "mesa").len(), 1);
        assert_eq!(mentions(&items, "Mesa").len(), 1);
        let other = vec![item("mesamorph is out", d(2026, 1, 1))];
        assert!(mentions(&other, "mesa").is_empty());
        assert!(mentions(&items, "gc").is_empty());
        for t in [
            "This affects mesa.",
            "mesa., really",
            "mesa, and more",
            "(mesa)",
        ] {
            assert_eq!(mentions(&[item(t, d(2026, 1, 1))], "mesa").len(), 1, "{t}");
        }
        for t in ["mesa.bin is new", "mesa-git is new", "libmesa", "mesa_x"] {
            assert!(
                mentions(&[item(t, d(2026, 1, 1))], "mesa").is_empty(),
                "{t}"
            );
        }
        let gc = vec![item("gc gc", d(2026, 1, 1))];
        assert!(mentions(&gc, "gc").is_empty());
    }
}
