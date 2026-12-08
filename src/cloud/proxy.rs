//! Private local loopback HTTP/1.1 Range proxy for Google Drive media streams, with a bounded
//! in-memory sliding read-ahead cache (YouTube-style preloading).
//!
//! FFmpeg opens `http://127.0.0.1:<port>/s/<secret>/gdrive/<account_id>/<file_id>`.
//! A background upstream reader continuously streams ahead up to `PREFETCH_AHEAD` (48 MiB) in RAM
//! while keeping `KEEP_BEHIND` (12 MiB) behind the playhead (zero disk writes). Any forward or
//! backward seek landing inside the cached window is served directly from RAM in < 1 ms with zero
//! network round-trip to Google Drive.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::crypto::{hex_encode, random_bytes};
use super::gdrive::{DRIVE_API_BASE, is_safe_id};

const MAX_CONNS: usize = 16;
const CHUNK_SIZE: usize = 64 * 1024;
const HEADER_LIMIT: usize = 16 * 1024;
const REQ_DEADLINE: Duration = Duration::from_secs(5);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Preload up to 48 MiB ahead of the active playback cursor (typically 30–90 s of 1080p video).
const PREFETCH_AHEAD: u64 = 48 * 1024 * 1024;
/// Retain up to 12 MiB behind the cursor so quick backward skips (`←`) are instant too.
const KEEP_BEHIND: u64 = 12 * 1024 * 1024;
/// Hard per-file RAM cap for the sliding window.
const MAX_WINDOW: usize = (PREFETCH_AHEAD + KEEP_BEHIND) as usize;
/// Separate tiny cache for MP4 `moov`-at-end probes so probing EOF never discards the main window.
const TAIL_PROBE_MAX: u64 = 4 * 1024 * 1024;
/// Maximum number of distinct files held in RAM at once (evicts LRU when exceeded).
const MAX_CACHED_FILES: usize = 2;

/// Supplies fresh OAuth access tokens to the loopback proxy.
pub trait TokenProvider: Send + Sync {
    fn access_token(&self, account_id: &str, force_refresh: bool) -> Result<String, String>;
}

type FileKey = (String, String);

struct BufferState {
    total_size: Option<u64>,
    content_type: String,
    window_start: u64,
    data: VecDeque<u8>,
    read_cursor: u64,
    epoch: u64,
    fetching: bool,
    eof: bool,
    error: Option<(u16, String)>,
    tail: Option<(u64, Vec<u8>)>,
    last_used: Instant,
}

impl BufferState {
    fn new() -> Self {
        BufferState {
            total_size: None,
            content_type: "application/octet-stream".into(),
            window_start: 0,
            data: VecDeque::new(),
            read_cursor: 0,
            epoch: 0,
            fetching: false,
            eof: false,
            error: None,
            tail: None,
            last_used: Instant::now(),
        }
    }

    fn window_end(&self) -> u64 {
        self.window_start.saturating_add(self.data.len() as u64)
    }

    fn contains(&self, offset: u64) -> bool {
        offset >= self.window_start && offset < self.window_end()
    }

    /// Trims bytes more than `KEEP_BEHIND` before `read_cursor` so memory stays bounded.
    fn trim_behind(&mut self) {
        let keep_from = self.read_cursor.saturating_sub(KEEP_BEHIND);
        if keep_from > self.window_start {
            let drop_bytes = (keep_from - self.window_start) as usize;
            let drop_bytes = drop_bytes.min(self.data.len());
            if drop_bytes > 0 {
                self.data.drain(..drop_bytes);
                self.window_start += drop_bytes as u64;
            }
        }
    }
}

struct FileBuffer {
    account_id: String,
    state: Mutex<BufferState>,
    changed: Condvar,
}

impl FileBuffer {
    fn new(account_id: String) -> Arc<Self> {
        Arc::new(FileBuffer {
            account_id,
            state: Mutex::new(BufferState::new()),
            changed: Condvar::new(),
        })
    }

    /// Cancels any running upstream reader and releases buffered bytes immediately.
    fn cancel_and_clear(&self) {
        let mut s = self.state.lock().unwrap();
        s.epoch = s.epoch.wrapping_add(1);
        s.data.clear();
        s.data.shrink_to_fit();
        s.tail = None;
        s.fetching = false;
        self.changed.notify_all();
    }

    /// Copies up to `out.len()` bytes starting at `offset` from `data` (caller holds lock).
    fn copy_at(s: &BufferState, offset: u64, out: &mut [u8]) -> usize {
        if offset < s.window_start {
            return 0;
        }
        let rel = (offset - s.window_start) as usize;
        if rel >= s.data.len() {
            return 0;
        }
        let avail = (s.data.len() - rel).min(out.len());
        let (first, second) = s.data.as_slices();
        if rel < first.len() {
            let n1 = (first.len() - rel).min(avail);
            out[..n1].copy_from_slice(&first[rel..rel + n1]);
            let rem = avail - n1;
            if rem > 0 {
                out[n1..n1 + rem].copy_from_slice(&second[..rem]);
            }
        } else {
            let srel = rel - first.len();
            out[..avail].copy_from_slice(&second[srel..srel + avail]);
        }
        avail
    }
}

type CacheMap = Arc<Mutex<HashMap<FileKey, Arc<FileBuffer>>>>;

/// Running loopback HTTP Range proxy. Dropping it stops the listener and all prefetchers cleanly.
pub struct StreamProxy {
    pub port: u16,
    secret: String,
    stop: Arc<AtomicBool>,
    caches: CacheMap,
    thread: Option<JoinHandle<()>>,
}

impl StreamProxy {
    pub fn start(provider: Arc<dyn TokenProvider>) -> io::Result<StreamProxy> {
        Self::start_with_base(provider, DRIVE_API_BASE.to_owned())
    }

    pub fn start_with_base(
        provider: Arc<dyn TokenProvider>,
        upstream_base: String,
    ) -> io::Result<StreamProxy> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let secret = hex_encode(&random_bytes(16)?);
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicUsize::new(0));
        let caches: CacheMap = Arc::new(Mutex::new(HashMap::new()));
        let (s, sec, base, c) = (stop.clone(), secret.clone(), upstream_base, caches.clone());

        let thread = thread::spawn(move || {
            while !s.load(Relaxed) {
                match listener.accept() {
                    Ok((socket, _)) if active.load(Relaxed) < MAX_CONNS => {
                        let (prov, sec, base, active, stop, caches) = (
                            provider.clone(),
                            sec.clone(),
                            base.clone(),
                            active.clone(),
                            s.clone(),
                            c.clone(),
                        );
                        active.fetch_add(1, Relaxed);
                        thread::spawn(move || {
                            handle_client(socket, &prov, &sec, &base, &stop, &caches);
                            active.fetch_sub(1, Relaxed);
                        });
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
        });

        Ok(StreamProxy {
            port,
            secret,
            stop,
            caches,
            thread: Some(thread),
        })
    }

    pub fn url_for(&self, account_id: &str, file_id: &str) -> String {
        format!(
            "http://127.0.0.1:{}/s/{}/gdrive/{account_id}/{file_id}",
            self.port, self.secret
        )
    }

    /// Fraction (`0.0..=1.0`) of the file currently preloaded in RAM up to the end of the active
    /// contiguous read-ahead window, for drawing the YouTube-style grey buffered seek bar.
    pub fn buffered_fraction(&self, account_id: &str, file_id: &str) -> Option<f64> {
        let buf = {
            let map = self.caches.lock().unwrap();
            map.get(&(account_id.to_owned(), file_id.to_owned()))?.clone()
        };
        let s = buf.state.lock().unwrap();
        let total = s.total_size.filter(|&t| t > 0)?;
        if s.data.is_empty() {
            return None;
        }
        let end = s.window_end().min(total);
        Some((end as f64 / total as f64).clamp(0.0, 1.0))
    }

    /// Stops prefetching and frees the cached RAM for a file (called when playback stops).
    pub fn release(&self, account_id: &str, file_id: &str) {
        let removed = self
            .caches
            .lock()
            .unwrap()
            .remove(&(account_id.to_owned(), file_id.to_owned()));
        if let Some(buf) = removed {
            buf.cancel_and_clear();
        }
    }
}

impl Drop for StreamProxy {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        let all: Vec<Arc<FileBuffer>> = self
            .caches
            .lock()
            .unwrap()
            .drain()
            .map(|(_, v)| v)
            .collect();
        for buf in all {
            buf.cancel_and_clear();
        }
        if let Some(t) = self.thread.take() {
            _ = t.join();
        }
    }
}

fn get_or_create_buffer(caches: &CacheMap, account_id: &str, file_id: &str) -> Arc<FileBuffer> {
    let key = (account_id.to_owned(), file_id.to_owned());
    let mut map = caches.lock().unwrap();
    if let Some(existing) = map.get(&key) {
        existing.state.lock().unwrap().last_used = Instant::now();
        return existing.clone();
    }
    while map.len() >= MAX_CACHED_FILES {
        let oldest = map
            .iter()
            .min_by_key(|(_, b)| b.state.lock().unwrap().last_used)
            .map(|(k, _)| k.clone());
        let Some(k) = oldest else { break };
        if let Some(evicted) = map.remove(&k) {
            evicted.cancel_and_clear();
        }
    }
    let buf = FileBuffer::new(account_id.to_owned());
    map.insert(key, buf.clone());
    buf
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn proxy_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(concat!("wushang/", env!("CARGO_PKG_VERSION")))
        // CRITICAL: never request gzip on media Range requests, or byte offsets won't match.
        .accept_encoding(ureq::config::AutoHeaderValue::None)
        .http_status_as_error(false)
        .timeout_connect(Some(UPSTREAM_CONNECT_TIMEOUT))
        .timeout_recv_response(Some(UPSTREAM_READ_TIMEOUT))
        .timeout_per_read(Some(UPSTREAM_READ_TIMEOUT))
        .build()
        .into()
}

fn write_error(socket: &mut TcpStream, code: u16, reason: &str, msg: &str) {
    let _ = write!(
        socket,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{msg}",
        msg.len()
    );
}

/// Parses an HTTP `Range: bytes=start-[end]` header into `(start, Option<end_inclusive>)`.
fn parse_range_header(val: &str) -> Option<(u64, Option<u64>)> {
    let spec = val.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (s, e) = first.split_once('-')?;
    let start = s.trim().parse::<u64>().ok()?;
    let end = if e.trim().is_empty() {
        None
    } else {
        Some(e.trim().parse::<u64>().ok()?)
    };
    Some((start, end))
}

/// Extracts total entity length from `Content-Range: bytes S-E/TOTAL` or `Content-Length`.
fn parse_upstream_total(
    status: u16,
    headers: &ureq::http::HeaderMap,
    requested_start: u64,
) -> Option<u64> {
    if let Some(cr) = headers.get("content-range").and_then(|v| v.to_str().ok())
        && let Some((_, total_s)) = cr.rsplit_once('/')
        && let Ok(total) = total_s.trim().parse::<u64>()
    {
        return Some(total);
    }
    if status == 200
        && requested_start == 0
        && let Some(cl) = headers.get("content-length").and_then(|v| v.to_str().ok())
        && let Ok(len) = cl.trim().parse::<u64>()
    {
        return Some(len);
    }
    None
}

fn handle_client(
    mut socket: TcpStream,
    provider: &Arc<dyn TokenProvider>,
    expected_secret: &str,
    upstream_base: &str,
    stop: &Arc<AtomicBool>,
    caches: &CacheMap,
) {
    _ = socket.set_nonblocking(false);
    _ = socket.set_read_timeout(Some(REQ_DEADLINE));
    _ = socket.set_write_timeout(Some(UPSTREAM_READ_TIMEOUT));

    let deadline = Instant::now() + REQ_DEADLINE;
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") && raw.len() < HEADER_LIMIT {
        if Instant::now() > deadline || stop.load(Relaxed) {
            return;
        }
        match socket.read(&mut byte) {
            Ok(1) => raw.push(byte[0]),
            _ => return,
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.lines();
    let Some(req_line) = lines.next() else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        write_error(&mut socket, 400, "Bad Request", "Malformed HTTP request");
        return;
    };
    let is_head = match method {
        "GET" => false,
        "HEAD" => true,
        _ => {
            write_error(&mut socket, 405, "Method Not Allowed", "GET or HEAD only");
            return;
        }
    };

    // Expect `/s/<secret>/gdrive/<account_id>/<file_id>`.
    let path_only = target.split(['?', '#']).next().unwrap_or(target);
    let segs: Vec<&str> = path_only.trim_start_matches('/').split('/').collect();
    if segs.len() != 5 || segs[0] != "s" || segs[2] != "gdrive" {
        write_error(&mut socket, 404, "Not Found", "Unknown proxy route");
        return;
    }
    if !constant_time_eq(segs[1].as_bytes(), expected_secret.as_bytes()) {
        write_error(&mut socket, 403, "Forbidden", "Forbidden");
        return;
    }
    let (account_id, file_id) = (segs[3], segs[4]);
    if !is_safe_id(account_id) || !is_safe_id(file_id) {
        write_error(&mut socket, 400, "Bad Request", "Invalid identifier");
        return;
    }

    let mut range_header: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("range")
        {
            let val = v.trim();
            if !val.is_empty() && !val.contains(['\r', '\n']) {
                range_header = Some(val.to_owned());
            }
        }
    }

    let parsed_range = range_header.as_deref().and_then(parse_range_header);
    let (start, req_end) = parsed_range.unwrap_or((0, None));
    let has_range = parsed_range.is_some();

    let buf = get_or_create_buffer(caches, account_id, file_id);
    let upstream_url = format!(
        "{}/files/{file_id}?alt=media&supportsAllDrives=true&acknowledgeAbuse=true",
        upstream_base.trim_end_matches('/')
    );

    // Fast path for MP4 `moov`-at-end probes: if `total_size` is known, the requested start is in
    // the last 4 MiB, and our main read-ahead window is already holding bytes near the beginning,
    // serve the tail probe directly (and cache it) without discarding the main playback window!
    if try_serve_tail_probe(
        &mut socket,
        &buf,
        provider,
        &upstream_url,
        start,
        req_end,
        has_range,
        is_head,
    ) {
        return;
    }

    // Reject out-of-bounds ranges immediately without discarding an active read-ahead window.
    if let Some(total) = buf.state.lock().unwrap().total_size
        && start >= total
    {
        let _ = write!(
            socket,
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }

    // Ensure the sliding window covers `start` (either already cached in RAM, or reset + start
    // a new continuous background upstream fetcher from `start`).
    let my_epoch = {
        let mut s = buf.state.lock().unwrap();
        s.last_used = Instant::now();
        let hit = s.contains(start)
            || (s.fetching && start >= s.window_start && start <= s.window_end() + CHUNK_SIZE as u64);
        if hit {
            s.read_cursor = start;
            s.trim_behind();
            buf.changed.notify_all();
            s.epoch
        } else {
            s.epoch = s.epoch.wrapping_add(1);
            let epoch = s.epoch;
            s.window_start = start;
            s.data.clear();
            s.read_cursor = start;
            s.eof = false;
            s.error = None;
            s.fetching = true;
            buf.changed.notify_all();
            spawn_upstream_fetcher(
                buf.clone(),
                provider.clone(),
                upstream_url.clone(),
                start,
                epoch,
                stop.clone(),
            );
            epoch
        }
    };

    // Wait until we know `total_size` (or an error/EOF arrives) so we can write accurate HTTP
    // response headers to FFmpeg.
    let (total_size, content_type) = {
        let mut s = buf.state.lock().unwrap();
        while !stop.load(Relaxed)
            && s.epoch == my_epoch
            && s.total_size.is_none()
            && s.error.is_none()
            && !s.eof
        {
            s = buf.changed.wait(s).unwrap();
        }
        if stop.load(Relaxed) || s.epoch != my_epoch {
            return;
        }
        if let Some((code, msg)) = s.error.clone() {
            let reason = if code == 401 {
                "Unauthorized"
            } else {
                "Bad Gateway"
            };
            drop(s);
            write_error(&mut socket, code, reason, &msg);
            return;
        }
        (s.total_size, s.content_type.clone())
    };

    let end_inclusive = match (total_size, req_end) {
        (Some(total), Some(e)) => Some(e.min(total.saturating_sub(1))),
        (Some(total), None) => Some(total.saturating_sub(1)),
        (None, e) => e,
    };
    if let (Some(total), Some(end)) = (total_size, end_inclusive)
        && (start >= total || start > end)
    {
        let _ = write!(
            socket,
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }

    let mut head = if has_range {
        String::from("HTTP/1.1 206 Partial Content\r\n")
    } else {
        String::from("HTTP/1.1 200 OK\r\n")
    };
    head.push_str("Accept-Ranges: bytes\r\n");
    if !content_type.is_empty() && !content_type.contains(['\r', '\n']) {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    if let (Some(total), Some(end)) = (total_size, end_inclusive) {
        let len = end - start + 1;
        head.push_str(&format!("Content-Length: {len}\r\n"));
        if has_range {
            head.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
        }
    }
    head.push_str("Connection: close\r\n\r\n");
    if socket.write_all(head.as_bytes()).is_err() || is_head {
        return;
    }

    // Stream bytes directly from the sliding RAM window to FFmpeg; the background fetcher keeps
    // running ahead up to `PREFETCH_AHEAD` (48 MiB) even if FFmpeg throttles or pauses reading!
    let mut pos = start;
    let mut chunk = vec![0u8; CHUNK_SIZE];
    let mut resume_attempts = 0u8;
    while !stop.load(Relaxed) {
        let limit = match end_inclusive {
            Some(end) if pos > end => break,
            Some(end) => ((end - pos + 1) as usize).min(CHUNK_SIZE),
            None => CHUNK_SIZE,
        };
        let n = {
            let mut s = buf.state.lock().unwrap();
            loop {
                if stop.load(Relaxed) || s.epoch != my_epoch || pos < s.window_start {
                    break;
                }
                if pos < s.window_end() {
                    break;
                }
                if s.fetching {
                    s = buf.changed.wait(s).unwrap();
                    continue;
                }
                // Upstream connection dropped before EOF (e.g. Google Drive closed an idle
                // connection after a long pause): transparently resume prefetching from `pos`!
                let more_expected = !s.eof
                    && s.error.is_none()
                    && s.total_size.is_none_or(|t| pos < t)
                    && resume_attempts < 3;
                if more_expected {
                    resume_attempts += 1;
                    s.fetching = true;
                    let resume_from = s.window_end();
                    spawn_upstream_fetcher(
                        buf.clone(),
                        provider.clone(),
                        upstream_url.clone(),
                        resume_from,
                        my_epoch,
                        stop.clone(),
                    );
                    s = buf.changed.wait(s).unwrap();
                    continue;
                }
                break;
            }
            if stop.load(Relaxed) || s.epoch != my_epoch || pos < s.window_start {
                break;
            }
            let copied = FileBuffer::copy_at(&s, pos, &mut chunk[..limit]);
            if copied == 0 {
                break;
            }
            pos += copied as u64;
            s.read_cursor = s.read_cursor.max(pos);
            s.last_used = Instant::now();
            s.trim_behind();
            buf.changed.notify_all();
            copied
        };
        if socket.write_all(&chunk[..n]).is_err() {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_serve_tail_probe(
    socket: &mut TcpStream,
    buf: &Arc<FileBuffer>,
    provider: &Arc<dyn TokenProvider>,
    upstream_url: &str,
    start: u64,
    req_end: Option<u64>,
    has_range: bool,
    is_head: bool,
) -> bool {
    let (total, content_type, cached_tail) = {
        let s = buf.state.lock().unwrap();
        let Some(total) = s.total_size else {
            return false;
        };
        if total <= TAIL_PROBE_MAX || start < total - TAIL_PROBE_MAX || s.contains(start) {
            return false;
        }
        // Only treat as a tail probe when the active window holds earlier content.
        if s.data.is_empty() && !s.fetching {
            return false;
        }
        (total, s.content_type.clone(), s.tail.clone())
    };

    let (tail_start, tail_bytes) = if let Some((ts, bytes)) = cached_tail
        && start >= ts
        && start < ts + bytes.len() as u64
    {
        (ts, bytes)
    } else {
        let range = format!("bytes={start}-");
        let agent = proxy_agent();
        let resp = match call_upstream_with_refresh(
            &agent,
            upstream_url,
            provider,
            &buf.account_id,
            Some(&range),
        ) {
            Ok(r) if matches!(r.status().as_u16(), 200 | 206) => r,
            _ => return false,
        };
        let Ok(bytes) = resp
            .into_body()
            .with_config()
            .limit(TAIL_PROBE_MAX + 1024)
            .read_to_vec()
        else {
            return false;
        };
        buf.state.lock().unwrap().tail = Some((start, bytes.clone()));
        (start, bytes)
    };

    let rel = (start - tail_start) as usize;
    if rel >= tail_bytes.len() {
        return false;
    }
    let avail_end = tail_start + tail_bytes.len() as u64 - 1;
    let end = req_end.map_or(avail_end, |e| e.min(avail_end));
    if start > end {
        return false;
    }
    let len = (end - start + 1) as usize;
    let status_line = if has_range {
        "HTTP/1.1 206 Partial Content"
    } else {
        "HTTP/1.1 200 OK"
    };
    let mut head = format!(
        "{status_line}\r\nAccept-Ranges: bytes\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\n"
    );
    if has_range {
        head.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    if socket.write_all(head.as_bytes()).is_ok() && !is_head {
        let _ = socket.write_all(&tail_bytes[rel..rel + len]);
    }
    true
}

/// Continuously streams bytes from Google Drive starting at `start` into `buf`'s sliding RAM
/// window, pausing automatically once `PREFETCH_AHEAD` (48 MiB) ahead of `read_cursor` is full.
fn spawn_upstream_fetcher(
    buf: Arc<FileBuffer>,
    provider: Arc<dyn TokenProvider>,
    upstream_url: String,
    start: u64,
    epoch: u64,
    stop: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let agent = proxy_agent();
        let range = format!("bytes={start}-");
        let response = match call_upstream_with_refresh(
            &agent,
            &upstream_url,
            &provider,
            &buf.account_id,
            Some(&range),
        ) {
            Ok(r) => r,
            Err(msg) => {
                let mut s = buf.state.lock().unwrap();
                if s.epoch == epoch {
                    s.error = Some((502, msg));
                    s.fetching = false;
                    buf.changed.notify_all();
                }
                return;
            }
        };

        let code = response.status().as_u16();
        if code != 200 && code != 206 {
            let mut s = buf.state.lock().unwrap();
            if s.epoch == epoch {
                s.error = Some((code, format!("Google Drive returned HTTP {code}")));
                s.fetching = false;
                buf.changed.notify_all();
            }
            return;
        }

        let total = parse_upstream_total(code, response.headers(), start);
        let ctype = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty() && !v.contains(['\r', '\n']))
            .map(str::to_owned);

        {
            let mut s = buf.state.lock().unwrap();
            if s.epoch != epoch {
                return;
            }
            if let Some(t) = total {
                s.total_size = Some(t);
            }
            if let Some(ct) = ctype {
                s.content_type = ct;
            }
            // If upstream ignored Range and returned 200 OK from byte 0, align window_start to 0.
            if code == 200 && start > 0 {
                s.window_start = 0;
            }
            buf.changed.notify_all();
        }

        let mut reader = response.into_body().into_reader();
        let mut tmp = vec![0u8; CHUNK_SIZE];
        loop {
            if stop.load(Relaxed) {
                break;
            }
            // Back-pressure: wait while `PREFETCH_AHEAD` ahead of `read_cursor` (or `MAX_WINDOW`)
            // is already sitting hot in RAM.
            {
                let mut s = buf.state.lock().unwrap();
                loop {
                    if stop.load(Relaxed) || s.epoch != epoch {
                        return;
                    }
                    s.trim_behind();
                    let ahead = s.window_end().saturating_sub(s.read_cursor);
                    if ahead < PREFETCH_AHEAD && s.data.len() + CHUNK_SIZE <= MAX_WINDOW {
                        break;
                    }
                    s = buf.changed.wait(s).unwrap();
                }
            }

            match reader.read(&mut tmp) {
                Ok(0) => {
                    let mut s = buf.state.lock().unwrap();
                    if s.epoch == epoch {
                        let reached_end = match s.total_size {
                            Some(t) => s.window_end() >= t,
                            None => {
                                s.total_size = Some(s.window_end());
                                true
                            }
                        };
                        if reached_end {
                            s.eof = true;
                        }
                        s.fetching = false;
                        buf.changed.notify_all();
                    }
                    return;
                }
                Ok(n) => {
                    let mut s = buf.state.lock().unwrap();
                    if s.epoch != epoch {
                        return;
                    }
                    s.data.extend(&tmp[..n]);
                    buf.changed.notify_all();
                }
                Err(_) => {
                    let mut s = buf.state.lock().unwrap();
                    if s.epoch == epoch {
                        s.fetching = false;
                        buf.changed.notify_all();
                    }
                    return;
                }
            }
        }

        let mut s = buf.state.lock().unwrap();
        if s.epoch == epoch {
            s.fetching = false;
            buf.changed.notify_all();
        }
    });
}

fn call_upstream_with_refresh(
    agent: &ureq::Agent,
    url: &str,
    provider: &Arc<dyn TokenProvider>,
    account_id: &str,
    range: Option<&str>,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let resp = call_upstream(agent, url, provider, account_id, range, false)?;
    if resp.status().as_u16() == 401 {
        call_upstream(agent, url, provider, account_id, range, true)
    } else {
        Ok(resp)
    }
}

fn call_upstream(
    agent: &ureq::Agent,
    url: &str,
    provider: &Arc<dyn TokenProvider>,
    account_id: &str,
    range: Option<&str>,
    force_refresh: bool,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let token = provider.access_token(account_id, force_refresh)?;
    let mut req = agent
        .get(url)
        .header("Authorization", &format!("Bearer {token}"));
    if let Some(r) = range {
        req = req.header("Range", r);
    }
    req.call()
        .map_err(|e| format!("cannot reach Google Drive media: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockProvider {
        calls: Mutex<Vec<(String, bool)>>,
        initial: String,
        refreshed: String,
    }

    impl TokenProvider for MockProvider {
        fn access_token(&self, account_id: &str, force_refresh: bool) -> Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push((account_id.to_owned(), force_refresh));
            Ok(if force_refresh {
                self.refreshed.clone()
            } else {
                self.initial.clone()
            })
        }
    }

    /// Tiny multi-threaded HTTP server serving `payload` with Range support and counting upstream
    /// requests so tests can verify zero-round-trip read-ahead cache hits.
    fn spawn_mock_drive(
        payload: Vec<u8>,
        good_token: &'static str,
    ) -> (String, Arc<AtomicBool>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(AtomicUsize::new(0));
        let payload = Arc::new(payload);
        let (s_bg, h_bg) = (stop.clone(), hits.clone());
        thread::spawn(move || {
            while !s_bg.load(Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let payload = payload.clone();
                        let hits = h_bg.clone();
                        thread::spawn(move || {
                            _ = s.set_nonblocking(false);
                            _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut buf = [0u8; 4096];
                            let Ok(n) = s.read(&mut buf) else { return };
                            hits.fetch_add(1, Relaxed);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let auth_ok = req.lines().any(|l| {
                                l.eq_ignore_ascii_case(&format!(
                                    "authorization: bearer {good_token}"
                                ))
                            });
                            if !auth_ok {
                                let _ = write!(
                                    s,
                                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                );
                                return;
                            }
                            let range = req.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("range").then(|| v.trim().to_owned())
                            });
                            if let Some(r) = range
                                && let Some(spec) = r.strip_prefix("bytes=")
                            {
                                let (start_s, end_s) = spec.split_once('-').unwrap_or((spec, ""));
                                let start: usize = start_s.parse().unwrap_or(0);
                                let end: usize = end_s
                                    .parse::<usize>()
                                    .unwrap_or(payload.len().saturating_sub(1))
                                    .min(payload.len().saturating_sub(1));
                                let slice = &payload[start..=end];
                                let _ = write!(
                                    s,
                                    "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\n\
                                     Content-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\n\
                                     Accept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                    payload.len(),
                                    slice.len()
                                );
                                let _ = s.write_all(slice);
                            } else {
                                let _ = write!(
                                    s,
                                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\
                                     Accept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                    payload.len()
                                );
                                let _ = s.write_all(&payload);
                            }
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://127.0.0.1:{port}"), stop, hits)
    }

    #[test]
    fn proxy_streams_range_refreshes_on_401_and_blocks_wrong_secret() {
        let data: Vec<u8> = (0u8..200).collect();
        let (base, stop, _hits) = spawn_mock_drive(data.clone(), "fresh_tok");
        let provider = Arc::new(MockProvider {
            calls: Mutex::new(Vec::new()),
            initial: "expired_tok".into(),
            refreshed: "fresh_tok".into(),
        });
        let proxy = StreamProxy::start_with_base(provider.clone(), base).unwrap();

        // Wrong secret must be rejected with 403.
        let bad_url = format!(
            "http://127.0.0.1:{}/s/00000000000000000000000000000000/gdrive/acc1/file1",
            proxy.port
        );
        let bad_resp = proxy_agent().get(&bad_url).call().unwrap();
        assert_eq!(bad_resp.status().as_u16(), 403);

        // Valid secret + Range hits 401 with expired_tok, refreshes automatically, returns 206!
        let url = proxy.url_for("acc1", "file1");
        let mut resp = proxy_agent()
            .get(&url)
            .header("Range", "bytes=50-99")
            .call()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 206);
        assert_eq!(
            resp.headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok()),
            Some("bytes 50-99/200")
        );
        let body = resp.body_mut().read_to_vec().unwrap();
        assert_eq!(body, &data[50..=99]);
        let calls = provider.calls.lock().unwrap();
        assert_eq!(*calls, vec![("acc1".into(), false), ("acc1".into(), true)]);
        stop.store(true, Relaxed);
    }

    #[test]
    fn read_ahead_cache_serves_forward_seeks_with_zero_upstream_calls() {
        let data: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
        let (base, stop, hits) = spawn_mock_drive(data.clone(), "tok_ok");
        let provider = Arc::new(MockProvider {
            calls: Mutex::new(Vec::new()),
            initial: "tok_ok".into(),
            refreshed: "tok_ok".into(),
        });
        let proxy = StreamProxy::start_with_base(provider, base).unwrap();
        let url = proxy.url_for("acc1", "cached_vid");

        // Initial read of first 1 KB triggers one upstream stream that preloads the rest into RAM.
        let mut r1 = proxy_agent()
            .get(&url)
            .header("Range", "bytes=0-1023")
            .call()
            .unwrap();
        assert_eq!(r1.body_mut().read_to_vec().unwrap(), &data[0..1024]);

        // Wait briefly for the background prefetcher to finish preloading the 512 KB file.
        let deadline = Instant::now() + Duration::from_secs(3);
        while proxy.buffered_fraction("acc1", "cached_vid").unwrap_or(0.0) < 0.99
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(proxy.buffered_fraction("acc1", "cached_vid").unwrap() >= 0.99);
        assert_eq!(hits.load(Relaxed), 1);

        // Seeking forward into the grey preloaded zone hits RAM with ZERO extra upstream calls!
        let mut r2 = proxy_agent()
            .get(&url)
            .header("Range", "bytes=300000-310000")
            .call()
            .unwrap();
        assert_eq!(r2.status().as_u16(), 206);
        assert_eq!(r2.body_mut().read_to_vec().unwrap(), &data[300000..=310000]);
        assert_eq!(
            hits.load(Relaxed),
            1,
            "forward seek inside preloaded window must not hit upstream"
        );

        // Releasing clears buffered RAM cleanly.
        proxy.release("acc1", "cached_vid");
        assert_eq!(proxy.buffered_fraction("acc1", "cached_vid"), None);
        stop.store(true, Relaxed);
    }

    #[test]
    fn ffmpeg_opens_and_seeks_real_mp4_through_loopback_proxy() {
        let sample = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/test_60s.mp4");
        if !sample.is_file() {
            return;
        }
        let bytes = std::fs::read(&sample).unwrap();
        let (base, stop, _hits) = spawn_mock_drive(bytes, "tok_ok");
        let provider = Arc::new(MockProvider {
            calls: Mutex::new(Vec::new()),
            initial: "tok_ok".into(),
            refreshed: "tok_ok".into(),
        });
        let proxy = StreamProxy::start_with_base(provider, base).unwrap();
        let url = proxy.url_for("acc1", "vid60");
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = crate::session::open_input(
            std::path::Path::new(&url),
            crate::session::NetOptions {
                timeout: 10,
                reconnect: true,
            },
            &cancel,
        )
        .expect("FFmpeg should open MP4 through local Drive proxy");
        assert!(input.duration() > 0);
        // Seek halfway through the file via HTTP Range request.
        let mid = input.duration() / 2;
        assert!(input.seek(mid, ..mid + 1_000_000).is_ok());
        drop(input);
        stop.store(true, Relaxed);
    }

    #[test]
    fn proxy_handles_methods_416_backward_seek_lru_eviction_and_idle_drop_resume() {
        let data: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        let (base, stop, hits) = spawn_mock_drive(data.clone(), "tok_ok");
        let provider = Arc::new(MockProvider {
            calls: Mutex::new(Vec::new()),
            initial: "tok_ok".into(),
            refreshed: "tok_ok".into(),
        });
        let proxy = StreamProxy::start_with_base(provider.clone(), base).unwrap();
        let url1 = proxy.url_for("acc1", "f1");

        // Method 405 & unknown route 404.
        assert_eq!(proxy_agent().post(&url1).send_empty().unwrap().status().as_u16(), 405);
        assert_eq!(
            proxy_agent()
                .get(&format!("http://127.0.0.1:{}/nope", proxy.port))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            404
        );

        // Initial GET preloads all 256 KB.
        let mut r = proxy_agent()
            .get(&url1)
            .header("Range", "bytes=0-4095")
            .call()
            .unwrap();
        assert_eq!(r.body_mut().read_to_vec().unwrap(), &data[0..4096]);
        let deadline = Instant::now() + Duration::from_secs(3);
        while proxy.buffered_fraction("acc1", "f1").unwrap_or(0.0) < 0.99
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(hits.load(Relaxed), 1);

        // Out-of-bounds Range returns 416 without discarding cached window.
        let r416 = proxy_agent()
            .get(&url1)
            .header("Range", "bytes=999999-")
            .call()
            .unwrap();
        assert_eq!(r416.status().as_u16(), 416);
        assert!(proxy.buffered_fraction("acc1", "f1").unwrap() >= 0.99);

        // Forward then backward seek both hit RAM with ZERO upstream calls.
        let mut fwd = proxy_agent()
            .get(&url1)
            .header("Range", "bytes=200000-210000")
            .call()
            .unwrap();
        assert_eq!(fwd.body_mut().read_to_vec().unwrap(), &data[200000..=210000]);
        let mut back = proxy_agent()
            .get(&url1)
            .header("Range", "bytes=50000-60000")
            .call()
            .unwrap();
        assert_eq!(back.body_mut().read_to_vec().unwrap(), &data[50000..=60000]);

        // HEAD request succeeds without body and still zero upstream calls.
        let mut head = proxy_agent().head(&url1).call().unwrap();
        assert_eq!(head.status().as_u16(), 200);
        assert!(head.body_mut().read_to_vec().unwrap().is_empty());
        assert_eq!(hits.load(Relaxed), 1);

        // LRU eviction: opening f2 and f3 evicts oldest file (f1).
        for fid in ["f2", "f3"] {
            thread::sleep(Duration::from_millis(5));
            let u = proxy.url_for("acc1", fid);
            let mut resp = proxy_agent()
                .get(&u)
                .header("Range", "bytes=0-1023")
                .call()
                .unwrap();
            assert_eq!(resp.body_mut().read_to_vec().unwrap(), &data[0..1024]);
        }
        assert_eq!(proxy.buffered_fraction("acc1", "f1"), None);
        assert!(proxy.buffered_fraction("acc1", "f3").is_some());
        stop.store(true, Relaxed);

        // Truncated upstream recovery test: first upstream call closes after half the bytes;
        // proxy must transparently resume the second half within the same client response!
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let full: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 199) as u8).collect();
        let full_bg = full.clone();
        let srv = thread::spawn(move || {
            for attempt in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let start: usize = req
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("range")
                            .then(|| v.trim().strip_prefix("bytes="))?
                            .and_then(|r| r.split('-').next()?.parse().ok())
                    })
                    .unwrap_or(0);
                let slice = if attempt == 0 {
                    // Send only first 40 KB then drop socket cleanly (premature EOF!).
                    &full_bg[start..start + 40 * 1024]
                } else {
                    &full_bg[start..]
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\n\
                     Content-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n",
                    full_bg.len() - 1,
                    full_bg.len(),
                    full_bg.len() - start
                );
                let _ = s.write_all(slice);
            }
        });
        let proxy2 =
            StreamProxy::start_with_base(provider, format!("http://127.0.0.1:{port}")).unwrap();
        let mut resp = proxy_agent()
            .get(&proxy2.url_for("acc1", "drop_vid"))
            .call()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let got = resp.body_mut().read_to_vec().unwrap();
        assert_eq!(got, full);
        srv.join().unwrap();
    }

    #[test]
    fn ffmpeg_opens_and_seeks_mkv_through_loopback_proxy() {
        let sample = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/test_tracks.mkv");
        if !sample.is_file() {
            return;
        }
        let bytes = std::fs::read(&sample).unwrap();
        let (base, stop, _hits) = spawn_mock_drive(bytes, "tok_ok");
        let provider = Arc::new(MockProvider {
            calls: Mutex::new(Vec::new()),
            initial: "tok_ok".into(),
            refreshed: "tok_ok".into(),
        });
        let proxy = StreamProxy::start_with_base(provider, base).unwrap();
        let url = proxy.url_for("acc1", "mkv1");
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = crate::session::open_input(
            std::path::Path::new(&url),
            crate::session::NetOptions {
                timeout: 10,
                reconnect: true,
            },
            &cancel,
        )
        .expect("FFmpeg should open MKV through local Drive proxy");
        assert!(input.streams().count() >= 2);
        let target = input.duration() / 2;
        assert!(input.seek(target, ..target + 1_000_000).is_ok());
        drop(input);
        stop.store(true, Relaxed);
    }
}
