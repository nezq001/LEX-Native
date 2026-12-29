use std::{io, sync::Arc, time::Instant};

#[derive(Clone)]
pub(super) struct Lyrics {
    synced: Vec<(i64, String)>,
    plain: String,
}

impl Lyrics {
    pub fn line(&self, ticks: i64) -> &str {
        if self.synced.is_empty() {
            return self
                .plain
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("Текст песни отсутствует");
        }
        let ms = ticks / 10_000;
        let index = self.synced.partition_point(|(start, _)| *start <= ms);
        index
            .checked_sub(1)
            .map_or("♪", |index| self.synced[index].1.as_str())
    }

    pub fn adjacent_lines(&self, ticks: i64) -> (&str, &str) {
        if self.synced.is_empty() {
            let mut lines = self.plain.lines().filter(|line| !line.trim().is_empty());
            let _ = lines.next();
            return (lines.next().unwrap_or(""), lines.next().unwrap_or(""));
        }
        let index = self
            .synced
            .partition_point(|(start, _)| *start <= ticks / 10_000);
        let previous = index
            .checked_sub(2)
            .and_then(|index| self.synced.get(index))
            .map_or("", |(_, s)| s);
        let next = self.synced.get(index).map_or("", |(_, s)| s);
        (previous, next)
    }
}

pub(super) enum Reply {
    Ready(Arc<Lyrics>),
    Missing,
    Unavailable,
}

pub(super) fn search(track: &super::media::Track) -> Reply {
    match fetch(track) {
        Ok(Some(text)) => Reply::Ready(Arc::new(text)),
        Ok(None) => Reply::Missing,
        Err(_) => Reply::Unavailable,
    }
}

fn fetch(track: &super::media::Track) -> io::Result<Option<Lyrics>> {
    use windows::{
        core::{w, PCWSTR},
        Win32::Networking::WinHttp::*,
    };
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("track_name", &track.title)
        .append_pair("artist_name", &track.artist)
        .finish();
    let path = format!("/api/search?{query}")
        .encode_utf16()
        .chain([0])
        .collect::<Vec<_>>();
    struct Handle(*mut std::ffi::c_void);
    impl Handle {
        fn new(value: *mut std::ffi::c_void) -> io::Result<Self> {
            if value.is_null() {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(value))
            }
        }
    }
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
    let mut all = Vec::new();
    unsafe {
        let session = Handle::new(WinHttpOpen(
            w!("LEX Native music player"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            None,
            None,
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 3000, 3500, 3500, 4000).map_err(io::Error::other)?;
        let connection = Handle::new(WinHttpConnect(session.0, w!("lrclib.net"), 443, 0))?;
        let request = Handle::new(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            PCWSTR(path.as_ptr()),
            None,
            None,
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(
                &(WINHTTP_DISABLE_REDIRECTS
                    | WINHTTP_DISABLE_COOKIES
                    | WINHTTP_DISABLE_AUTHENTICATION)
                    .to_ne_bytes(),
            ),
        )
        .map_err(io::Error::other)?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(io::Error::other)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(io::Error::other)?;
        let mut code = 0u32;
        let mut size = 4;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut code as *mut u32).cast()),
            &mut size,
            std::ptr::null_mut(),
        )
        .map_err(io::Error::other)?;
        if code == 404 {
            return Ok(None);
        }
        if code != 200 {
            return Err(io::Error::other(format!("LRCLIB HTTP {code}")));
        }
        let start = Instant::now();
        let mut buffer = [0u8; 8192];
        loop {
            let mut read = 0;
            WinHttpReadData(
                request.0,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut read,
            )
            .map_err(io::Error::other)?;
            if read == 0 {
                break;
            }
            if start.elapsed().as_secs() >= 10 || all.len() + read as usize > 1_048_576 {
                return Err(io::Error::other("LRCLIB response limits"));
            }
            all.extend_from_slice(&buffer[..read as usize]);
        }
    }
    let values: Vec<serde_json::Value> = serde_json::from_slice(&all)?;
    let norm = |text: &str| text.trim().to_lowercase();
    let title = norm(&track.title);
    let artist = norm(&track.artist);
    let duration = track.duration / 10_000_000;
    let selected = values
        .iter()
        .filter(|record| {
            record["trackName"]
                .as_str()
                .is_some_and(|name| norm(name) == title)
                && (artist.is_empty()
                    || record["artistName"]
                        .as_str()
                        .is_some_and(|name| norm(name) == artist))
                && (duration <= 0
                    || record["duration"]
                        .as_f64()
                        .is_none_or(|seconds| (seconds - duration as f64).abs() <= 12.))
        })
        .min_by_key(|value| {
            let plain = value["syncedLyrics"].as_str().is_none_or(str::is_empty);
            let difference =
                (value["duration"].as_f64().unwrap_or_default() - duration as f64).abs() as u64;
            (plain, difference)
        });
    let Some(selected) = selected else {
        return Ok(None);
    };
    let mut synced = selected["syncedLyrics"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .filter_map(parse_line)
        .collect::<Vec<_>>();
    synced.sort_by_key(|(time, _)| *time);
    let plain = selected["plainLyrics"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    Ok((!synced.is_empty() || !plain.is_empty()).then_some(Lyrics { synced, plain }))
}

fn parse_line(line: &str) -> Option<(i64, String)> {
    let (stamp, text) = line.strip_prefix('[')?.split_once(']')?;
    let (minutes, seconds) = stamp.split_once(':')?;
    let minutes: i64 = minutes.parse().ok()?;
    let seconds: f64 = seconds.parse().ok()?;
    if !(0..=500).contains(&minutes) || !(0.0..60.0).contains(&seconds) {
        return None;
    }
    Some((
        minutes * 60_000 + (seconds * 1000.).round() as i64,
        text.trim().into(),
    ))
}
