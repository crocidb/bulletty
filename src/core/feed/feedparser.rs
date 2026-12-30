use std::path::PathBuf;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use color_eyre::eyre::{bail, eyre};
use html2md_bulletty::parse_html;
use regex::Regex;
use reqwest::{
    Client, StatusCode,
    blocking::Client as BlockingClient,
    header::{ETAG, HeaderMap, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED},
};
use roxmltree::Node;
use slug::slugify;
use tracing::error;
use url::Url;

use crate::core::{
    feed::{feedentry::FeedEntry, feedutils, html},
    library::feeditem::{FeedItem, FeedSource},
};

const FALLBACK_TITLE_LEN: usize = 50;

#[derive(Debug)]
pub enum FeedFetch {
    Modified {
        entries: Vec<FeedEntry>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    NotModified {
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

fn response_validators(headers: &HeaderMap) -> (Option<String>, Option<String>) {
    let etag = headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let last_modified = headers
        .get(LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);

    (etag, last_modified)
}

pub fn get_feed_with_data(
    library_dir: &str,
    source: &FeedSource,
) -> color_eyre::Result<(FeedItem, String)> {
    match source {
        FeedSource::Url { url } => {
            let client = BlockingClient::builder()
                .user_agent(format!("bulletty/{}", env!("CARGO_PKG_VERSION")))
                .build()?;

            let parsed_url = Url::parse(&url)?;

            let response = client
                .get(parsed_url.clone())
                .send()
                .map_err(|err| eyre!("Could not request feed URL \"{url}\": {err}"))?;

            if !response.status().is_success() {
                return Err(eyre!(
                    "Request to \"{}\" returned status code {:?}",
                    url,
                    response.status()
                ));
            }

            let (etag, last_modified) = response_validators(response.headers());
            let body = response.text()?.trim().to_string();

            // If the response is HTML try to follow metadata feed links
            if html::is_html(&body) {
                let link_parser = match html::LinkParser::new(&body, &parsed_url) {
                    Ok(p) => p,
                    Err(html::ParseError::TooLarge) => {
                        bail!("HTML page at \"{}\" is too large to parse", url);
                    }
                };

                return link_parser
                    .into_iter()
                    .take(3)
                    .find_map(|feed_url| {
                        get_feed_with_data(library_dir, &FeedSource::Url { url: feed_url }).ok()
                    })
                    .ok_or_else(|| eyre!("No embedded RSS/Atom feed links found at \"{url}\""));
            }

            let mut feed = parse(&body, source.clone())?;
            feed.etag = etag;
            feed.last_modified = last_modified;

            Ok((feed, body))
        }
        FeedSource::Command { cmd } => {
            let cmd = process_command_feed_placeholders(library_dir, &cmd);
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .output()?;
            if !output.status.success() {
                bail!("Command \"{}\" failed with status {}", cmd, output.status);
            }

            let output_str = String::from_utf8(output.stdout)?;
            let feed = parse(&output_str, source.clone())?;
            Ok((feed, output_str))
        }
    }
}

pub fn get_feed(library_dir: &str, source: &FeedSource) -> color_eyre::Result<FeedItem> {
    let (feeditem, _) = get_feed_with_data(library_dir, source)?;
    Ok(feeditem)
}

fn extract_title(node: &Node) -> String {
    let title = node
        .descendants()
        .find(|t| t.tag_name().name() == "title")
        .and_then(|t| {
            let text = t.text()?;
            if t.attribute("type") == Some("html") {
                Some(parse_html(text))
            } else {
                Some(text.to_string())
            }
        })
        .map(|s| feedutils::normalize_and_truncate(s, 256))
        .unwrap_or_default();

    if !title.is_empty() {
        return title;
    }

    let (description, _) = get_description_content(node);
    feedutils::normalize_and_truncate(&description, FALLBACK_TITLE_LEN)
}

fn parse(doc: &str, source: FeedSource) -> color_eyre::Result<FeedItem> {
    let mut feed = FeedItem::default();

    let doc = roxmltree::Document::parse(doc)?;
    let feed_tag = doc.root();

    feed.title = extract_title(&feed_tag);

    feed.description = feed_tag
        .descendants()
        .find(|t| t.tag_name().name() == "description" || t.tag_name().name() == "subtitle")
        .and_then(|t| t.text())
        .unwrap_or(&feed.title)
        .to_string();

    feed.url = feed_tag
        .descendants()
        .find(|t| t.tag_name().name() == "link")
        .and_then(|t| {
            if t.text().is_none() {
                t.attribute("href")
            } else {
                t.text()
            }
        })
        .unwrap_or_else(|| match &source {
            FeedSource::Url { url } => url,
            FeedSource::Command { .. } => "",
        })
        .to_string();

    feed.source = source;

    if let Some(author_tag) = feed_tag
        .descendants()
        .find(|t| t.tag_name().name() == "author")
    {
        if let Some(nametag) = author_tag
            .descendants()
            .find(|t| t.tag_name().name() == "name")
            .and_then(|t| t.text())
        {
            feed.author = String::from(nametag);
        } else if let Some(text) = author_tag.text() {
            feed.author = String::from(text);
        } else {
            feed.author = feed.title.to_string();
        }
    } else {
        feed.author = feed.title.to_string();
    }

    feed.slug = slugify(&feed.title);

    Ok(feed)
}

pub async fn get_feed_entries(
    client: &Client,
    library_dir: &str,
    feed: &FeedItem,
) -> color_eyre::Result<FeedFetch> {
    match &feed.source {
        FeedSource::Url { url } => {
            let mut request = client.get(url);

            if let Some(etag) = &feed.etag {
                request = request.header(IF_NONE_MATCH, etag);
            }
            if let Some(last_modified) = &feed.last_modified {
                request = request.header(IF_MODIFIED_SINCE, last_modified);
            }

            let response = request.send().await?;
            let status = response.status();
            let (etag, last_modified) = response_validators(response.headers());

            if status == StatusCode::NOT_MODIFIED {
                return Ok(FeedFetch::NotModified {
                    etag: etag.or_else(|| feed.etag.clone()),
                    last_modified: last_modified.or_else(|| feed.last_modified.clone()),
                });
            }

            if !status.is_success() {
                return Err(eyre!(
                    "Request to \"{}\" returned status code {:?}",
                    url,
                    status
                ));
            }

            let body = response.text().await?.trim().to_string();
            let entries = get_feed_entries_doc(&body, &feed.author)?;
            Ok(FeedFetch::Modified {
                entries,
                etag,
                last_modified,
            })
        }
        FeedSource::Command { cmd } => {
            let cmd = process_command_feed_placeholders(library_dir, &cmd);
            let output = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .output()
                .await?;
            if !output.status.success() {
                bail!("Command \"{}\" failed with status {}", cmd, output.status);
            }

            let output_str = String::from_utf8(output.stdout)?;

            let entries = get_feed_entries_doc(&output_str, &feed.author)?;
            Ok(FeedFetch::Modified {
                entries,
                etag: None,
                last_modified: None,
            })
        }
    }
}

pub fn get_feed_entries_doc(
    doctxt: &str,
    defaultauthor: &str,
) -> color_eyre::Result<Vec<FeedEntry>> {
    let doc = roxmltree::Document::parse(doctxt)?;

    let feed_tag = doc.root();

    let mut feedentries = Vec::<FeedEntry>::new();

    for entry in feed_tag
        .descendants()
        .filter(|t| t.tag_name().name() == "item" || t.tag_name().name() == "entry")
    {
        let (desc, content) = get_description_content(&entry);

        // date extraction
        let datestr = entry
            .descendants()
            .find(|t| {
                t.tag_name().name() == "published"
                    || t.tag_name().name() == "updated"
                    || t.tag_name().name() == "date"
                    || t.tag_name().name() == "pubDate"
            })
            .and_then(|t| t.text())
            .unwrap_or("1990-09-19")
            .to_string();

        // author extraction
        let entryauthor: String = if let Some(author_tag) = entry
            .descendants()
            .find(|t| t.tag_name().name() == "author" || t.tag_name().name() == "creator")
        {
            if let Some(nametag) = author_tag
                .descendants()
                .find(|t| t.tag_name().name() == "name")
                .and_then(|t| t.text())
            {
                String::from(nametag)
            } else if let Some(text) = author_tag.text() {
                String::from(text)
            } else {
                defaultauthor.to_string()
            }
        } else {
            defaultauthor.to_string()
        };

        // url extraction. Atom entries can list other links first (Blogger puts the
        // comments feed before the post), so prefer a link that is rel="alternate" or
        // has no rel, and fall back to any link.
        let find_url = |any_link: bool| {
            entry.descendants().find(|t| {
                if t.tag_name().name() == "id"
                    && let Some(text) = t.text()
                    && let Ok(url) = Url::parse(text)
                    && (url.scheme() == "http" || url.scheme() == "https")
                {
                    return true;
                }

                if t.tag_name().name() == "enclosure"
                    && let Some(text) = t.attribute("url")
                    && let Ok(url) = Url::parse(text)
                    && (url.scheme() == "http" || url.scheme() == "https")
                {
                    return true;
                }

                t.tag_name().name() == "link"
                    && (any_link || t.attribute("rel").is_none_or(|rel| rel == "alternate"))
            })
        };
        let entryurl = find_url(false)
            .or_else(|| find_url(true))
            .and_then(|t| {
                if t.text().is_none() {
                    if t.attribute("url").is_some() {
                        return t.attribute("url");
                    }

                    t.attribute("href")
                } else {
                    t.text()
                }
            })
            .unwrap_or("NOURL")
            .to_string();

        // feed creation
        let fe = FeedEntry {
            title: extract_title(&entry),
            author: entryauthor,
            url: entryurl.clone(),
            text: content,
            date: parse_date(&datestr)
                .map_err(|err| error!("{:?} from {entryurl}", err))
                .unwrap_or_default(),
            description: desc,
            lastupdated: Utc::now(),
            seen: false,
            filepath: PathBuf::default(),
        };

        feedentries.push(fe);
    }

    Ok(feedentries)
}

fn parse_date(date_str: &str) -> color_eyre::Result<DateTime<Utc>> {
    let mut errors = Vec::new();

    // Attempt to parse as RFC3339 (e.g., "2024-01-01T12:00:00Z" or "2024-01-01T12:00:00+01:00")
    match DateTime::parse_from_rfc3339(date_str) {
        Ok(dt) => return Ok(dt.with_timezone(&Utc)),
        Err(e) => {
            if e.kind() != chrono::format::ParseErrorKind::Invalid {
                errors.push(format!("RFC3339: {e}, {:?}", e.kind()));
            }
        }
    }

    // Attempt to parse as RFC2822 (e.g., "Mon, 01 Jan 2024 12:00:00 +0000")
    match DateTime::parse_from_rfc2822(date_str) {
        Ok(dt) => return Ok(dt.with_timezone(&Utc)),
        Err(e) => {
            if e.kind() != chrono::format::ParseErrorKind::Invalid {
                errors.push(format!("RFC2822: {e}, {:?}", e.kind()));
            }
        }
    }

    // Attempt to parse a NaiveDateTime with no offset (e.g., "2024-01-01 12:00:00")
    let format_naive_datetime = "%Y-%m-%d %H:%M:%S";
    match NaiveDateTime::parse_from_str(date_str, format_naive_datetime) {
        Ok(naive) => return Ok(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc)),
        Err(e) => {
            if e.kind() != chrono::format::ParseErrorKind::Invalid {
                errors.push(format!(
                    "NaiveDateTime ('{format_naive_datetime}'): {e}, {:?}",
                    e.kind()
                ));
            }
        }
    }

    // Attempt to parse RFC2822-style without weekday and timezone
    // e.g. "Sun, 31 August 2025 07:00:00 GMT" -> "31 August 2025 07:00:00"
    let parts: Vec<&str> = date_str.split_whitespace().collect();
    if parts.len() >= 5 {
        let clean_date_str = parts[1..5].join(" ");
        let format_clean = "%d %B %Y %H:%M:%S";
        match NaiveDateTime::parse_from_str(&clean_date_str, format_clean) {
            Ok(dt) => return Ok(DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc)),
            Err(e) => {
                if e.kind() != chrono::format::ParseErrorKind::Invalid {
                    errors.push(format!(
                        "Cleaned Date ('{clean_date_str}' with '{format_clean}'): {e}, {:?}",
                        e.kind()
                    ));
                }
            }
        }
    }

    // Attempt to parse a NaiveDate (e.g., "2024-01-01") and set time to midnight UTC
    let format_naive_date = "%Y-%m-%d";
    match NaiveDate::parse_from_str(date_str, format_naive_date) {
        Ok(naive_date) => {
            if let Some(naive_datetime) = naive_date.and_hms_opt(0, 0, 0) {
                return Ok(DateTime::<Utc>::from_naive_utc_and_offset(
                    naive_datetime,
                    Utc,
                ));
            }
            errors.push(format!("NaiveDate ('{format_naive_date}'): invalid time"));
        }
        Err(e) => {
            if e.kind() != chrono::format::ParseErrorKind::Invalid {
                errors.push(format!(
                    "NaiveDate ('{format_naive_date}'): {e}, {:?}",
                    e.kind()
                ));
            }
        }
    }

    Err(eyre!(
        "Couldn't parse date: {:?}. Possible errors: {:#?}",
        date_str,
        errors
    ))
}

fn get_description_content(entry: &Node) -> (String, String) {
    let content = entry
        .descendants()
        .find(|t| t.tag_name().name() == "content" || t.tag_name().name() == "encoded")
        .and_then(|t| t.text());

    let description = entry
        .descendants()
        .find(|t| t.tag_name().name() == "description" || t.tag_name().name() == "summary")
        .and_then(|t| t.text());

    let content_text = match content.as_ref() {
        Some(text) => parse_html(text),
        None => match description.as_ref() {
            Some(desc) => parse_html(desc),
            None => String::new(),
        },
    };

    let description_text = match description {
        Some(text) => parse_html(text)
            .replace("\n", "")
            .chars()
            .take(280)
            .collect::<String>(),
        None => content_text
            .replace("\n", "")
            .chars()
            .take(280)
            .collect::<String>(),
    };

    (strip_markdown_tags(&description_text), content_text)
}

fn strip_markdown_tags(input: &str) -> String {
    let patterns = [
        r"\*\*(.*?)\*\*",     // bold **
        r"\*(.*?)\*",         // italic *
        r"`(.*?)`",           // inline code
        r"~~(.*?)~~",         // strikethrough
        r"#+\s*",             // headings
        r"!\[(.*?)\]\(.*?\)", // images
        r"\[(.*?)\]\(.*?\)",  // links
        r">+\s*",             // blockquotes
        r"[-*_=]{3,}",        // horizontal rules
        r"`{3}.*?`{3}",       // code blocks
    ];
    let mut result = input.to_string();
    for pat in patterns.iter() {
        let re = Regex::new(pat).unwrap();
        result = re.replace_all(&result, "$1").to_string();
    }
    result
}

fn process_command_feed_placeholders(library_dir: &str, command: &str) -> String {
    command.replace("{library}", library_dir)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    use chrono::TimeZone;

    use super::*;

    #[test]
    fn test_strip_markdown_tags() {
        let input = "**bold** *italic* `code` ~~strike~~ [link](url) ![image](url) # heading > blockquote\n---\n";
        let expected = "bold italic code strike link image heading blockquote\n\n";
        assert_eq!(strip_markdown_tags(input), expected);
    }

    #[test]
    fn test_parse_date_various_formats() {
        let datetime_strings = [
            "2024-01-01T12:00:00Z",             // RFC3339 UTC
            "2024-01-01T13:00:00+01:00",        // RFC3339 with offset
            "2024-02-29 09:00:00",              // Naive datetime
            "2023-11-20",                       // Naive date
            "Mon, 01 Jan 2024 12:00:00 +0000",  // RFC2822
            "Sun, 31 August 2025 07:00:00 GMT", // Full Month
            "Wed, 02 May 2025 07:00:00 GMT",    // Impossible, as 2025-05-02 was a Friday
            "Invalid Date String",              // Invalid format
        ];

        let expected = [
            Some(
                DateTime::parse_from_rfc3339("2024-01-01T12:00:00+00:00")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            Some(
                DateTime::parse_from_rfc3339("2024-01-01T12:00:00+00:00")
                    .unwrap()
                    .with_timezone(&Utc),
            ), // 13:00+01:00 == 12:00Z
            Some(Utc.with_ymd_and_hms(2024, 2, 29, 9, 0, 0).unwrap()),
            Some(Utc.with_ymd_and_hms(2023, 11, 20, 0, 0, 0).unwrap()),
            Some(Utc.with_ymd_and_hms(2024, 1, 1, 12, 0, 0).unwrap()),
            Some(Utc.with_ymd_and_hms(2025, 8, 31, 7, 0, 0).unwrap()),
            Some(Utc.with_ymd_and_hms(2025, 5, 2, 7, 0, 0).unwrap()),
            None,
        ];

        for (input, expected_str) in datetime_strings.iter().zip(expected.iter()) {
            let result = parse_date(input);
            match expected_str {
                Some(exp) => match result {
                    Ok(ref dt) => assert_eq!(dt, exp, "Failed on input: {input}"),
                    Err(e) => panic!("Expected Ok for input: {input} - Error: {e}"),
                },
                None => assert!(result.is_err(), "Expected error for input: {input}"),
            }
        }
    }

    #[test]
    fn parses_rss2_channel_fields() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Example RSS</title>
    <link>https://example.com/</link>
    <description>RSS description</description>
    <author>Alice</author>
    <item>
      <title>Item 1</title>
      <link>https://example.com/item1</link>
      <description>Item 1 description</description>
      <author>alice@example.com (Alice)</author>
    </item>
  </channel>
</rss>"#;

        let feed = parse(
            xml,
            FeedSource::Url {
                url: "NOURL".to_string(),
            },
        )
        .expect("failed to parse RSS 2.0");
        assert_eq!(feed.title, "Example RSS");
        assert_eq!(feed.description, "RSS description");
        assert_eq!(feed.url, "https://example.com/");
        assert!(feed.author.contains("Alice"));
    }

    #[test]
    fn parses_atom_feed_fields() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Example Atom</title>
  <subtitle>Atom description</subtitle>
  <link href="https://example.org/"/>
  <author>
    <name>Bob</name>
  </author>
  <id>urn:uuid:60a76c80-d399-11d9-b93C-0003939e0af6</id>
  <updated>2003-12-13T18:30:02Z</updated>
</feed>"#;

        let feed = parse(
            xml,
            FeedSource::Url {
                url: "NOURL".to_string(),
            },
        )
        .expect("failed to parse Atom");
        assert_eq!(feed.title, "Example Atom");
        assert_eq!(feed.description, "Atom description");
        assert_eq!(feed.url, "https://example.org/");
        assert_eq!(feed.author, "Bob");
    }

    #[test]
    fn rss_missing_link_uses_default_url() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>No Link RSS</title>
    <description>No link here</description>
    <author>Carol</author>
  </channel>
</rss>"#;

        let feed = parse(
            xml,
            FeedSource::Url {
                url: "NOURL".to_string(),
            },
        )
        .expect("failed to parse RSS without link");
        assert_eq!(feed.title, "No Link RSS");
        assert_eq!(feed.description, "No link here");
        assert_eq!(
            feed.source,
            FeedSource::Url {
                url: "NOURL".to_string()
            }
        );
        assert!(feed.author.contains("Carol"));
    }

    #[test]
    fn rss_missing_author_uses_feed_title() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>No Author RSS</title>
    <description>No author here</description>
  </channel>
</rss>"#;

        let feed = parse(
            xml,
            FeedSource::Url {
                url: "NOURL".to_string(),
            },
        )
        .expect("failed to parse RSS without author");
        assert_eq!(feed.title, "No Author RSS");
        assert_eq!(feed.description, "No author here");
        assert_eq!(feed.author, "No Author RSS");
    }

    #[test]
    fn rss_missing_channel_title_falls_back_to_description() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <description>Public posts from @selfcare@hachyderm.io</description>
    <link>https://example.com/</link>
    <item>
      <link>https://example.com/item1</link>
    </item>
  </channel>
</rss>"#;

        let feed = parse(
            xml,
            FeedSource::Url {
                url: "NOURL".to_string(),
            },
        )
        .expect("failed to parse RSS without channel title");
        assert_eq!(feed.title, "Public posts from @selfcare@hachyderm.io");
        assert_eq!(feed.slug, "public-posts-from-selfcare-hachyderm-io");
    }

    #[test]
    fn rss_channel_without_title_uses_first_item_title() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <description>Public posts from @selfcare@hachyderm.io</description>
    <item>
      <title>Item 1</title>
      <link>https://example.com/item1</link>
    </item>
  </channel>
</rss>"#;

        let feed = parse(
            xml,
            FeedSource::Url {
                url: "NOURL".to_string(),
            },
        )
        .expect("failed to parse RSS without channel title");
        assert_eq!(feed.title, "Item 1");
    }

    #[test]
    fn get_feed_entries_doc_parses_rss_items_variants() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
 <rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/" xmlns:dc="http://purl.org/dc/elements/1.1/">
   <channel>
     <title>Example RSS</title>
     <link>https://example.com/</link>
     <description>RSS description</description>
     <author>Carol</author>
     <item>
       <title>Item A</title>
       <link>https://example.com/a</link>
       <description>Item A description</description>
       <pubDate>Mon, 01 Jan 2024 12:00:00 +0000</pubDate>
       <content:encoded>Item A content</content:encoded>
     </item>
     <item>
       <title>Item B</title>
       <id>https://example.com/b</id>
       <dc:date>2024-03-10T09:30:00Z</dc:date>
       <description>Item B description</description>
     </item>
   </channel>
 </rss>"#;

        let entries = get_feed_entries_doc(xml, "Carol").expect("failed to parse RSS entries");
        assert_eq!(entries.len(), 2);

        // Item A: prefers content:encoded for text, description for description, channel-level author
        let a = &entries[0];
        assert_eq!(a.title, "Item A");
        assert_eq!(a.url, "https://example.com/a");
        assert_eq!(a.author, "Carol");
        assert_eq!(a.text, "Item A content");
        assert_eq!(a.description, "Item A description");
        let expected_a_date = parse_date("Mon, 01 Jan 2024 12:00:00 +0000").unwrap();
        assert_eq!(a.date, expected_a_date);

        // Item B: no content:encoded, uses description for both text and description, dc:date supported
        let b = &entries[1];
        assert_eq!(b.title, "Item B");
        assert_eq!(b.url, "https://example.com/b");
        assert_eq!(b.author, "Carol");
        assert_eq!(b.text, "Item B description");
        assert_eq!(b.description, "Item B description");
        let expected_b_date = DateTime::parse_from_rfc3339("2024-03-10T09:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(b.date, expected_b_date);
    }

    #[test]
    fn get_feed_entries_trims_trailing_response_whitespace() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Example RSS</title>
    <item>
      <title>Item 1</title>
      <link>https://example.com/item1</link>
    </item>
  </channel>
</rss>
"#;
        let body = format!("  \n{xml}   \n");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let client = Client::new();
        let feed = FeedItem {
            source: FeedSource::Url {
                url: format!("http://{address}"),
            },
            author: "Example Author".to_string(),
            ..Default::default()
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let entries = match runtime
            .block_on(get_feed_entries(&client, "NOLIB", &feed))
            .unwrap()
        {
            FeedFetch::Modified { entries, .. } => entries,
            FeedFetch::NotModified { .. } => panic!("expected modified feed"),
        };

        server.join().unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "Item 1");
    }

    #[test]
    fn get_feed_entries_doc_parses_atom_entries_variants() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
 <feed xmlns="http://www.w3.org/2005/Atom">
   <title>Example Atom</title>
   <link href="https://example.org/"/>
   <author>
     <name>Bob</name>
   </author>
   <id>urn:uuid:feedid</id>
   <updated>2024-01-01T00:00:00Z</updated>
   <entry>
     <title>Entry 1</title>
     <id>https://example.org/e1</id>
     <summary>Summary 1</summary>
     <content>Entry 1 content</content>
     <published>2024-02-01T10:00:00Z</published>
   </entry>
   <entry>
     <title>Entry 2</title>
     <id>https://example.org/e2</id>
     <content>Entry 2 content</content>
     <updated>2024-02-05T11:30:00Z</updated>
     <author>
       <name>Alice</name>
     </author>
   </entry>
   <entry>
     <title>Entry 3</title>
     <link rel="alternate" href="https://example.org/e3" type="text/html"/>
     <id>https://example.org/e3</id>
     <content>Entry 3 content</content>
     <updated>2024-02-05T11:30:00Z</updated>
     <author>
       <name>Alice</name>
     </author>
   </entry>
 </feed>"#;

        let entries = get_feed_entries_doc(xml, "Bob").expect("failed to parse Atom entries");
        assert_eq!(entries.len(), 3);

        // Entry 1: uses summary for description, content for text, published for date, id for URL, feed-level author
        let e1 = &entries[0];
        assert_eq!(e1.title, "Entry 1");
        assert_eq!(e1.url, "https://example.org/e1");
        assert_eq!(e1.author, "Bob");
        assert_eq!(e1.text, "Entry 1 content");
        assert_eq!(e1.description, "Summary 1");
        let expected_e1_date = DateTime::parse_from_rfc3339("2024-02-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(e1.date, expected_e1_date);

        // Entry 2: no summary -> description falls back to content, updated for date, id for URL
        let e2 = &entries[1];
        assert_eq!(e2.title, "Entry 2");
        assert_eq!(e2.url, "https://example.org/e2");
        assert_eq!(e2.author, "Alice");
        assert_eq!(e2.text, "Entry 2 content");
        assert_eq!(e2.description, "Entry 2 content");
        let expected_e2_date = DateTime::parse_from_rfc3339("2024-02-05T11:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(e2.date, expected_e2_date);

        // Entry 3: both link tags
        let e3 = &entries[2];
        assert_eq!(e3.title, "Entry 3");
        assert_eq!(e3.url, "https://example.org/e3");
        assert_eq!(e3.author, "Alice");
        assert_eq!(e3.text, "Entry 3 content");
        assert_eq!(e3.description, "Entry 3 content");
        let expected_e3_date = DateTime::parse_from_rfc3339("2024-02-05T11:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(e3.date, expected_e3_date);
    }

    #[test]
    fn get_feed_entries_doc_prefers_alternate_link() {
        // Blogger lists the comments feed and edit/self links before the post
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
 <feed xmlns="http://www.w3.org/2005/Atom">
   <title>Blog</title>
   <entry>
     <id>tag:blogger.com,1999:blog-1.post-1</id>
     <title>Hello world</title>
     <content>Post</content>
     <link rel="replies" type="application/atom+xml" href="https://myblog.blogspot.com/feeds/1/comments/default"/>
     <link rel="edit" type="application/atom+xml" href="https://www.blogger.com/feeds/1/posts/default/1"/>
     <link rel="alternate" type="text/html" href="https://myblog.blogspot.com/2026/11/hello-world.html"/>
   </entry>
 </feed>"#;

        let entries = get_feed_entries_doc(xml, "Bob").expect("failed to parse Atom entries");
        assert_eq!(
            entries[0].url,
            "https://myblog.blogspot.com/2026/11/hello-world.html"
        );
    }

    #[test]
    fn get_feed_entries_doc_parses_atom_entry_level_author_overrides_feed() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Example Atom</title>
  <link href="https://example.org/"/>
  <author>
    <name>Feed Author</name>
  </author>
  <id>urn:uuid:feedid</id>
  <updated>2024-01-01T00:00:00Z</updated>

  <entry>
    <title>Entry Has Own Author</title>
    <id>https://example.org/own</id>
    <author>
      <name>Alice</name>
    </author>
    <content>Own author content</content>
    <published>2024-02-01T10:00:00Z</published>
  </entry>

  <entry>
    <title>Entry Falls Back To Feed Author</title>
    <id>https://example.org/fallback</id>
    <content>No entry author here</content>
    <updated>2024-02-05T11:30:00Z</updated>
  </entry>
</feed>"#;

        let entries = get_feed_entries_doc(xml, "Feed Author")
            .expect("failed to parse Atom entries with entry-level authors");
        assert_eq!(entries.len(), 2);

        let e1 = &entries[0];
        assert_eq!(e1.title, "Entry Has Own Author");
        assert_eq!(e1.url, "https://example.org/own");
        assert_eq!(e1.author, "Alice"); // entry-level author should override feed-level author

        let e2 = &entries[1];
        assert_eq!(e2.title, "Entry Falls Back To Feed Author");
        assert_eq!(e2.url, "https://example.org/fallback");
        assert_eq!(e2.author, "Feed Author"); // falls back to feed-level author
    }

    #[test]
    fn get_feed_entries_doc_parses_rss_item_level_author_overrides_channel() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <channel>
    <title>Example RSS</title>
    <link>https://example.com/</link>
    <description>RSS description</description>
    <author>Channel Author</author>
    <item>
      <title>Item With Author</title>
      <link>https://example.com/with-author</link>
      <description>Has its own author</description>
      <author>Alice</author>
      <pubDate>Mon, 01 Jan 2024 12:00:00 +0000</pubDate>
    </item>
    <item>
      <title>Item With DC Creator</title>
      <link>https://example.com/with-dc-creator</link>
      <description>Has dc:creator</description>
      <dc:creator>Dave</dc:creator>
      <dc:date>2024-02-01T10:00:00Z</dc:date>
    </item>
  </channel>
</rss>"#;

        let entries = get_feed_entries_doc(xml, "Channel Author")
            .expect("failed to parse RSS entries with entry-level authors");
        assert_eq!(entries.len(), 2);

        let a = &entries[0];
        assert_eq!(a.title, "Item With Author");
        assert_eq!(a.url, "https://example.com/with-author");
        assert_eq!(a.author, "Alice"); // item-level <author> should override channel author

        let b = &entries[1];
        assert_eq!(b.title, "Item With DC Creator");
        assert_eq!(b.url, "https://example.com/with-dc-creator");
        assert_eq!(b.author, "Dave"); // entry-level <dc:creator> should override channel author
    }

    #[test]
    fn get_feed_entries_youtube_style() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015" xmlns:media="http://search.yahoo.com/mrss/" xmlns="http://www.w3.org/2005/Atom">
 <link rel="self" href="http://www.youtube.com/feeds/videos.xml?channel_id=channelID"/>
 <id>yt:channel:rqM0Ym_NbK1fqeQG2VIohg</id>
 <yt:channelId>rqM0Ym_NbK1fqeQG2VIohg</yt:channelId>
 <title>Some Youtube Channel</title>
 <link rel="alternate" href="https://www.youtube.com/channel/SomeYoutubeChannel"/>
 <author>
  <name>Some Youtube Author</name>
  <uri>https://www.youtube.com/channel/SomeYoutubeChannel</uri>
 </author>
 <published>2019-01-12T00:02:33+00:00</published>
 <entry>
  <id>yt:video:videoId</id>
  <yt:videoId>videoId</yt:videoId>
  <yt:channelId>channelId</yt:channelId>
  <title>Video Title</title>
  <link rel="alternate" href="https://www.youtube.com/watch?v=VIDEOID"/>
  <author>
   <name>Some Youtube Author</name>
   <uri>https://www.youtube.com/channel/SomeYoutubeChannel</uri>
  </author>
  <published>2025-12-05T13:34:36+00:00</published>
  <updated>2025-12-05T17:01:19+00:00</updated>
  <media:group>
   <media:title>Video Title</media:title>
   <media:content url="https://www.youtube.com/v/VIDEOID?version=3" type="application/x-shockwave-flash" width="640" height="390"/>
   <media:thumbnail url="https://i2.ytimg.com/vi/VIDEOID/hqdefault.jpg" width="480" height="360"/>
   <media:description>This is a description!</media:description>
   <media:community>
    <media:starRating count="1012" average="5.00" min="1" max="5"/>
    <media:statistics views="30006"/>
   </media:community>
  </media:group>
 </entry> 
</feed>"#;

        let entries = get_feed_entries_doc(xml, "Channel Author")
            .expect("failed to parse feed youtube style");
        assert_eq!(entries.len(), 1);

        let entry = &entries[0];

        assert_eq!(entry.title, "Video Title");
        assert_eq!(entry.url, "https://www.youtube.com/watch?v=VIDEOID");
        assert_eq!(entry.author, "Some Youtube Author");
        assert_eq!(entry.description, "This is a description!");
    }

    #[test]
    fn get_feed_entries_doc_items_without_title_fall_back_to_content() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>selfcare.tech</title>
    <description>Public posts from @selfcare@hachyderm.io</description>
    <link>https://hachyderm.io/@selfcare</link>
    <item>
      <guid isPermaLink="true">https://hachyderm.io/@selfcare/117599956651508705</guid>
      <link>https://hachyderm.io/@selfcare/117599956651508705</link>
      <pubDate>Wed, 11 Nov 2026 21:35:32 +0000</pubDate>
      <description>&lt;p&gt;Take a break before you need it. It will make it easier to prevent burnout.&lt;/p&gt;</description>
    </item>
    <item>
      <guid isPermaLink="true">https://hachyderm.io/@selfcare/117599248775766969</guid>
      <link>https://hachyderm.io/@selfcare/117599248775766969</link>
      <pubDate>Wed, 11 Nov 2026 18:35:30 +0000</pubDate>
      <description>&lt;p&gt;Breathe deeply.&lt;/p&gt;</description>
    </item>
  </channel>
</rss>"#;

        let entries = get_feed_entries_doc(xml, "selfcare.tech")
            .expect("failed to parse Mastodon-style RSS entries");
        assert_eq!(entries.len(), 2);

        assert_eq!(
            entries[0].title,
            feedutils::normalize_and_truncate(
                "Take a break before you need it. It will make it easier to prevent burnout.",
                FALLBACK_TITLE_LEN
            )
        );
        assert_eq!(entries[0].title.len(), FALLBACK_TITLE_LEN);
        assert!(entries[0].title.ends_with("..."));
        assert_eq!(entries[1].title, "Breathe deeply.");
        assert_ne!(entries[0].title, entries[1].title);
    }

    #[test]
    fn get_feed_entries_doc_handles_html_entities_in_titles() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>HTML Entity Test</title>
    <link>https://example.com/</link>
    <description>Testing HTML entity decoding in entry titles</description>
    <item>
      <title>&#8220;curly&#8221; &amp; &lt;tag&gt;</title>
      <link>https://example.com/plain</link>
    </item>
    <item>
      <title type="html"><![CDATA[ &#8220;curly&#8221; &amp; &lt;tag&gt; ]]></title>
      <link>https://example.com/cdata-html</link>
    </item>
    <item>
      <title><![CDATA[ &#8220;curly&#8221; &amp; &lt;tag&gt; ]]></title>
      <link>https://example.com/cdata-plain</link>
    </item>
  </channel>
</rss>"#;

        let entries = get_feed_entries_doc(xml, "Author")
            .expect("failed to parse RSS entries with HTML entities");
        assert_eq!(entries.len(), 3);

        // Plain title: numeric and predefined entities are decoded.
        assert_eq!(entries[0].title, "“curly” & <tag>");

        // CDATA with type="html": entities inside CDATA are decoded and the
        // content is converted from HTML to Markdown, so stray `<tag>` is escaped.
        assert_eq!(entries[1].title, "“curly” & \\<tag\\>");

        // CDATA without type="html": content stays literal.
        assert_eq!(entries[2].title, "&#8220;curly&#8221; &amp; &lt;tag&gt;");
    }

    #[test]
    fn get_feed_entries_doc_converts_html_tags_to_markdown_in_cdata_html_titles() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>HTML to Markdown Test</title>
    <link>https://example.com/</link>
    <description>Testing HTML tag conversion in CDATA html titles</description>
    <item>
      <title type="html"><![CDATA[ <b>bold</b> and <a href="https://example.com">a link</a> ]]></title>
      <link>https://example.com/1</link>
    </item>
  </channel>
</rss>"#;

        let entries =
            get_feed_entries_doc(xml, "Author").expect("failed to parse RSS entry with HTML title");
        assert_eq!(entries.len(), 1);

        assert_eq!(
            entries[0].title,
            "**bold** and [a link](https://example.com)"
        );
    }

    #[test]
    fn get_feed_entries_podcast_style() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" xmlns:googleplay="http://www.google.com/schemas/play-podcasts/1.0" xmlns:atom="http://www.w3.org/2005/Atom" xmlns:media="http://search.yahoo.com/mrss/" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
    <atom:link href="https://podcast_link.com" rel="self" type="application/rss+xml"/>
    <title>Podcast Title</title>
    <link>https://podcast_link.com</link>
    <item>
      <title>Podcast Entry Title</title>
      <description>Podcast Entry Description</description>
      <pubDate>Fri, 05 Dec 2025 18:27:00 -0000</pubDate>
      <itunes:episodeType>full</itunes:episodeType>
      <itunes:author>Podcast Author</itunes:author>
      <itunes:image href="https://podcast_link.com/thumbnail"/>
      <itunes:subtitle></itunes:subtitle>
      <itunes:summary>Podcast Entry Description #1</itunes:summary>
      <content:encoded>Podcast Content Data</content:encoded>
      <itunes:duration>4634</itunes:duration>
      <itunes:explicit>no</itunes:explicit>
      <guid isPermaLink="false"><![CDATA[1bae995c-d208-11f0-8bf7-cb6936959f42]]></guid>
      <enclosure url="https://podcast_link.com/audio" length="0" type="audio/mpeg"/>
    </item>
  </channel>
</rss>"#;

        let entries = get_feed_entries_doc(xml, "Channel Author")
            .expect("failed to parse feed podcasty style");
        assert_eq!(entries.len(), 1);

        let entry = &entries[0];

        assert_eq!(entry.title, "Podcast Entry Title");
        assert_eq!(entry.url, "https://podcast_link.com/audio");
        assert_eq!(entry.author, "Podcast Author");
        assert_eq!(entry.description, "Podcast Entry Description");
    }
}
