use crate::{web_http, web_search::Source};
use image::{io::Reader, ImageFormat};
use serde_json::Value;
use std::{io::Cursor, sync::Arc};
use url::{form_urlencoded, Url};

pub(crate) struct Illustration {
    pub title: String,
    pub credit: String,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

fn encoded(text: &str) -> String {
    form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

fn article(url: &str) -> Option<(String, String)> {
    let url = Url::parse(url).ok()?;
    let host = url.host_str()?;
    let lang = host.strip_suffix(".wikipedia.org")?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !(2..=3).contains(&lang.len())
        || !lang.bytes().all(|c| c.is_ascii_lowercase())
    {
        return None;
    }
    Some((
        host.to_owned(),
        url.path().strip_prefix("/wiki/")?.to_owned(),
    ))
}

pub(crate) fn fetch(source: &Source) -> Option<Arc<Illustration>> {
    let (host, title) = article(&source.url)?;
    let title = form_urlencoded::parse(title.replace('+', "%2B").as_bytes())
        .next()?
        .0
        .into_owned();
    let path = format!("/w/api.php?action=query&titles={}&prop=pageimages&piprop=thumbnail%7Cname&pilicense=free&pithumbsize=320&format=json&formatversion=2", encoded(&title));
    let response = web_http::get(&host, &path, None).ok()?;
    let data: Value = serde_json::from_slice(&response).ok()?;
    let page = data["query"]["pages"].as_array()?.first()?;
    let name = page["pageimage"].as_str()?;
    let thumbnail = Url::parse(page["thumbnail"]["source"].as_str()?).ok()?;
    let image_host = thumbnail.host_str()?;
    if thumbnail.scheme() != "https"
        || !matches!(image_host, "upload.wikimedia.org" | "thumb.wikimedia.org")
        || thumbnail.port().is_some()
        || !thumbnail.username().is_empty()
        || thumbnail.password().is_some()
        || !thumbnail.path().starts_with("/wikipedia/")
    {
        return None;
    }
    let bytes = web_http::get(image_host, thumbnail.path(), None).ok()?;
    let mut reader = Reader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    if !matches!(reader.format(), Some(ImageFormat::Png | ImageFormat::Jpeg)) {
        return None;
    }
    let mut limits = image::io::Limits::default();
    limits.max_image_width = Some(1600);
    limits.max_image_height = Some(1600);
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?.thumbnail(320, 160).to_rgb8();
    let (width, height) = image.dimensions();
    let stride = ((width * 3 + 3) & !3) as usize;
    let mut pixels = vec![0; stride * height as usize];
    for (x, y, pixel) in image.enumerate_pixels() {
        let i = y as usize * stride + x as usize * 3;
        pixels[i..i + 3].copy_from_slice(&[pixel[2], pixel[1], pixel[0]]);
    }
    Some(Arc::new(Illustration {
        title: source.title.clone(),
        credit: format!("https://{host}/wiki/File:{}", encoded(name)),
        width,
        height,
        pixels,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "downloads a public Wikimedia thumbnail"]
    fn wikipedia_mars_downloads_and_decodes_a_thumbnail() {
        let image = fetch(&Source {
            title: "Mars".into(),
            url: "https://en.wikipedia.org/wiki/Mars".into(),
            snippet: String::new(),
        })
        .expect("Mars thumbnail");
        assert!(image.credit.contains("/wiki/File:"));
        assert!(image.height > 10 && image.width > 10);
        assert!(image.pixels.iter().any(|p| *p != 0));
    }

    #[test]
    fn only_public_wikipedia_articles_supply_thumbnails() {
        assert!(article("https://ru.wikipedia.org/wiki/Марс").is_some());
        assert!(article("https://en.wikipedia.org:853/wiki/Mars").is_none());
        assert!(article("https://en.wikipedia.org.evil.example/wiki/Mars").is_none());
        assert!(article("https://en.wikipedia.org/w/api.php").is_none());
    }
}
