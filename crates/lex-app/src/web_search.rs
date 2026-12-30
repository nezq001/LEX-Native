use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::{self, Read},
    path::Path,
};
use url::{form_urlencoded, Host, Url};

use crate::{hub, profile, web_http};

#[derive(Clone, Debug, Serialize)]
pub struct Source {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Debug, Serialize)]
pub struct Search {
    pub provider: &'static str,
    pub sources: Vec<Source>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Answer {
    pub text: String,
    pub sources: Vec<Source>,
}

#[derive(Default, Serialize, Deserialize)]
struct Key {
    dpapi: String,
}

pub fn configure_key(root: &Path) -> io::Result<()> {
    let mut key = String::new();
    io::stdin().take(301).read_to_string(&mut key)?;
    let key = key.trim();
    if key.len() > 250
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(io::Error::other("invalid Brave Search API key format"));
    }
    let dpapi = if key.is_empty() {
        String::new()
    } else {
        STANDARD.encode(hub::crypt(key.as_bytes(), true)?)
    };
    profile::write(&root.join("web-search.json"), &Key { dpapi })
}

fn key(root: &Path) -> Option<String> {
    let item: Key = profile::read(&root.join("web-search.json")).ok()?;
    if item.dpapi.is_empty() {
        return None;
    }
    let key =
        String::from_utf8(hub::crypt(&STANDARD.decode(item.dpapi).ok()?, false).ok()?).ok()?;
    (key.len() <= 250
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    .then_some(key)
}

pub fn query(text: &str) -> Option<&str> {
    let text = text.trim();
    let lower = text.to_lowercase();
    for prefix in [
        "найди в интернете",
        "поищи в интернете",
        "найди в сети",
        "поиск в интернете",
        "веб поиск",
        "веб-поиск",
    ] {
        if let Some(tail) = lower.strip_prefix(prefix) {
            if tail.is_empty()
                || tail
                    .starts_with(|c: char| c.is_whitespace() || matches!(c, ':' | ',' | '-' | '—'))
            {
                return text.get(prefix.len()..).map(|v| {
                    v.trim_start_matches(|c: char| {
                        c.is_whitespace() || matches!(c, ':' | ',' | '-' | '—')
                    })
                    .trim()
                });
            }
        }
    }
    None
}

fn clean_text(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut tag = false;
    for ch in text.chars() {
        if ch == '<' {
            tag = true;
        } else if ch == '>' && tag {
            tag = false;
        } else if !tag && !ch.is_control() {
            out.push(ch);
        } else if !tag && ch.is_whitespace() {
            out.push(' ');
        }
    }
    decode_entities(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

fn decode_entities(text: &str) -> String {
    let mut output = String::new();
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        rest = &rest[index..];
        if let Some(end) = rest.find(';').filter(|&end| end <= 12) {
            let value = match &rest[1..end] {
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "nbsp" => Some(' '),
                name if name.starts_with("#x") => u32::from_str_radix(&name[2..], 16)
                    .ok()
                    .and_then(char::from_u32),
                name if name.starts_with('#') => name[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(value) = value {
                if !value.is_control() {
                    output.push(value);
                }
                rest = &rest[end + 1..];
                continue;
            }
        }
        output.push('&');
        rest = &rest[1..];
    }
    output.push_str(rest);
    output
}

fn public_url(text: &str) -> Option<String> {
    if text.len() > 1600 {
        return None;
    }
    let mut url = Url::parse(text).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let Host::Domain(host) = url.host()? else {
        return None;
    };
    let host = host.trim_end_matches('.');
    if !host.contains('.')
        || [
            ".local",
            ".localhost",
            ".internal",
            ".test",
            ".invalid",
            ".home.arpa",
        ]
        .iter()
        .any(|suffix| host.ends_with(suffix))
    {
        return None;
    }
    url.set_fragment(None);
    Some(url.into())
}

fn source(title: &str, link: &str, snippet: &str) -> Option<Source> {
    let url = public_url(link)?;
    let title = clean_text(title, 130);
    let snippet = clean_text(snippet, 850);
    (!title.is_empty() && !snippet.is_empty()).then_some(Source {
        title,
        url,
        snippet,
    })
}

fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(350)
        .collect()
}

fn encoded(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

pub fn search(root: &Path, question: &str) -> io::Result<Search> {
    let question = normalized(question);
    if question.is_empty() {
        return Err(io::Error::other("Скажите, что найти в интернете."));
    }
    if let Some(topic) = question
        .strip_prefix("Википедия ")
        .or_else(|| question.strip_prefix("википедия "))
        .or_else(|| question.strip_prefix("wikipedia "))
        .or_else(|| question.strip_prefix("Wikipedia "))
    {
        let sources = wiki(topic)?;
        if !sources.is_empty() {
            return Ok(Search {
                provider: "Wikipedia",
                sources,
            });
        }
    }
    if let Some(key) = key(root) {
        if let Ok(sources) = brave(&question, &key) {
            if !sources.is_empty() {
                return Ok(Search {
                    provider: "Brave Search",
                    sources,
                });
            }
        }
    }
    if let Ok(sources) = duck(&question) {
        if !sources.is_empty() {
            return Ok(Search {
                provider: "DuckDuckGo",
                sources,
            });
        }
    }
    let sources = wiki(&question).map_err(|_| {
        io::Error::other("Поиск недоступен. Проверьте интернет и повторите запрос.")
    })?;
    if sources.is_empty() {
        return Err(io::Error::other("По запросу не нашёл источников."));
    }
    Ok(Search {
        provider: "Wikipedia",
        sources,
    })
}

fn brave(question: &str, key: &str) -> io::Result<Vec<Source>> {
    let path = format!("/res/v1/web/search?count=4&q={}", encoded(question));
    let headers = format!("Accept: application/json\r\nX-Subscription-Token: {key}\r\n");
    let bytes = web_http::get("api.search.brave.com", &path, Some(&headers))?;
    let data: Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    Ok(distinct(
        data["web"]["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                source(
                    item["title"].as_str()?,
                    item["url"].as_str()?,
                    item["description"].as_str()?,
                )
            }),
    ))
}

fn duck(question: &str) -> io::Result<Vec<Source>> {
    let data = web_http::get(
        "html.duckduckgo.com",
        &format!("/html/?q={}", encoded(question)),
        None,
    )?;
    let body = String::from_utf8_lossy(&data);
    Ok(distinct(
        body.split("<a rel=\"nofollow\" class=\"result__a\"")
            .skip(1)
            .filter_map(|row| {
                let (attributes, body) = row.split_once('>')?;
                let href = attributes.split_once("href=\"")?.1.split_once('"')?.0;
                let title = body.split_once("</a>")?.0;
                let snippet = body
                    .split_once("result__snippet")?
                    .1
                    .split_once('>')?
                    .1
                    .split_once("</a>")?
                    .0;
                let decoded = decode_entities(href);
                let link = if decoded.starts_with("//duckduckgo.com/l/")
                    || decoded.starts_with("https://duckduckgo.com/l/")
                {
                    let parsed = Url::parse(&if decoded.starts_with("//") {
                        format!("https:{decoded}")
                    } else {
                        decoded
                    })
                    .ok()?;
                    parsed
                        .query_pairs()
                        .find(|(key, _)| key == "uddg")?
                        .1
                        .into_owned()
                } else {
                    decoded
                };
                source(title, &link, snippet)
            }),
    ))
}

fn wiki(question: &str) -> io::Result<Vec<Source>> {
    let cleaned: String = question
        .trim_matches(|c: char| !c.is_alphanumeric())
        .split_whitespace()
        .filter(|word| {
            !matches!(
                word.to_lowercase().as_str(),
                "что"
                    | "такое"
                    | "расскажи"
                    | "пожалуйста"
                    | "объясни"
                    | "кто"
                    | "такой"
                    | "кратко"
                    | "about"
                    | "what"
                    | "is"
                    | "the"
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let search = if cleaned.is_empty() {
        question
    } else {
        &cleaned
    };
    let language = if search
        .chars()
        .any(|ch| ('А'..='я').contains(&ch) || matches!(ch, 'Ё' | 'ё'))
    {
        "ru"
    } else {
        "en"
    };
    let host = format!("{language}.wikipedia.org");
    let path = format!("/w/api.php?action=query&generator=search&gsrsearch={}&gsrlimit=4&prop=extracts%7Cinfo&inprop=url&exintro=1&explaintext=1&exchars=850&format=json&formatversion=2",encoded(search));
    let data: Value =
        serde_json::from_slice(&web_http::get(&host, &path, None)?).map_err(io::Error::other)?;
    let mut pages = data["query"]["pages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    pages.sort_by_key(|page| page["index"].as_u64().unwrap_or(u64::MAX));
    Ok(distinct(pages.iter().filter_map(|page| {
        source(
            page["title"].as_str()?,
            page["fullurl"].as_str()?,
            page["extract"].as_str()?,
        )
    })))
}

fn distinct(items: impl Iterator<Item = Source>) -> Vec<Source> {
    let mut seen = std::collections::HashSet::new();
    items
        .filter(|row| seen.insert(row.url.clone()))
        .take(4)
        .collect()
}

pub fn snippets(sources: &[Source]) -> Vec<String> {
    sources
        .iter()
        .map(|row| {
            let snippet = match row.snippet.char_indices().nth(400) {
                Some((limit, _)) => {
                    let prefix = &row.snippet[..limit];
                    prefix
                        .rsplit_once(char::is_whitespace)
                        .map_or(prefix, |(text, _)| text)
                }
                None => &row.snippet,
            };
            format!("{}: {snippet}", row.title)
        })
        .collect()
}

pub fn finish(raw: &str, sources: Vec<Source>) -> Answer {
    let raw = raw.trim();
    let mut refs = 0;
    let mut valid = !raw.is_empty()
        && !raw.contains("://")
        && !raw.contains("www.")
        && raw.chars().count() <= 1000;
    for bracket in raw.split('[').skip(1) {
        let reference = bracket
            .split_once(']')
            .and_then(|(value, _)| value.parse::<usize>().ok());
        if reference.is_some_and(|value| (1..=sources.len()).contains(&value)) {
            refs += 1;
        } else {
            valid = false;
        }
    }
    let text = if valid && refs > 0 {
        raw.into()
    } else if let Some(first) = sources.first() {
        let quote = first
            .snippet
            .split_inclusive('.')
            .next()
            .unwrap_or(&first.snippet);
        format!("Фрагмент найденного источника [1]: {}", quote.trim())
    } else {
        "По найденным источникам ответа нет.".into()
    };
    Answer { text, sources }
}

pub async fn complete(mut generation: lex_llm::Generation, sources: Vec<Source>) -> Answer {
    let work = async {
        let mut text = String::new();
        while let Some(event) = generation.next().await {
            match event {
                lex_llm::Event::Text(delta) => text.push_str(&delta),
                lex_llm::Event::Done { .. } => return text,
                lex_llm::Event::Failed(_) => break,
            }
        }
        String::new()
    };
    let text = tokio::time::timeout(std::time::Duration::from_secs(25), work)
        .await
        .unwrap_or_default();
    finish(&text, sources)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_search_and_public_citations() {
        assert_eq!(query("Найди в интернете: Марс"), Some("Марс"));
        assert_eq!(query("Как устроен Марс"), None);
        assert!(public_url("https://127.0.0.1/").is_none());
        assert!(public_url("https://user@example.com/").is_none());
        let s = source(
            "Марс",
            "https://ru.wikipedia.org/wiki/Марс",
            "Четвёртая планета.",
        )
        .unwrap();
        assert_eq!(
            finish("Это планета [1].", vec![s.clone()]).text,
            "Это планета [1]."
        );
        assert!(finish("Ложная ссылка [4].", vec![s])
            .text
            .starts_with("Фрагмент"));
    }
}
