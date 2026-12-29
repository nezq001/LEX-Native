use std::{
    ffi::c_void,
    io,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows::{
    core::{w, PCWSTR},
    Win32::Networking::WinHttp::*,
};

struct Handle(*mut c_void);
impl Handle {
    fn new(handle: *mut c_void) -> io::Result<Self> {
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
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

pub fn get(host: &str, path: &str, headers: Option<&str>) -> io::Result<Vec<u8>> {
    let host: Vec<_> = host.encode_utf16().chain([0]).collect();
    let path: Vec<_> = path.encode_utf16().chain([0]).collect();
    let headers = headers.map(|text| text.encode_utf16().collect::<Vec<_>>());
    let limit = Instant::now() + Duration::from_secs(8);
    // The caller supplies only fixed search hosts and a percent-encoded query.
    unsafe {
        let session = Handle::new(WinHttpOpen(
            w!("LEXNative/0.8.3 (interactive public search)"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 2500, 3000, 3000, 3500).map_err(io::Error::other)?;
        let connection = Handle::new(WinHttpConnect(session.0, PCWSTR(host.as_ptr()), 443, 0))?;
        let request = Handle::new(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            null(),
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
        WinHttpSendRequest(request.0, headers.as_deref(), None, 0, 0, 0)
            .map_err(io::Error::other)?;
        WinHttpReceiveResponse(request.0, null_mut()).map_err(io::Error::other)?;
        let mut code = 0u32;
        let mut size = 4;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut code as *mut u32).cast()),
            &mut size,
            null_mut(),
        )
        .map_err(io::Error::other)?;
        if code != 200 {
            return Err(io::Error::other(format!("search HTTP {code}")));
        }
        let mut result = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            if Instant::now() > limit {
                return Err(io::Error::other("search request timed out"));
            }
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
            if result.len() + read as usize > 1_048_576 {
                return Err(io::Error::other("search response too large"));
            }
            result.extend_from_slice(&buffer[..read as usize]);
        }
        Ok(result)
    }
}

/// Streams a GitHub release asset without permitting cross-origin redirects to arbitrary hosts.
pub fn github_download(
    mut url: url::Url,
    expected: u64,
    sink: &mut impl io::Write,
    exact: bool,
) -> io::Result<()> {
    let utf16 = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<_>>();
    let limit = Instant::now() + Duration::from_secs(180);
    unsafe {
        let session = Handle::new(WinHttpOpen(
            w!("LEX Native updater"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 3500, 5000, 8000, 10000).map_err(io::Error::other)?;
        for _ in 0..5 {
            let host = url.host_str().unwrap_or_default();
            if url.scheme() != "https"
                || !url.username().is_empty()
                || url.password().is_some()
                || url.port().is_some()
                || url.fragment().is_some()
                || !matches!(
                    host,
                    "github.com"
                        | "release-assets.githubusercontent.com"
                        | "objects.githubusercontent.com"
                )
            {
                return Err(io::Error::other("Недопустимый адрес файла обновления"));
            }
            let host = utf16(host);
            let path = utf16(&url[url::Position::BeforePath..]);
            let connection = Handle::new(WinHttpConnect(session.0, PCWSTR(host.as_ptr()), 443, 0))?;
            let request = Handle::new(WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                PCWSTR(path.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                null(),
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
            WinHttpReceiveResponse(request.0, null_mut()).map_err(io::Error::other)?;
            let mut code = 0u32;
            let mut size = 4;
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&mut code as *mut u32).cast()),
                &mut size,
                null_mut(),
            )
            .map_err(io::Error::other)?;
            if matches!(code, 301 | 302 | 303 | 307 | 308) {
                let mut location = vec![0u16; 8192];
                let mut bytes = (location.len() * 2) as u32;
                WinHttpQueryHeaders(
                    request.0,
                    WINHTTP_QUERY_LOCATION,
                    PCWSTR::null(),
                    Some(location.as_mut_ptr().cast()),
                    &mut bytes,
                    null_mut(),
                )
                .map_err(io::Error::other)?;
                let value = String::from_utf16_lossy(&location[..bytes as usize / 2]);
                url = url
                    .join(value.trim_end_matches('\0'))
                    .map_err(io::Error::other)?;
                continue;
            }
            if code != 200 {
                return Err(io::Error::other(format!("GitHub HTTP {code}")));
            }
            let mut buffer = vec![0; 64 * 1024];
            let mut total = 0;
            loop {
                if Instant::now() >= limit {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "GitHub"));
                }
                let mut count = 0u32;
                WinHttpReadData(
                    request.0,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    &mut count,
                )
                .map_err(io::Error::other)?;
                if count == 0 {
                    break;
                }
                total += u64::from(count);
                if total > expected {
                    return Err(io::Error::other(
                        "Файл обновления превышает заявленный размер",
                    ));
                }
                sink.write_all(&buffer[..count as usize])?;
            }
            return if !exact || total == expected {
                Ok(())
            } else {
                Err(io::Error::other("Файл обновления загружен не полностью"))
            };
        }
    }
    Err(io::Error::other("Слишком много перенаправлений GitHub"))
}
