//! Google Drive REST API v3 client: account info, folder/view listing, shortcut resolution,
//! sibling subtitle discovery, WIC thumbnail decoding, and subtitle downloads.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::Interface;

use crate::library::{AUDIO_EXTS, MediaKind, VIDEO_EXTS};
use crate::thumbs::Thumbnail;

use super::crypto::percent_encode;
use super::http::{self, Timeouts};
use super::json::{self, JsonValue};

pub const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const SHORTCUT_MIME: &str = "application/vnd.google-apps.shortcut";
const SUBTITLE_EXTS: &[&str] = &["srt", "ass", "ssa", "vtt"];
const MAX_PAGES: usize = 5;
const PAGE_SIZE: usize = 200;
const API_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_API_BODY: usize = 16 << 20;
const MAX_THUMB_BYTES: usize = 8 << 20;
const MAX_SUB_BYTES: usize = 16 << 20;

/// Which Google Drive view or folder is being listed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DriveTarget {
    MyDrive,
    SharedWithMe,
    Starred,
    SharedDrives,
    AllVideos,
    Folder(String),
}

impl DriveTarget {
    pub fn label(&self) -> &'static str {
        match self {
            DriveTarget::MyDrive => "My Drive",
            DriveTarget::SharedWithMe => "Shared with me",
            DriveTarget::Starred => "Starred",
            DriveTarget::SharedDrives => "Shared Drives",
            DriveTarget::AllVideos => "All Videos",
            DriveTarget::Folder(_) => "Folder",
        }
    }

    pub fn cache_key(&self) -> String {
        match self {
            DriveTarget::MyDrive => "root".into(),
            DriveTarget::SharedWithMe => "shared".into(),
            DriveTarget::Starred => "starred".into(),
            DriveTarget::SharedDrives => "drives".into(),
            DriveTarget::AllVideos => "videos".into(),
            DriveTarget::Folder(id) => format!("folder:{id}"),
        }
    }
}

/// A subtitle file sitting beside a video in the same Google Drive folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudSubtitle {
    pub id: String,
    pub name: String,
}

/// One folder or playable media item returned by Google Drive.
#[derive(Clone, Debug, PartialEq)]
pub struct CloudItem {
    pub id: String,
    pub name: String,
    pub is_folder: bool,
    pub media_kind: Option<MediaKind>,
    pub size: Option<u64>,
    pub modified_time: Option<SystemTime>,
    pub duration_secs: Option<f64>,
    pub thumbnail_url: Option<String>,
    pub subtitles: Vec<CloudSubtitle>,
}

/// Distinguishes expired-token HTTP 401 from general errors so callers can refresh and retry once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiError {
    Unauthorized,
    Message(String),
}

impl ApiError {
    pub fn into_string(self) -> String {
        match self {
            ApiError::Unauthorized => {
                "Google Drive session expired. Reconnect your account.".into()
            }
            ApiError::Message(m) => m,
        }
    }
}

fn api_timeouts() -> Timeouts {
    Timeouts {
        connect: API_TIMEOUT,
        read: API_TIMEOUT,
    }
}

fn get_json(url: &str, access_token: &str) -> Result<JsonValue, ApiError> {
    let auth = format!("Bearer {access_token}");
    let mut response = http::request(
        "GET",
        url,
        &[("Authorization", auth.as_str())],
        None,
        api_timeouts(),
        false,
    )
    .map_err(|e| ApiError::Message(format!("cannot reach Google Drive: {e}")))?;
    let status = response.status;
    if status == 401 {
        return Err(ApiError::Unauthorized);
    }
    let body = response
        .read_to_string(MAX_API_BODY)
        .map_err(|e| ApiError::Message(format!("cannot read Google Drive response: {e}")))?;
    let parsed = json::parse(&body)
        .map_err(|_| ApiError::Message(format!("Google Drive returned HTTP {status}")))?;
    if status != 200 {
        let msg = parsed
            .get("error")
            .and_then(|e| e.get_str("message"))
            .unwrap_or("request failed");
        return Err(ApiError::Message(format!("Google Drive ({status}): {msg}")));
    }
    Ok(parsed)
}

/// Fetches the signed-in user's email and display name via Drive `about`.
pub fn fetch_about(access_token: &str) -> Result<(String, String), ApiError> {
    let url = format!("{DRIVE_API_BASE}/about?fields=user(emailAddress,displayName)");
    let parsed = get_json(&url, access_token)?;
    let user = parsed
        .get("user")
        .ok_or_else(|| ApiError::Message("Google Drive about response missing user".into()))?;
    let email = user
        .get_str("emailAddress")
        .filter(|s| !s.is_empty())
        .unwrap_or("google-drive")
        .to_owned();
    let display_name = user
        .get_str("displayName")
        .filter(|s| !s.is_empty())
        .unwrap_or(&email)
        .to_owned();
    Ok((email, display_name))
}

/// Lists folders and playable media files for `target`.
pub fn list_target(access_token: &str, target: &DriveTarget) -> Result<Vec<CloudItem>, ApiError> {
    if matches!(target, DriveTarget::SharedDrives) {
        return list_shared_drives(access_token);
    }
    let (query, order_by) = match target {
        DriveTarget::MyDrive => (
            "'root' in parents and trashed = false".to_owned(),
            "folder,name_natural",
        ),
        DriveTarget::Folder(id) => (
            format!("'{}' in parents and trashed = false", escape_query(id)),
            "folder,name_natural",
        ),
        DriveTarget::SharedWithMe => (
            "sharedWithMe = true and trashed = false".to_owned(),
            "folder,name_natural",
        ),
        DriveTarget::Starred => (
            "starred = true and trashed = false".to_owned(),
            "folder,name_natural",
        ),
        DriveTarget::AllVideos => (
            "mimeType contains 'video/' and trashed = false".to_owned(),
            "modifiedTime desc",
        ),
        DriveTarget::SharedDrives => unreachable!(),
    };

    let fields = "nextPageToken,files(id,name,mimeType,size,modifiedTime,thumbnailLink,videoMediaMetadata(width,height,durationMillis),shortcutDetails(targetId,targetMimeType))";
    let mut raw_files = Vec::new();
    let mut page_token: Option<String> = None;

    for _ in 0..MAX_PAGES {
        let mut url = format!(
            "{DRIVE_API_BASE}/files?q={}&fields={}&orderBy={}&pageSize={PAGE_SIZE}&supportsAllDrives=true&includeItemsFromAllDrives=true",
            percent_encode(&query),
            percent_encode(fields),
            percent_encode(order_by),
        );
        if let Some(tok) = &page_token {
            url.push_str("&pageToken=");
            url.push_str(&percent_encode(tok));
        }
        let parsed = get_json(&url, access_token)?;
        if let Some(files) = parsed.get("files").and_then(JsonValue::as_array) {
            raw_files.extend(files.iter().cloned());
        }
        match parsed.get_str("nextPageToken").filter(|s| !s.is_empty()) {
            Some(next) => page_token = Some(next.to_owned()),
            None => break,
        }
    }

    Ok(build_items_from_files(&raw_files))
}

fn list_shared_drives(access_token: &str) -> Result<Vec<CloudItem>, ApiError> {
    let mut items = Vec::new();
    let mut page_token: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut url = format!(
            "{DRIVE_API_BASE}/drives?pageSize=100&fields=nextPageToken,drives(id,name,createdTime)"
        );
        if let Some(tok) = &page_token {
            url.push_str("&pageToken=");
            url.push_str(&percent_encode(tok));
        }
        let parsed = get_json(&url, access_token)?;
        if let Some(drives) = parsed.get("drives").and_then(JsonValue::as_array) {
            for drive in drives {
                let (Some(id), Some(name)) = (drive.get_str("id"), drive.get_str("name")) else {
                    continue;
                };
                if !is_safe_id(id) {
                    continue;
                }
                items.push(CloudItem {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    is_folder: true,
                    media_kind: None,
                    size: None,
                    modified_time: drive.get_str("createdTime").and_then(parse_rfc3339),
                    duration_secs: None,
                    thumbnail_url: None,
                    subtitles: Vec::new(),
                });
            }
        }
        match parsed.get_str("nextPageToken").filter(|s| !s.is_empty()) {
            Some(next) => page_token = Some(next.to_owned()),
            None => break,
        }
    }
    Ok(items)
}

/// Converts raw Drive `files` JSON objects into filtered `CloudItem`s, resolving shortcuts and
/// pairing sibling subtitle files with their matching videos.
pub fn build_items_from_files(files: &[JsonValue]) -> Vec<CloudItem> {
    let mut folders = Vec::new();
    let mut media = Vec::new();
    let mut subtitle_files: Vec<CloudSubtitle> = Vec::new();

    for entry in files {
        let Some(raw_id) = entry.get_str("id") else {
            continue;
        };
        let Some(name) = entry.get_str("name").filter(|n| !n.is_empty()) else {
            continue;
        };
        let raw_mime = entry.get_str("mimeType").unwrap_or("");
        let (id, mime) = if raw_mime == SHORTCUT_MIME {
            let Some(sc) = entry.get("shortcutDetails") else {
                continue;
            };
            let Some(tid) = sc.get_str("targetId") else {
                continue;
            };
            let tmime = sc.get_str("targetMimeType").unwrap_or("");
            (tid, tmime)
        } else {
            (raw_id, raw_mime)
        };
        if !is_safe_id(id) {
            continue;
        }

        if mime == FOLDER_MIME {
            folders.push(CloudItem {
                id: id.to_owned(),
                name: name.to_owned(),
                is_folder: true,
                media_kind: None,
                size: None,
                modified_time: entry.get_str("modifiedTime").and_then(parse_rfc3339),
                duration_secs: None,
                thumbnail_url: None,
                subtitles: Vec::new(),
            });
            continue;
        }

        if is_subtitle_name(name) {
            subtitle_files.push(CloudSubtitle {
                id: id.to_owned(),
                name: name.to_owned(),
            });
            continue;
        }

        let Some(kind) = classify_media(name, mime) else {
            continue;
        };

        let duration_secs = entry
            .get("videoMediaMetadata")
            .and_then(|v| v.get("durationMillis"))
            .and_then(JsonValue::as_u64)
            .filter(|&ms| ms > 0)
            .map(|ms| ms as f64 / 1000.0);

        media.push(CloudItem {
            id: id.to_owned(),
            name: name.to_owned(),
            is_folder: false,
            media_kind: Some(kind),
            size: entry.get("size").and_then(JsonValue::as_u64),
            modified_time: entry.get_str("modifiedTime").and_then(parse_rfc3339),
            duration_secs,
            thumbnail_url: entry
                .get_str("thumbnailLink")
                .filter(|u| u.starts_with("https://"))
                .map(str::to_owned),
            subtitles: Vec::new(),
        });
    }

    // Match sibling subtitles by stem (`Movie.mkv` -> `Movie.srt`, `Movie.en.ass`, etc.).
    if !subtitle_files.is_empty() {
        let mut by_stem: HashMap<String, Vec<CloudSubtitle>> = HashMap::new();
        for sub in &subtitle_files {
            let stem = file_stem_lower(&sub.name);
            by_stem.entry(stem).or_default().push(sub.clone());
        }
        for item in &mut media {
            if item.media_kind != Some(MediaKind::Video) {
                continue;
            }
            let stem = file_stem_lower(&item.name);
            if stem.is_empty() {
                continue;
            }
            let prefix = format!("{stem}.");
            for sub in &subtitle_files {
                let sub_stem = file_stem_lower(&sub.name);
                if sub_stem == stem || sub_stem.starts_with(&prefix) {
                    item.subtitles.push(sub.clone());
                }
            }
        }
        let _ = by_stem;
    }

    folders.extend(media);
    folders
}

/// Fetches a Drive `thumbnailLink`, decodes it with WIC, and center-crops to premultiplied BGRA.
pub fn download_thumbnail(
    access_token: &str,
    thumbnail_url: &str,
    width: u32,
    height: u32,
) -> Result<Option<Thumbnail>, ApiError> {
    if !thumbnail_url.starts_with("https://") || width == 0 || height == 0 {
        return Ok(None);
    }
    let sized = upgrade_thumbnail_size(thumbnail_url);
    let auth = format!("Bearer {access_token}");
    let mut response = http::request(
        "GET",
        &sized,
        &[("Authorization", auth.as_str())],
        None,
        api_timeouts(),
        false,
    )
    .map_err(|e| ApiError::Message(format!("thumbnail fetch failed: {e}")))?;
    // Some signed googleusercontent thumbnail links reject an Authorization header; retry once
    // without it before treating 401 as an expired Drive token.
    if matches!(response.status, 400 | 401 | 403) {
        response = http::request("GET", &sized, &[], None, api_timeouts(), false)
            .map_err(|e| ApiError::Message(format!("thumbnail fetch failed: {e}")))?;
    }
    if response.status == 401 {
        return Err(ApiError::Unauthorized);
    }
    if response.status != 200 {
        return Ok(None);
    }
    let bytes = response
        .read_to_vec(MAX_THUMB_BYTES)
        .map_err(|e| ApiError::Message(format!("thumbnail read failed: {e}")))?;
    Ok(decode_cover_bgra(&bytes, width, height))
}

/// Downloads a sibling subtitle file from Drive into `dest`.
pub fn download_subtitle(access_token: &str, file_id: &str, dest: &Path) -> Result<(), ApiError> {
    if !is_safe_id(file_id) {
        return Err(ApiError::Message("invalid Drive subtitle ID".into()));
    }
    let url = format!(
        "{DRIVE_API_BASE}/files/{file_id}?alt=media&supportsAllDrives=true&acknowledgeAbuse=true"
    );
    let auth = format!("Bearer {access_token}");
    let mut response = http::request(
        "GET",
        &url,
        &[("Authorization", auth.as_str())],
        None,
        api_timeouts(),
        false,
    )
    .map_err(|e| ApiError::Message(format!("subtitle fetch failed: {e}")))?;
    if response.status == 401 {
        return Err(ApiError::Unauthorized);
    }
    if response.status != 200 {
        return Err(ApiError::Message(format!(
            "Drive subtitle download returned HTTP {}",
            response.status
        )));
    }
    let bytes = response
        .read_to_vec(MAX_SUB_BYTES)
        .map_err(|e| ApiError::Message(format!("subtitle read failed: {e}")))?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| ApiError::Message(format!("cannot create subtitle cache dir: {e}")))?;
    }
    crate::library::write_replacing(dest, &bytes)
        .map_err(|e| ApiError::Message(format!("cannot save Drive subtitle: {e}")))?;
    Ok(())
}

struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn ensure_com() -> Option<ComGuard> {
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr.is_ok() {
        Some(ComGuard(true))
    } else if hr == RPC_E_CHANGED_MODE {
        Some(ComGuard(false))
    } else {
        None
    }
}

/// Decodes `bytes` with WIC (matching `dialog.rs`), scales to cover `width x height`,
/// center-crops, and converts to premultiplied 32bpp BGRA (`GUID_WICPixelFormat32bppPBGRA`).
pub fn decode_cover_bgra(bytes: &[u8], width: u32, height: u32) -> Option<Thumbnail> {
    if bytes.is_empty() || width == 0 || height == 0 {
        return None;
    }
    let _com = ensure_com()?;
    decode_cover_bgra_wic(bytes, width, height).ok().flatten()
}

fn decode_cover_bgra_wic(
    bytes: &[u8],
    width: u32,
    height: u32,
) -> windows::core::Result<Option<Thumbnail>> {
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = wic.CreateStream()?;
        stream.InitializeFromMemory(bytes)?;
        let decoder = wic.CreateDecoderFromStream(
            &stream,
            std::ptr::null(),
            WICDecodeMetadataCacheOnDemand,
        )?;
        let frame = decoder.GetFrame(0)?;
        let (mut sw, mut sh) = (0u32, 0u32);
        frame.GetSize(&mut sw, &mut sh)?;
        if sw == 0 || sh == 0 {
            return Ok(None);
        }
        let scale = f64::max(
            f64::from(width) / f64::from(sw),
            f64::from(height) / f64::from(sh),
        );
        let cw = ((f64::from(sw) * scale).round() as u32).max(width);
        let ch = ((f64::from(sh) * scale).round() as u32).max(height);
        if cw > 4096 || ch > 4096 {
            return Ok(None);
        }

        let source: IWICBitmapSource = frame.cast()?;
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&source, cw, ch, WICBitmapInterpolationModeFant)?;
        let scaled: IWICBitmapSource = scaler.cast()?;

        let clip_rect = WICRect {
            X: ((cw - width) / 2) as i32,
            Y: ((ch - height) / 2) as i32,
            Width: width as i32,
            Height: height as i32,
        };
        let clipper = wic.CreateBitmapClipper()?;
        clipper.Initialize(&scaled, &clip_rect)?;
        let cropped: IWICBitmapSource = clipper.cast()?;

        let converter = wic.CreateFormatConverter()?;
        converter.Initialize(
            &cropped,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )?;

        let stride = width.checked_mul(4).unwrap_or(0);
        let byte_len = stride.checked_mul(height).unwrap_or(0) as usize;
        let mut bgra = vec![0u8; byte_len];
        converter.CopyPixels(std::ptr::null(), stride, &mut bgra)?;
        Ok(Some(Thumbnail {
            width,
            height,
            bgra,
        }))
    }
}

fn upgrade_thumbnail_size(url: &str) -> String {
    if let Some((base, suffix)) = url.rsplit_once("=s")
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return format!("{base}=s480");
    }
    url.to_owned()
}

pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn escape_query(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

fn classify_media(name: &str, mime: &str) -> Option<MediaKind> {
    if let Some(ext) = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
    {
        if VIDEO_EXTS.contains(&ext.as_str()) {
            return Some(MediaKind::Video);
        }
        if AUDIO_EXTS.contains(&ext.as_str()) {
            return Some(MediaKind::Audio);
        }
    }
    if mime.starts_with("video/") {
        Some(MediaKind::Video)
    } else if mime.starts_with("audio/") {
        Some(MediaKind::Audio)
    } else {
        None
    }
}

fn is_subtitle_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SUBTITLE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

fn file_stem_lower(name: &str) -> String {
    Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Parses RFC 3339 timestamps such as `2026-11-15T21:52:01.123Z` into `SystemTime`.
pub fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't') {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u64 = s.get(11..13)?.parse().ok()?;
    let min: u64 = s.get(14..16)?.parse().ok()?;
    let sec: u64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + (hour * 3600 + min * 60 + sec) as i64;
    if secs < 0 {
        return None;
    }
    Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
}

/// Howard Hinnant's civil-to-days algorithm: days since 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(m);
    let d = u64::from(d);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_test_png(width: u32, height: u32, bgr: [u8; 3]) -> Vec<u8> {
        let _com = ensure_com().unwrap();
        let tmp = std::env::temp_dir().join(format!(
            "wushang-wic-test-{}.png",
            super::super::crypto::hex_encode(&super::super::crypto::random_bytes(8).unwrap())
        ));
        let pixels: Vec<u8> = std::iter::repeat_n(bgr, (width * height) as usize)
            .flatten()
            .collect();
        unsafe {
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();
            let stream = wic.CreateStream().unwrap();
            stream
                .InitializeFromFilename(
                    &windows::core::HSTRING::from(tmp.as_os_str()),
                    windows::Win32::Foundation::GENERIC_WRITE.0,
                )
                .unwrap();
            let encoder = wic
                .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())
                .unwrap();
            encoder
                .Initialize(&stream, WICBitmapEncoderNoCache)
                .unwrap();
            let mut frame = None;
            encoder
                .CreateNewFrame(&mut frame, std::ptr::null_mut())
                .unwrap();
            let frame = frame.unwrap();
            frame.Initialize(None).unwrap();
            frame.SetSize(width, height).unwrap();
            let mut fmt = GUID_WICPixelFormat24bppBGR;
            frame.SetPixelFormat(&mut fmt).unwrap();
            frame.WritePixels(height, width * 3, &pixels).unwrap();
            frame.Commit().unwrap();
            encoder.Commit().unwrap();
        }
        let bytes = std::fs::read(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        bytes
    }

    #[test]
    fn parses_drive_listing_shortcuts_and_sibling_subtitles() {
        let json = r#"{
            "files": [
                {
                    "id": "folder_1",
                    "name": "Movies",
                    "mimeType": "application/vnd.google-apps.folder",
                    "modifiedTime": "2026-11-15T10:00:00.000Z"
                },
                {
                    "id": "vid_1",
                    "name": "Inception.mkv",
                    "mimeType": "application/octet-stream",
                    "size": "4294967296",
                    "modifiedTime": "2026-11-15T12:30:00Z",
                    "thumbnailLink": "https://lh3.googleusercontent.com/abc=s220",
                    "videoMediaMetadata": {"width": 1920, "height": 1080, "durationMillis": "8880000"}
                },
                {
                    "id": "sub_1",
                    "name": "Inception.en.srt",
                    "mimeType": "text/plain"
                },
                {
                    "id": "sub_2",
                    "name": "Inception.ass",
                    "mimeType": "text/plain"
                },
                {
                    "id": "doc_1",
                    "name": "Notes.pdf",
                    "mimeType": "application/pdf"
                },
                {
                    "id": "sc_1",
                    "name": "Shortcut Video.mp4",
                    "mimeType": "application/vnd.google-apps.shortcut",
                    "shortcutDetails": {
                        "targetId": "real_vid_2",
                        "targetMimeType": "video/mp4"
                    }
                }
            ]
        }"#;
        let parsed = json::parse(json).unwrap();
        let files = parsed.get("files").unwrap().as_array().unwrap();
        let items = build_items_from_files(files);
        assert_eq!(items.len(), 3);
        assert!(items[0].is_folder);
        assert_eq!(items[0].name, "Movies");

        assert_eq!(items[1].id, "vid_1");
        assert_eq!(items[1].media_kind, Some(MediaKind::Video));
        assert_eq!(items[1].duration_secs, Some(8880.0));
        assert_eq!(items[1].subtitles.len(), 2);
        assert_eq!(items[1].subtitles[0].id, "sub_1");

        assert_eq!(items[2].id, "real_vid_2");
        assert_eq!(items[2].media_kind, Some(MediaKind::Video));
    }

    #[test]
    fn parses_rfc3339_timestamps() {
        let t = parse_rfc3339("1970-01-02T00:00:00Z").unwrap();
        assert_eq!(t.duration_since(UNIX_EPOCH).unwrap().as_secs(), 86_400);
        assert!(parse_rfc3339("2026-11-15T21:52:01.123Z").is_some());
        assert!(parse_rfc3339("not-a-date").is_none());
    }

    #[test]
    fn upgrades_google_thumbnail_size() {
        assert_eq!(
            upgrade_thumbnail_size("https://lh3.googleusercontent.com/xyz=s220"),
            "https://lh3.googleusercontent.com/xyz=s480"
        );
        assert_eq!(
            upgrade_thumbnail_size("https://example.com/thumb.jpg"),
            "https://example.com/thumb.jpg"
        );
    }

    #[test]
    fn decode_cover_bgra_scales_and_crops_real_png() {
        let png_bytes = encode_test_png(160, 120, [50, 100, 200]);
        let thumb = decode_cover_bgra(&png_bytes, 400, 225).unwrap();
        assert_eq!((thumb.width, thumb.height), (400, 225));
        assert_eq!(thumb.bgra.len(), 400 * 225 * 4);
        // Premultiplied BGRA order: B=50, G=100, R=200, A=255.
        assert_eq!(&thumb.bgra[0..4], &[50, 100, 200, 255]);
    }
}
