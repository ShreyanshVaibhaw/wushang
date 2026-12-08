//! Thin Windows-native WinHTTP client for Google OAuth, Drive API v3, thumbnails, subtitles,
//! and the local loopback streaming proxy. Zero external HTTP crates.

use std::ffi::c_void;
use std::io::{self, Read};
use std::time::Duration;

use windows::Win32::Networking::WinHttp::*;
use windows::core::{HSTRING, PCWSTR};

struct Handle(*mut c_void);

// WinHTTP handles may be moved across threads as long as only one thread uses a handle at a time.
unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

/// Timeouts for an HTTP request.
#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub connect: Duration,
    pub read: Duration,
}

/// Live WinHTTP response with status, parsed headers, and streaming body (`std::io::Read`).
pub struct HttpResponse {
    pub status: u16,
    headers: Vec<(String, String)>,
    // Field drop order matters: request -> connect -> session.
    request: Handle,
    _connect: Handle,
    _session: Handle,
}

impl HttpResponse {
    /// Case-insensitive response header lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Reads the entire response body into a `Vec<u8>`, failing if it exceeds `max_bytes`.
    pub fn read_to_vec(&mut self, max_bytes: usize) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = self
                .read(&mut buf)
                .map_err(|e| format!("response read failed: {e}"))?;
            if n == 0 {
                break;
            }
            if out.len().saturating_add(n) > max_bytes {
                return Err("response exceeded size limit".into());
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok(out)
    }

    /// Reads the entire response body as UTF-8 text (lossy), capped at `max_bytes`.
    pub fn read_to_string(&mut self, max_bytes: usize) -> Result<String, String> {
        let bytes = self.read_to_vec(max_bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

impl Read for HttpResponse {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let want = buf.len().min(u32::MAX as usize) as u32;
        let mut got = 0u32;
        unsafe {
            WinHttpReadData(self.request.0, buf.as_mut_ptr() as *mut _, want, &mut got)
                .map_err(|e| io::Error::other(format!("WinHttpReadData: {e}")))?;
        }
        Ok(got as usize)
    }
}

struct ParsedUrl<'a> {
    secure: bool,
    host: &'a str,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<ParsedUrl<'_>, String> {
    let (scheme, after) = url
        .split_once("://")
        .ok_or_else(|| "invalid URL: missing scheme".to_owned())?;
    let secure = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        _ => return Err(format!("unsupported URL scheme: {scheme}")),
    };
    let split_at = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (authority, rest) = after.split_at(split_at);
    // Strip any userinfo so credentials in a URL are never sent.
    let server = authority.rsplit_once('@').map_or(authority, |(_, s)| s);
    let default_port = if secure { 443 } else { 80 };
    let (host, port) = if let Some(v6) = server.strip_prefix('[') {
        let (h, tail) = v6
            .split_once(']')
            .ok_or_else(|| "invalid IPv6 host".to_owned())?;
        let port = match tail.strip_prefix(':') {
            Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                p.parse().map_err(|_| "invalid port".to_owned())?
            }
            None if tail.is_empty() => default_port,
            _ => return Err("invalid port".to_owned()),
        };
        (h, port)
    } else {
        match server.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                (h, p.parse().map_err(|_| "invalid port".to_owned())?)
            }
            _ => (server, default_port),
        }
    };
    if host.is_empty() {
        return Err("invalid URL: empty host".into());
    }
    let no_frag = rest.split('#').next().unwrap_or("");
    let path = if no_frag.starts_with('/') {
        no_frag.to_owned()
    } else {
        format!("/{no_frag}")
    };
    Ok(ParsedUrl {
        secure,
        host,
        port,
        path,
    })
}

fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1" || host == "::1" || host.eq_ignore_ascii_case("localhost")
}

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Executes an HTTP/HTTPS request via WinHTTP.
///
/// When `identity_only` is true, explicitly sends `Accept-Encoding: identity` and never enables
/// automatic decompression so media `Range` byte offsets always match raw entity offsets.
pub fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeouts: Timeouts,
    identity_only: bool,
) -> Result<HttpResponse, String> {
    let parsed = parse_url(url)?;
    let connect_ms = timeouts
        .connect
        .as_millis()
        .clamp(100, i32::MAX as u128) as i32;
    let read_ms = timeouts.read.as_millis().clamp(100, i32::MAX as u128) as i32;

    let mut header_block = String::new();
    let mut has_accept_encoding = false;
    for &(k, v) in headers {
        if k.eq_ignore_ascii_case("accept-encoding") {
            has_accept_encoding = true;
        }
        header_block.push_str(k);
        header_block.push_str(": ");
        header_block.push_str(v);
        header_block.push_str("\r\n");
    }
    if identity_only && !has_accept_encoding {
        header_block.push_str("Accept-Encoding: identity\r\n");
    }
    let header_utf16: Vec<u16> = header_block.encode_utf16().collect();

    let agent = HSTRING::from(concat!("wushang/", env!("CARGO_PKG_VERSION")));
    let access_type = if is_loopback_host(parsed.host) {
        WINHTTP_ACCESS_TYPE_NO_PROXY
    } else {
        WINHTTP_ACCESS_TYPE_DEFAULT_PROXY
    };

    unsafe {
        let session = WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            access_type,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err(format!("WinHttpOpen: {}", windows::core::Error::from_thread()));
        }
        let session = Handle(session);

        WinHttpSetTimeouts(session.0, connect_ms, connect_ms, read_ms, read_ms)
            .map_err(|e| format!("WinHttpSetTimeouts: {e}"))?;

        let host_w = wide_nul(parsed.host);
        let connect = WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), parsed.port, 0);
        if connect.is_null() {
            return Err(format!(
                "WinHttpConnect: {}",
                windows::core::Error::from_thread()
            ));
        }
        let connect = Handle(connect);

        let method_w = wide_nul(method);
        let path_w = wide_nul(&parsed.path);
        let flags = if parsed.secure {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let req = WinHttpOpenRequest(
            connect.0,
            PCWSTR(method_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if req.is_null() {
            return Err(format!(
                "WinHttpOpenRequest: {}",
                windows::core::Error::from_thread()
            ));
        }
        let request = Handle(req);

        _ = WinHttpSetTimeouts(request.0, connect_ms, connect_ms, read_ms, read_ms);
        let read_u32 = read_ms as u32;
        _ = WinHttpSetOption(
            Some(request.0 as *const _),
            WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT,
            Some(&read_u32.to_ne_bytes()),
        );
        // Never follow redirects from HTTPS down to HTTP.
        _ = WinHttpSetOption(
            Some(request.0 as *const _),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP.to_ne_bytes()),
        );
        // Keep OAuth Bearer handling explicit: do not let WinHTTP intercept 401 or store cookies.
        let disable_flags: u32 = WINHTTP_DISABLE_AUTHENTICATION | WINHTTP_DISABLE_COOKIES;
        _ = WinHttpSetOption(
            Some(request.0 as *const _),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disable_flags.to_ne_bytes()),
        );

        let hdr_slice = (!header_utf16.is_empty()).then_some(header_utf16.as_slice());
        let (opt_ptr, opt_len) = match body {
            Some(b) if !b.is_empty() => (Some(b.as_ptr() as *const c_void), b.len() as u32),
            _ => (None, 0),
        };
        WinHttpSendRequest(request.0, hdr_slice, opt_ptr, opt_len, opt_len, 0)
            .map_err(|e| format!("cannot reach {}: {e}", parsed.host))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())
            .map_err(|e| format!("cannot reach {}: {e}", parsed.host))?;

        let mut status = 0u32;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        let mut index = 0u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut status_len,
            &mut index,
        )
        .map_err(|e| format!("WinHttpQueryHeaders(status): {e}"))?;

        let resp_headers = query_headers(request.0);
        Ok(HttpResponse {
            status: status as u16,
            headers: resp_headers,
            request,
            _connect: connect,
            _session: session,
        })
    }
}

unsafe fn query_headers(request: *mut c_void) -> Vec<(String, String)> {
    let mut byte_len = 0u32;
    let mut index = 0u32;
    let _ = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            PCWSTR::null(),
            None,
            &mut byte_len,
            &mut index,
        )
    };
    if byte_len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    index = 0;
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            PCWSTR::null(),
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut byte_len,
            &mut index,
        )
    };
    if ok.is_err() {
        return Vec::new();
    }
    let units = (byte_len as usize / 2).min(buf.len());
    let raw = String::from_utf16_lossy(&buf[..units]);
    let mut out = Vec::new();
    for line in raw.lines().skip(1) {
        let line = line.trim_end_matches('\0').trim();
        if let Some((k, v)) = line.split_once(':') {
            out.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    out
}

/// Convenience helper for form-encoded POST requests (`application/x-www-form-urlencoded`).
pub fn post_form(
    url: &str,
    form: &[(&str, &str)],
    timeouts: Timeouts,
) -> Result<HttpResponse, String> {
    let mut encoded = String::new();
    for (i, &(k, v)) in form.iter().enumerate() {
        if i > 0 {
            encoded.push('&');
        }
        encoded.push_str(&super::crypto::percent_encode(k));
        encoded.push('=');
        encoded.push_str(&super::crypto::percent_encode(v));
    }
    request(
        "POST",
        url,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(encoded.as_bytes()),
        timeouts,
        false,
    )
}
