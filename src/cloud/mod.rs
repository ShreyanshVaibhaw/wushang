//! Cloud Drive support (Google Drive): canonical `gdrive://` URIs, OAuth 2.0 + PKCE sign-in,
//! atomic 0600 token persistence, background folder/thumbnail/subtitle workers, and lazy loopback
//! HTTP Range proxy for zero-copy FFmpeg streaming.
//!
//! Zero threads are spawned and zero sockets are bound until the user interacts with Cloud or
//! plays a `gdrive://` item.

pub mod crypto;
pub mod gdrive;
pub mod json;
pub mod oauth;
pub mod proxy;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::library::MediaKind;
use crate::thumbs::Thumbnail;

pub use gdrive::{CloudItem, CloudSubtitle, DriveTarget};
pub use oauth::OAuthClient;
use proxy::{StreamProxy, TokenProvider};

pub const CLOUD_SCHEME: &str = "gdrive://";
const CLOUD_FILE: &str = "cloud.txt";
const CLOUD_HEADER: &str = "# wushang cloud state v1";
/// Refresh access tokens proactively when fewer than this many seconds remain.
const REFRESH_MARGIN_SECS: u64 = 60;

/// UI-facing summary of a connected Google Drive account (contains no secrets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudAccountInfo {
    pub id: String,
    pub email: String,
    pub display_name: String,
}

#[derive(Clone, Debug)]
struct StoredAccount {
    id: String,
    email: String,
    display_name: String,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    access_token: String,
    expires_at: u64,
}

impl StoredAccount {
    fn info(&self) -> CloudAccountInfo {
        CloudAccountInfo {
            id: self.id.clone(),
            email: self.email.clone(),
            display_name: self.display_name.clone(),
        }
    }

    fn oauth_client(&self) -> OAuthClient {
        OAuthClient {
            client_id: self.client_id.clone(),
            client_secret: self.client_secret.clone(),
        }
    }
}

#[derive(Clone, Debug)]
struct CachedMeta {
    name: String,
    thumbnail_url: Option<String>,
    subtitles: Vec<CloudSubtitle>,
}

/// Process-wide token store and lazy loopback proxy so `session::open_input` can resolve
/// `gdrive://` URIs cleanly from background opening threads.
static GLOBAL_STORE: Mutex<Option<Arc<TokenStore>>> = Mutex::new(None);
static GLOBAL_PROXY: Mutex<Option<StreamProxy>> = Mutex::new(None);

struct StoreInner {
    dir: PathBuf,
    oauth_client: Option<OAuthClient>,
    accounts: Vec<StoredAccount>,
    meta: HashMap<PathBuf, CachedMeta>,
}

struct TokenStore {
    inner: Mutex<StoreInner>,
}

impl TokenStore {
    fn load(dir: &Path) -> Arc<TokenStore> {
        let mut inner = StoreInner {
            dir: dir.to_path_buf(),
            oauth_client: None,
            accounts: Vec::new(),
            meta: HashMap::new(),
        };
        if let Ok(bytes) = fs::read(dir.join(CLOUD_FILE)) {
            parse_cloud_file(&String::from_utf8_lossy(&bytes), &mut inner);
        }
        Arc::new(TokenStore {
            inner: Mutex::new(inner),
        })
    }

    fn save_locked(inner: &StoreInner) {
        let mut out = format!("{CLOUD_HEADER}\n");
        let mut put = |fields: &[&str]| {
            if !fields.iter().any(|f| f.contains(['\t', '\n', '\r'])) {
                out.push_str(&fields.join("\t"));
                out.push('\n');
            }
        };
        if let Some(c) = &inner.oauth_client {
            put(&["client", &c.client_id, &c.client_secret]);
        }
        for a in &inner.accounts {
            put(&[
                "account",
                &a.id,
                &a.email,
                &a.display_name,
                &a.client_id,
                &a.client_secret,
                &a.refresh_token,
                &a.access_token,
                &a.expires_at.to_string(),
            ]);
        }
        if let Err(e) = write_secret_file(&inner.dir.join(CLOUD_FILE), out.as_bytes()) {
            eprintln!("wushang: can't save cloud state: {e}");
        }
    }

    fn accounts(&self) -> Vec<CloudAccountInfo> {
        self.inner
            .lock()
            .unwrap()
            .accounts
            .iter()
            .map(StoredAccount::info)
            .collect()
    }

    fn configured_client(&self) -> Option<OAuthClient> {
        if let Some(saved) = self.inner.lock().unwrap().oauth_client.clone() {
            return Some(saved);
        }
        if let Ok(id) = std::env::var("WUSHANG_GDRIVE_CLIENT_ID")
            && !id.trim().is_empty()
        {
            let secret = std::env::var("WUSHANG_GDRIVE_CLIENT_SECRET").unwrap_or_default();
            return Some(OAuthClient {
                client_id: id.trim().to_owned(),
                client_secret: secret.trim().to_owned(),
            });
        }
        if let Some(id) = option_env!("WUSHANG_GDRIVE_CLIENT_ID")
            && !id.is_empty()
        {
            return Some(OAuthClient {
                client_id: id.to_owned(),
                client_secret: option_env!("WUSHANG_GDRIVE_CLIENT_SECRET")
                    .unwrap_or("")
                    .to_owned(),
            });
        }
        None
    }

    fn save_client(&self, client: OAuthClient) {
        let mut s = self.inner.lock().unwrap();
        s.oauth_client = Some(client);
        Self::save_locked(&s);
    }

    fn upsert_account(&self, account: StoredAccount) -> CloudAccountInfo {
        let info = account.info();
        let mut s = self.inner.lock().unwrap();
        if let Some(existing) = s
            .accounts
            .iter_mut()
            .find(|a| a.id == account.id || a.email.eq_ignore_ascii_case(&account.email))
        {
            *existing = account;
        } else {
            s.accounts.push(account);
        }
        Self::save_locked(&s);
        info
    }

    fn remove_account(&self, account_id: &str) {
        let mut s = self.inner.lock().unwrap();
        s.accounts.retain(|a| a.id != account_id);
        Self::save_locked(&s);
    }

    fn remember_items(&self, account_id: &str, items: &[CloudItem]) {
        let mut s = self.inner.lock().unwrap();
        for item in items {
            if item.is_folder {
                continue;
            }
            let path = PathBuf::from(cloud_uri(account_id, &item.id));
            s.meta.insert(
                path,
                CachedMeta {
                    name: item.name.clone(),
                    thumbnail_url: item.thumbnail_url.clone(),
                    subtitles: item.subtitles.clone(),
                },
            );
        }
    }

    fn display_name(&self, path: &Path) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .meta
            .get(path)
            .map(|m| m.name.clone())
    }

    fn thumbnail_url(&self, path: &Path) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .meta
            .get(path)
            .and_then(|m| m.thumbnail_url.clone())
    }

    fn subtitles_for(&self, path: &Path) -> Vec<CloudSubtitle> {
        self.inner
            .lock()
            .unwrap()
            .meta
            .get(path)
            .map(|m| m.subtitles.clone())
            .unwrap_or_default()
    }
}

impl TokenProvider for TokenStore {
    fn access_token(&self, account_id: &str, force_refresh: bool) -> Result<String, String> {
        let (client, refresh_token, current, valid) = {
            let s = self.inner.lock().unwrap();
            let acc = s
                .accounts
                .iter()
                .find(|a| a.id == account_id)
                .ok_or_else(|| "Google Drive account is not connected.".to_owned())?;
            let now = oauth::now_unix();
            let valid = !force_refresh
                && !acc.access_token.is_empty()
                && acc.expires_at > now.saturating_add(REFRESH_MARGIN_SECS);
            (
                acc.oauth_client(),
                acc.refresh_token.clone(),
                acc.access_token.clone(),
                valid,
            )
        };
        if valid {
            return Ok(current);
        }
        if refresh_token.is_empty() {
            return Err("Google Drive session expired. Please reconnect your account.".into());
        }
        let refreshed = oauth::refresh_access_token(&client, &refresh_token)?;
        let mut s = self.inner.lock().unwrap();
        if let Some(acc) = s.accounts.iter_mut().find(|a| a.id == account_id) {
            acc.access_token = refreshed.access_token.clone();
            acc.expires_at = refreshed.expires_at;
            if let Some(rt) = refreshed.refresh_token {
                acc.refresh_token = rt;
            }
            Self::save_locked(&s);
        }
        Ok(refreshed.access_token)
    }
}

fn parse_cloud_file(text: &str, inner: &mut StoreInner) {
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields[..] {
            ["client", id, secret] if !id.is_empty() => {
                inner.oauth_client = Some(OAuthClient {
                    client_id: id.to_owned(),
                    client_secret: secret.to_owned(),
                });
            }
            ["account", id, email, name, cid, csec, rtok, atok, exp]
                if gdrive::is_safe_id(id) && !cid.is_empty() =>
            {
                let expires_at = exp.parse().unwrap_or(0);
                if !inner.accounts.iter().any(|a| a.id == id) {
                    inner.accounts.push(StoredAccount {
                        id: id.to_owned(),
                        email: email.to_owned(),
                        display_name: name.to_owned(),
                        client_id: cid.to_owned(),
                        client_secret: csec.to_owned(),
                        refresh_token: rtok.to_owned(),
                        access_token: atok.to_owned(),
                        expires_at,
                    });
                }
            }
            _ => {}
        }
    }
}

fn write_secret_file(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut name = file.as_os_str().to_owned();
    name.push(".tmp");
    let tmp = PathBuf::from(name);
    {
        use std::io::Write;
        let mut f = fs::File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, file)
}

/// Whether `s` is a valid canonical Google Drive media URI (`gdrive://<account>/<file_id>`).
pub fn is_cloud_url(s: &str) -> bool {
    parse_cloud_uri(s).is_some()
}

/// Whether `path` holds a canonical `gdrive://` media URI.
pub fn is_cloud_path(path: &Path) -> bool {
    path.to_str().is_some_and(is_cloud_url)
}

/// Splits `gdrive://<account_id>/<file_id>`, validating both identifiers strictly.
pub fn parse_cloud_uri(s: &str) -> Option<(&str, &str)> {
    let rest = s.strip_prefix(CLOUD_SCHEME)?;
    let (account, file) = rest.split_once('/')?;
    if !file.contains('/') && gdrive::is_safe_id(account) && gdrive::is_safe_id(file) {
        Some((account, file))
    } else {
        None
    }
}

/// Canonical URI for a Drive media file.
pub fn cloud_uri(account_id: &str, file_id: &str) -> String {
    format!("{CLOUD_SCHEME}{account_id}/{file_id}")
}

/// Browser link for a Drive file ("Open in Browser").
pub fn drive_web_url(path: &Path) -> Option<String> {
    let (_, file_id) = parse_cloud_uri(path.to_str()?)?;
    Some(format!("https://drive.google.com/file/d/{file_id}/view"))
}

/// Human-readable file name for a cached `gdrive://` item, if known.
pub fn lookup_display_name(path: &Path) -> Option<String> {
    let store = GLOBAL_STORE.lock().unwrap().clone()?;
    store.display_name(path)
}

/// Resolves a canonical `gdrive://` path to the private local loopback HTTP proxy URL for FFmpeg,
/// starting the proxy lazily on first call.
pub fn resolve_playback_url(path: &Path) -> Result<String, String> {
    let raw = path
        .to_str()
        .ok_or_else(|| "invalid Google Drive address".to_owned())?;
    let (account_id, file_id) =
        parse_cloud_uri(raw).ok_or_else(|| "malformed Google Drive address".to_owned())?;
    let store = GLOBAL_STORE
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "Google Drive is not initialised".to_owned())?;
    // Verify the account exists before binding a proxy socket.
    let _ = store.access_token(account_id, false)?;
    let mut guard = GLOBAL_PROXY.lock().unwrap();
    if guard.is_none() {
        let proxy = StreamProxy::start(store)
            .map_err(|e| format!("cannot start Google Drive stream proxy: {e}"))?;
        *guard = Some(proxy);
    }
    Ok(guard.as_ref().unwrap().url_for(account_id, file_id))
}

/// Fraction (`0.0..=1.0`) of a `gdrive://` stream currently preloaded in RAM by the local
/// read-ahead proxy, for rendering the grey buffered region on the seek bar.
pub fn buffered_fraction(path: &Path) -> Option<f64> {
    let (account_id, file_id) = parse_cloud_uri(path.to_str()?)?;
    let guard = GLOBAL_PROXY.lock().unwrap();
    guard.as_ref()?.buffered_fraction(account_id, file_id)
}

/// Releases the read-ahead RAM buffer for a `gdrive://` stream when playback stops or switches.
pub fn release_stream(path: &Path) {
    let Some((account_id, file_id)) = path.to_str().and_then(parse_cloud_uri) else {
        return;
    };
    let guard = GLOBAL_PROXY.lock().unwrap();
    if let Some(proxy) = guard.as_ref() {
        proxy.release(account_id, file_id);
    }
}

/// Deterministic, filesystem-safe account ID from an email address.
fn account_id_from_email(email: &str) -> String {
    let hash = crypto::sha256(email.trim().to_ascii_lowercase().as_bytes());
    format!("gd_{}", crypto::hex_encode(&hash[..8]))
}

/// Events produced by background cloud operations for `main.rs` to consume on the UI thread.
pub enum CloudEvent {
    AuthFinished(Result<CloudAccountInfo, String>),
    Listed {
        account: String,
        target: DriveTarget,
        result: Result<Vec<CloudItem>, String>,
    },
    ThumbnailReady {
        path: PathBuf,
        thumb: Option<Option<Thumbnail>>,
    },
    SubtitlesReady {
        media: PathBuf,
        files: Vec<PathBuf>,
    },
}

enum WorkerReq {
    List {
        account: String,
        target: DriveTarget,
    },
    Thumbnail {
        path: PathBuf,
        width: u32,
        height: u32,
    },
    Subtitles {
        media: PathBuf,
        subs: Vec<CloudSubtitle>,
    },
}

/// Coordinates Google Drive auth, background folder/thumbnail/subtitle fetches, and token storage.
/// Lazily spawns worker threads only when Cloud is actually used.
pub struct CloudManager {
    dir: PathBuf,
    store: Arc<TokenStore>,
    worker: Option<Sender<WorkerReq>>,
    events_tx: Sender<CloudEvent>,
    events_rx: Receiver<CloudEvent>,
    auth_cancel: Option<Arc<AtomicBool>>,
    thumbs_in_flight: HashSet<PathBuf>,
}

impl CloudManager {
    pub fn load(dir: &Path) -> CloudManager {
        let store = TokenStore::load(dir);
        *GLOBAL_STORE.lock().unwrap() = Some(store.clone());
        let (events_tx, events_rx) = channel();
        CloudManager {
            dir: dir.to_path_buf(),
            store,
            worker: None,
            events_tx,
            events_rx,
            auth_cancel: None,
            thumbs_in_flight: HashSet::new(),
        }
    }

    pub fn accounts(&self) -> Vec<CloudAccountInfo> {
        self.store.accounts()
    }

    pub fn configured_client(&self) -> Option<OAuthClient> {
        self.store.configured_client()
    }

    /// Starts Google OAuth 2.0 + PKCE in the system browser; completion arrives as
    /// [`CloudEvent::AuthFinished`].
    pub fn start_auth(&mut self, client: OAuthClient) -> Result<(), String> {
        self.cancel_auth();
        self.store.save_client(client.clone());
        let pending = oauth::PendingAuth::start(client.clone())?;
        let auth_url = pending.auth_url.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.auth_cancel = Some(cancel.clone());

        let store = self.store.clone();
        let tx = self.events_tx.clone();
        thread::spawn(move || {
            let outcome = pending.wait_and_exchange(&cancel).and_then(|tokens| {
                let (email, display_name) = gdrive::fetch_about(&tokens.access_token)
                    .map_err(gdrive::ApiError::into_string)?;
                let id = account_id_from_email(&email);
                let refresh_token = tokens.refresh_token.unwrap_or_default();
                if refresh_token.is_empty() {
                    return Err(
                        "Google did not return a refresh token. Revoke app access in your Google Account and try again."
                            .into(),
                    );
                }
                let info = store.upsert_account(StoredAccount {
                    id,
                    email,
                    display_name,
                    client_id: client.client_id,
                    client_secret: client.client_secret,
                    refresh_token,
                    access_token: tokens.access_token,
                    expires_at: tokens.expires_at,
                });
                Ok(info)
            });
            let _ = tx.send(CloudEvent::AuthFinished(outcome));
        });

        crate::platform::open_with_default_app(Path::new(&auth_url));
        Ok(())
    }

    pub fn cancel_auth(&mut self) {
        if let Some(cancel) = self.auth_cancel.take() {
            cancel.store(true, Relaxed);
        }
    }

    pub fn disconnect(&mut self, account_id: &str) {
        self.store.remove_account(account_id);
    }

    fn ensure_worker(&mut self) -> &Sender<WorkerReq> {
        if self.worker.is_none() {
            let (tx, rx) = channel::<WorkerReq>();
            let store = self.store.clone();
            let events = self.events_tx.clone();
            let subs_dir = self.dir.join("cloud-subs");
            thread::spawn(move || run_worker(rx, store, events, subs_dir));
            self.worker = Some(tx);
        }
        self.worker.as_ref().unwrap()
    }

    pub fn request_list(&mut self, account: &str, target: DriveTarget) {
        let tx = self.ensure_worker();
        let _ = tx.send(WorkerReq::List {
            account: account.to_owned(),
            target,
        });
    }

    pub fn request_thumbnail(&mut self, path: &Path, width: u32, height: u32) {
        if !is_cloud_path(path) || !self.thumbs_in_flight.insert(path.to_path_buf()) {
            return;
        }
        let tx = self.ensure_worker();
        let _ = tx.send(WorkerReq::Thumbnail {
            path: path.to_path_buf(),
            width,
            height,
        });
    }

    pub fn request_subtitles_for(&mut self, media: &Path) {
        let subs = self.store.subtitles_for(media);
        if subs.is_empty() {
            return;
        }
        let tx = self.ensure_worker();
        let _ = tx.send(WorkerReq::Subtitles {
            media: media.to_path_buf(),
            subs,
        });
    }

    pub fn take_ready(&mut self) -> Vec<CloudEvent> {
        let ready: Vec<CloudEvent> = std::iter::from_fn(|| self.events_rx.try_recv().ok()).collect();
        for ev in &ready {
            match ev {
                CloudEvent::AuthFinished(_) => self.auth_cancel = None,
                CloudEvent::ThumbnailReady { path, .. } => {
                    self.thumbs_in_flight.remove(path);
                }
                _ => {}
            }
        }
        ready
    }
}

fn with_retry<T>(
    store: &Arc<TokenStore>,
    account_id: &str,
    mut call: impl FnMut(&str) -> Result<T, gdrive::ApiError>,
) -> Result<T, String> {
    let token = store.access_token(account_id, false)?;
    match call(&token) {
        Ok(v) => Ok(v),
        Err(gdrive::ApiError::Unauthorized) => {
            let fresh = store.access_token(account_id, true)?;
            call(&fresh).map_err(gdrive::ApiError::into_string)
        }
        Err(e) => Err(e.into_string()),
    }
}

fn run_worker(
    rx: Receiver<WorkerReq>,
    store: Arc<TokenStore>,
    events: Sender<CloudEvent>,
    subs_dir: PathBuf,
) {
    while let Ok(req) = rx.recv() {
        match req {
            WorkerReq::List { account, target } => {
                let result = with_retry(&store, &account, |tok| gdrive::list_target(tok, &target));
                if let Ok(items) = &result {
                    store.remember_items(&account, items);
                }
                if events
                    .send(CloudEvent::Listed {
                        account,
                        target,
                        result,
                    })
                    .is_err()
                {
                    break;
                }
            }
            WorkerReq::Thumbnail {
                path,
                width,
                height,
            } => {
                let thumb = fetch_thumbnail_for(&store, &path, width, height);
                if events.send(CloudEvent::ThumbnailReady { path, thumb }).is_err() {
                    break;
                }
            }
            WorkerReq::Subtitles { media, subs } => {
                let Some((account, _)) = media.to_str().and_then(parse_cloud_uri) else {
                    continue;
                };
                let mut downloaded = Vec::new();
                for sub in subs {
                    let ext = Path::new(&sub.name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("srt");
                    let dest = subs_dir.join(format!("{}.{ext}", sub.id));
                    if dest.is_file() {
                        downloaded.push(dest);
                        continue;
                    }
                    if with_retry(&store, account, |tok| {
                        gdrive::download_subtitle(tok, &sub.id, &dest)
                    })
                    .is_ok()
                    {
                        downloaded.push(dest);
                    }
                }
                if !downloaded.is_empty()
                    && events
                        .send(CloudEvent::SubtitlesReady {
                            media,
                            files: downloaded,
                        })
                        .is_err()
                {
                    break;
                }
            }
        }
    }
}

fn fetch_thumbnail_for(
    store: &Arc<TokenStore>,
    path: &Path,
    width: u32,
    height: u32,
) -> Option<Option<Thumbnail>> {
    let (account, _) = path.to_str().and_then(parse_cloud_uri)?;
    let Some(url) = store.thumbnail_url(path) else {
        return Some(None);
    };
    with_retry(store, account, |tok| {
        gdrive::download_thumbnail(tok, &url, width, height)
    })
    .ok()
}

/// Converts a Drive item's `MediaKind` to a compact token for `state.txt`.
pub fn kind_key(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Video => "video",
        MediaKind::Audio => "audio",
    }
}

pub fn kind_from_key(s: &str) -> Option<MediaKind> {
    match s {
        "video" => Some(MediaKind::Video),
        "audio" => Some(MediaKind::Audio),
        _ => None,
    }
}

/// Removes stale cached subtitle files when disconnecting an account (best-effort).
#[allow(dead_code)]
fn ignore_not_found(r: std::io::Result<()>) {
    if let Err(e) = r
        && e.kind() != ErrorKind::NotFound
    {
        eprintln!("wushang: cloud cleanup: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_uri_validation_accepts_safe_ids_and_rejects_traversal() {
        let u = cloud_uri("gd_1234567890abcdef", "1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs");
        assert!(is_cloud_url(&u));
        assert_eq!(
            parse_cloud_uri(&u),
            Some(("gd_1234567890abcdef", "1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs"))
        );
        assert!(!is_cloud_url("gdrive://acc/../etc/passwd"));
        assert!(!is_cloud_url("gdrive://acc/id/extra"));
        assert!(!is_cloud_url("gdrive://acc/"));
        assert!(!is_cloud_url("gdrive:///id"));
        assert!(!is_cloud_url("https://example.com/a.mp4"));
    }

    #[test]
    fn cloud_state_roundtrips_with_0600_permissions() {
        let dir = std::env::temp_dir().join(format!(
            "wushang-cloud-test-{}",
            crypto::hex_encode(&crypto::random_bytes(8).unwrap())
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = TokenStore::load(&dir);
        store.save_client(OAuthClient {
            client_id: "cid.apps.googleusercontent.com".into(),
            client_secret: "csec".into(),
        });
        store.upsert_account(StoredAccount {
            id: "gd_abcdef0123456789".into(),
            email: "alice@example.com".into(),
            display_name: "Alice".into(),
            client_id: "cid.apps.googleusercontent.com".into(),
            client_secret: "csec".into(),
            refresh_token: "1//refresh".into(),
            access_token: "ya29.access".into(),
            expires_at: 9_999_999_999,
        });

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(CLOUD_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = TokenStore::load(&dir);
        let accounts = reloaded.accounts();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].email, "alice@example.com");
        assert_eq!(
            reloaded.access_token("gd_abcdef0123456789", false).unwrap(),
            "ya29.access"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "exercises real Google Drive OAuth refresh, listing, thumbnail, proxy read-ahead, and FFmpeg seek"]
    fn live_google_drive_smoke_test() {
        let dir = crate::library::Library::default_dir();
        let store = TokenStore::load(&dir);
        let accounts = store.accounts();
        assert!(!accounts.is_empty(), "No connected Google Drive account in cloud.txt");
        let acc = &accounts[0];

        // 1. Force a live OAuth refresh against Google's token endpoint!
        let t0 = std::time::Instant::now();
        let fresh_tok = store
            .access_token(&acc.id, true)
            .expect("Live OAuth refresh_token exchange must succeed");
        assert!(!fresh_tok.is_empty());
        eprintln!("[live] OAuth refresh: OK ({} ms)", t0.elapsed().as_millis());

        // 2. Verify all 5 Drive views return valid listings without errors.
        let mut sample_video: Option<CloudItem> = None;
        for target in [
            DriveTarget::MyDrive,
            DriveTarget::AllVideos,
            DriveTarget::SharedWithMe,
            DriveTarget::Starred,
            DriveTarget::SharedDrives,
        ] {
            let t = std::time::Instant::now();
            let items = gdrive::list_target(&fresh_tok, &target)
                .unwrap_or_else(|e| panic!("list_target({target:?}) failed: {}", e.into_string()));
            eprintln!(
                "[live] {:?}: {} items ({} ms)",
                target,
                items.len(),
                t.elapsed().as_millis()
            );
            if sample_video.is_none() {
                sample_video = items
                    .into_iter()
                    .find(|i| !i.is_folder && i.media_kind == Some(MediaKind::Video));
            }
        }

        // 3. Download and decode a real Drive thumbnailLink.
        let vid = sample_video.expect("Expected at least one video in Drive");
        if let Some(turl) = &vid.thumbnail_url {
            let t = std::time::Instant::now();
            let thumb = gdrive::download_thumbnail(&fresh_tok, turl, 400, 225)
                .expect("thumbnail download failed")
                .expect("thumbnail decode returned None");
            assert_eq!((thumb.width, thumb.height), (400, 225));
            eprintln!("[live] Thumbnail decode 400x225: OK ({} ms)", t.elapsed().as_millis());
        }

        // 4. Stream + preload + seek a real Google Drive video through StreamProxy + FFmpeg!
        *GLOBAL_STORE.lock().unwrap() = Some(store.clone());
        let uri = PathBuf::from(cloud_uri(&acc.id, &vid.id));
        let cancel = Arc::new(AtomicBool::new(false));
        let t_open = std::time::Instant::now();
        let mut input = crate::session::open_input(
            &uri,
            crate::session::NetOptions {
                timeout: 15,
                reconnect: true,
            },
            &cancel,
        )
        .expect("FFmpeg must open live Google Drive video through loopback proxy");
        let dur_s = input.duration() as f64 / f64::from(ffmpeg_next::ffi::AV_TIME_BASE);
        eprintln!(
            "[live] FFmpeg open: OK (duration={dur_s:.1}s, streams={}, {} ms)",
            input.streams().count(),
            t_open.elapsed().as_millis()
        );

        // Give the background read-ahead prefetcher 1.5s to fill the grey buffer.
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let buf = buffered_fraction(&uri).unwrap_or(0.0);
        eprintln!("[live] Preloaded buffer after 1.5s: {:.1}%", buf * 100.0);
        assert!(buf > 0.0, "Expected non-zero read-ahead buffer");

        // Seek 10s forward (inside preloaded buffer!) and verify near-instant seek!
        let t_seek = std::time::Instant::now();
        let ts = (10.0f64.min(dur_s * 0.2) * f64::from(ffmpeg_next::ffi::AV_TIME_BASE)) as i64;
        assert!(input.seek(ts, ..ts + 1_000_000).is_ok());
        eprintln!("[live] Buffered +10s seek: OK ({} ms)", t_seek.elapsed().as_millis());

        drop(input);
        release_stream(&uri);
        assert_eq!(buffered_fraction(&uri), None);
        eprintln!("[live] Stream release & RAM cleanup: OK");
    }
}
