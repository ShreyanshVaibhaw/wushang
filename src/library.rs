//! Media library: root folders, folder browsing, the music index, playlists, recent files and
//! resume positions. A plain model with no UI or FFmpeg; the sidebar and pages draw its entries.
//!
//! State lives in one folder (see [`Library::default_dir`]): `state.txt` holds roots, the recent
//! list, the counters, playlist thumbnails and favourites, and `playlists\<name>.m3u` holds one
//! playlist each.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Condvar, Mutex};
use std::time::SystemTime;
use std::{env, fs, io};

use crate::cloud::{self, CloudAccountInfo, CloudItem, DriveTarget};
use crate::net::{self, Feed, NetKind, Station};

pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "m4v", "mkv", "webm", "avi", "mov", "wmv", "flv", "ts", "m2ts", "mts", "mpg", "mpeg",
    "ogv", "3gp",
];
pub const AUDIO_EXTS: &[&str] = &[
    "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma", "alac", "aiff", "ape", "mka",
];
/// Recent files kept. Resume positions live in the recent list, so they go with it.
const MAX_RECENT: usize = 200;
/// Folder levels searched, the folder itself included, when deciding whether it holds any media.
const MEDIA_SEARCH_DEPTH: usize = 4;
/// Folder levels walked below each Music root by [`Library::music_files`].
const MUSIC_SCAN_DEPTH: usize = 8;
/// A file between these watched fractions resumes where it stopped; from `FINISHED_AT` on it
/// counts as finished.
const RESUME_FROM: f64 = 0.02;
const FINISHED_AT: f64 = 0.95;
/// Items in each of Home's "Continue Watching" and "Listen Again".
const HOME_RECENT: usize = 8;
const STATE_FILE: &str = "state.txt";
const STATE_HEADER: &str = "# wushang library state v1";
const M3U_HEADER: &str = "#EXTM3U";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    Home,
    Videos,
    Music,
    Cloud,
    Network,
    Playlists,
    Recent,
}

impl Section {
    pub fn label(self) -> &'static str {
        match self {
            Section::Home => "Home",
            Section::Videos => "Videos",
            Section::Music => "Music",
            Section::Cloud => "Cloud",
            Section::Network => "Network",
            Section::Playlists => "Playlists",
            Section::Recent => "Recent",
        }
    }

    /// The page the sidebar item opens.
    pub fn place(self) -> Place {
        match self {
            Section::Home => Place::Home,
            Section::Videos => Place::Videos,
            Section::Music => Place::Music,
            Section::Cloud => Place::Cloud,
            Section::Network => Place::Network,
            Section::Playlists => Place::Playlists,
            Section::Recent => Place::Recent,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Place {
    Home,
    Videos,
    Music,
    Cloud,
    /// One connected cloud account (e.g. a Google Drive account), showing its top-level views.
    CloudAccount(String),
    /// A Google Drive view or folder, carrying its breadcrumb trail below the account.
    CloudDrive {
        account: String,
        target: DriveTarget,
        trail: Vec<(String, DriveTarget)>,
    },
    Network,
    Playlists,
    Recent,
    /// The podcast feeds subscribed to, and one feed's episodes by its address.
    Podcasts,
    Podcast(String),
    /// The radio directory.
    Radio,
    /// A folder under a Videos or Music root.
    Folder(Section, PathBuf),
    Songs,
    Albums,
    Album(String),
    Artists,
    Artist(String),
    Genres,
    Genre(String),
    Playlist(String),
}

impl Place {
    pub fn section(&self) -> Section {
        match self {
            Place::Home => Section::Home,
            Place::Videos => Section::Videos,
            Place::Music
            | Place::Songs
            | Place::Albums
            | Place::Album(_)
            | Place::Artists
            | Place::Artist(_)
            | Place::Genres
            | Place::Genre(_) => Section::Music,
            Place::Cloud | Place::CloudAccount(_) | Place::CloudDrive { .. } => Section::Cloud,
            Place::Network | Place::Podcasts | Place::Podcast(_) | Place::Radio => Section::Network,
            Place::Playlists | Place::Playlist(_) => Section::Playlists,
            Place::Recent => Section::Recent,
            Place::Folder(section, _) => *section,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaKind {
    Video,
    Audio,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Action {
    AddFolder(Section),
    CreatePlaylist,
    AddNetworkStream,
    AddPodcast,
    ConnectGoogleDrive,
}

/// A stream or podcast feed saved on the Network page.
#[derive(Clone, PartialEq, Debug)]
pub struct Address {
    pub kind: NetKind,
    pub url: String,
    pub name: String,
}

/// The tracks a folder's or playlist's files start with, over Settings: an audio language
/// code, and a subtitle language code or "off". None leaves Settings in charge.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackPrefs {
    pub audio: Option<String>,
    pub subtitles: Option<String>,
}

/// The key track preferences are kept under, for a folder or a playlist.
pub fn folder_scope(dir: &Path) -> String {
    format!("folder:{}", abs(dir).display())
}

pub fn playlist_scope(name: &str) -> String {
    format!("playlist:{name}")
}

/// How old a feed may get before showing it fetches it again, for new episodes.
pub const FEED_REFRESH: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// How old a Drive folder listing may get before showing it refreshes in the background.
pub const CLOUD_REFRESH: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Persisted display metadata for a `gdrive://` item so Recent, Continue Watching, Favorites,
/// and playlists keep human-readable titles across restarts.
#[derive(Clone, Debug, PartialEq)]
pub struct CloudMeta {
    pub name: String,
    pub kind: MediaKind,
    pub modified_time: Option<SystemTime>,
}

/// A podcast feed or the radio directory as last fetched: None while the fetch runs.
pub type Fetched<T> = Option<Result<T, String>>;

#[derive(Clone, PartialEq, Debug)]
pub enum Entry {
    /// Home-page section title; `more` is where its ">" chevron leads.
    Header {
        label: String,
        more: Option<Place>,
    },
    Folder {
        label: String,
        place: Place,
    },
    Media {
        label: String,
        path: PathBuf,
        kind: MediaKind,
        subtitle: Option<String>,
        /// From the music index, for the album sorts.
        album: Option<String>,
        /// Watched fraction, 0..1, when the file has been played.
        progress: Option<f32>,
        /// Watched 95% or more.
        finished: bool,
    },
    Action {
        label: String,
        action: Action,
    },
}

impl Entry {
    pub fn label(&self) -> &str {
        match self {
            Entry::Header { label, .. }
            | Entry::Folder { label, .. }
            | Entry::Media { label, .. }
            | Entry::Action { label, .. } => label,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Crumb {
    pub label: String,
    pub place: Place,
}

/// Tag info for one audio track, filled in by a scanner elsewhere.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Track {
    pub path: PathBuf,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub duration: f64,
}

/// A recently played file and where it stopped, in seconds.
#[derive(Clone, PartialEq, Debug)]
struct Recent {
    path: PathBuf,
    position: f64,
    duration: f64,
}

impl Recent {
    fn fraction(&self) -> Option<f64> {
        (self.duration > 0.0).then(|| (self.position / self.duration).clamp(0.0, 1.0))
    }
}

pub struct Library {
    dir: PathBuf,
    video_roots: Vec<PathBuf>,
    music_roots: Vec<PathBuf>,
    /// Most recent first.
    recent: Vec<Recent>,
    visits: HashMap<PathBuf, u32>,
    plays: HashMap<PathBuf, u32>,
    playlist_plays: HashMap<String, u32>,
    /// The picture each playlist shows, by playlist name.
    thumbnails: HashMap<String, PathBuf>,
    /// Favourite files, folders and playlist files, in the order they were added.
    favorites: Vec<PathBuf>,
    /// The music index from the last scan, in path order, and a path lookup into it.
    // ponytail: in memory only, so Albums/Artists/Genres stay empty until the first scan of each
    // run finishes; save it next to state.txt if that wait shows.
    tracks: Vec<Track>,
    track_at: HashMap<PathBuf, usize>,
    /// Set once the Music folders have been walked and `tracks` lists every file in them.
    music_scanned: bool,
    /// Saved streams and podcast feeds, most recent first.
    addresses: Vec<Address>,
    /// Feeds and the radio directory fetched this run, by feed address; they change too often
    /// to keep. Missing (None for stations) until first asked for.
    feeds: HashMap<String, Fetched<Feed>>,
    /// When each feed's last fetch started, so a stale one fetches again (`FEED_REFRESH`).
    feed_times: HashMap<String, std::time::Instant>,
    stations: Option<Fetched<Vec<Station>>>,
    /// Connected cloud accounts (Google Drive) shown under the Cloud section.
    cloud_accounts: Vec<CloudAccountInfo>,
    /// Cached Google Drive folder/view listings, keyed by `(account_id, target.cache_key())`.
    cloud_lists: HashMap<(String, String), Fetched<Vec<CloudItem>>>,
    /// When each Drive listing's last fetch started.
    cloud_times: HashMap<(String, String), std::time::Instant>,
    /// Display names, media kinds, and timestamps for known `gdrive://` media paths.
    cloud_meta: HashMap<PathBuf, CloudMeta>,
    /// Track preferences by `folder_scope` or `playlist_scope`.
    picks: HashMap<String, TrackPrefs>,
    /// Which subfolders hold media, for folder listings.
    media_dirs: MediaDirs,
    /// state.txt is there but couldn't be read (another program had it locked, say), so saving
    /// this nearly empty library would wipe it.
    unreadable: bool,
}

/// Replaces `file` with `bytes` through a temporary file, flushed to disk before the rename, so
/// neither a crash nor a power cut can leave it half written.
pub fn write_replacing(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut name = file.as_os_str().to_owned();
    name.push(".tmp");
    let tmp = PathBuf::from(name);
    let mut f = fs::File::create(&tmp)?;
    io::Write::write_all(&mut f, bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, file)
}

/// Files handed to [`write_later`] that aren't on disk yet, and whether a thread is writing them.
struct Writes {
    pending: VecDeque<(PathBuf, Vec<u8>)>,
    running: bool,
}

static WRITES: Mutex<Writes> = Mutex::new(Writes {
    pending: VecDeque::new(),
    running: false,
});
/// Signalled when the writer thread runs out of files.
static WRITTEN: Condvar = Condvar::new();

/// Replaces `file` with `bytes` as [`write_replacing`] does, but on a background thread, so the
/// caller doesn't wait for the flush to disk (a full flush on macOS, which can take long enough
/// to drop frames). Bytes still waiting from an earlier call for the same file are replaced, so
/// only the newest are written. A write that fails is reported on stderr.
pub fn write_later(file: PathBuf, bytes: Vec<u8>) {
    let mut w = WRITES.lock().unwrap();
    match w.pending.iter_mut().find(|(f, _)| *f == file) {
        Some(waiting) => waiting.1 = bytes,
        None => w.pending.push_back((file, bytes)),
    }
    if !w.running {
        w.running = true;
        std::thread::spawn(write_pending);
    }
}

/// The writer thread: writes the files handed to [`write_later`] in order until none are left.
fn write_pending() {
    let mut w = WRITES.lock().unwrap();
    while let Some((file, bytes)) = w.pending.pop_front() {
        drop(w);
        if let Err(e) = write_replacing(&file, &bytes) {
            eprintln!("wushang: can't save {}: {e}", file.display());
        }
        w = WRITES.lock().unwrap();
    }
    w.running = false;
    WRITTEN.notify_all();
}

/// Waits until every file handed to [`write_later`] so far is on disk.
pub fn finish_writes() {
    let mut w = WRITES.lock().unwrap();
    while w.running {
        w = WRITTEN.wait(w).unwrap();
    }
}

/// The file or address a playlist line lists, if it lists one: comments, blank lines and
/// other protocols list nothing. Relative lines resolve against the playlists folder `dir`.
fn playlist_entry(line: &str, dir: &Path) -> Option<PathBuf> {
    let line = line.trim_start_matches('\u{feff}').trim();
    if line.is_empty() || line.starts_with('#') {
        None
    } else if net::is_url(line) {
        net::normalize_url(line).ok().map(PathBuf::from)
    } else if cloud::is_cloud_url(line) {
        Some(PathBuf::from(line))
    } else if line.contains("://") {
        // Imported playlists must not open capture devices or other FFmpeg protocols.
        None
    } else {
        Some(dir.join(line))
    }
}

impl Library {
    /// %APPDATA%\wushang, or the WUSHANG_HOME environment variable when set (tests and dev runs use it).
    pub fn default_dir() -> PathBuf {
        match env::var_os("WUSHANG_HOME") {
            Some(home) if !home.is_empty() => PathBuf::from(home),
            _ => PathBuf::from(env::var_os("APPDATA").unwrap_or_default()).join("wushang"),
        }
    }

    /// Loads state from `dir` (missing files mean empty state). On first run (no state file),
    /// seeds Videos and Music with the user's Videos and Music folders, unless WUSHANG_HOME is set.
    pub fn load(dir: &Path) -> Library {
        Self::open(dir, env::var_os("WUSHANG_HOME").is_none())
    }

    pub(crate) fn open(dir: &Path, seed: bool) -> Library {
        // A library saved just before is read as saved.
        finish_writes();
        let mut lib = Library {
            dir: dir.to_path_buf(),
            video_roots: Vec::new(),
            music_roots: Vec::new(),
            recent: Vec::new(),
            visits: HashMap::new(),
            plays: HashMap::new(),
            playlist_plays: HashMap::new(),
            thumbnails: HashMap::new(),
            favorites: Vec::new(),
            tracks: Vec::new(),
            track_at: HashMap::new(),
            music_scanned: false,
            addresses: Vec::new(),
            feeds: HashMap::new(),
            feed_times: HashMap::new(),
            stations: None,
            cloud_accounts: Vec::new(),
            cloud_lists: HashMap::new(),
            cloud_times: HashMap::new(),
            cloud_meta: HashMap::new(),
            picks: HashMap::new(),
            media_dirs: MediaDirs::default(),
            unreadable: false,
        };
        match fs::read(dir.join(STATE_FILE)) {
            Ok(bytes) => lib.parse(&String::from_utf8_lossy(&bytes)),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if seed {
                    lib.seed_roots();
                }
            }
            Err(e) => {
                eprintln!("wushang: can't read the library, so this run won't save it: {e}");
                lib.unreadable = true;
            }
        }
        lib
    }

    fn seed_roots(&mut self) {
        // ponytail: misses Videos and Music folders redirected to OneDrive or another drive;
        // SHGetKnownFolderPath(FOLDERID_Videos / FOLDERID_Music) finds those.
        let Some(home) = env::var_os("USERPROFILE").map(PathBuf::from) else {
            return;
        };
        for (section, name) in [(Section::Videos, "Videos"), (Section::Music, "Music")] {
            let dir = home.join(name);
            if dir.is_dir() {
                self.add_root(section, dir);
            }
        }
    }

    /// Reads state.txt: one record per line, tab-separated, with the record type first.
    /// Unknown, malformed and comment lines are skipped.
    fn parse(&mut self, text: &str) {
        let count = |n: &str| n.parse::<u32>().ok();
        let seconds = |s: &str| s.parse::<f64>().ok().filter(|s| s.is_finite() && *s >= 0.0);
        for line in text.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            match fields[..] {
                ["root", "videos", p] if !p.is_empty() => self.add_root(Section::Videos, p.into()),
                ["root", "music", p] if !p.is_empty() => self.add_root(Section::Music, p.into()),
                ["recent", p, pos, dur] if !p.is_empty() => {
                    let (Some(position), Some(duration)) = (seconds(pos), seconds(dur)) else {
                        continue;
                    };
                    let path = PathBuf::from(p);
                    if self.recent.len() < MAX_RECENT && !self.recent.iter().any(|r| r.path == path)
                    {
                        self.recent.push(Recent {
                            path,
                            position,
                            duration,
                        });
                    }
                }
                ["visit", p, n] if !p.is_empty() => {
                    if let Some(n) = count(n) {
                        self.visits.insert(p.into(), n);
                    }
                }
                ["plays", p, n] if !p.is_empty() => {
                    if let Some(n) = count(n) {
                        self.plays.insert(p.into(), n);
                    }
                }
                ["playlist", name, n] if check_name(name).is_ok() => {
                    if let Some(n) = count(n) {
                        self.playlist_plays.insert(name.into(), n);
                    }
                }
                ["thumb", name, p] if check_name(name).is_ok() && !p.is_empty() => {
                    self.thumbnails.insert(name.into(), p.into());
                }
                ["address", kind, url, name] if net::is_url(url) => {
                    if let Some(kind) = NetKind::from_key(kind)
                        && !self
                            .addresses
                            .iter()
                            .any(|a| a.kind == kind && a.url == url)
                    {
                        self.addresses.push(Address {
                            kind,
                            url: url.into(),
                            name: name.into(),
                        });
                    }
                }
                ["tracks", scope, audio, subtitles] if !scope.is_empty() => {
                    let some = |v: &str| (v != "-" && !v.is_empty()).then(|| v.to_owned());
                    let prefs = TrackPrefs {
                        audio: some(audio),
                        subtitles: some(subtitles),
                    };
                    if prefs != TrackPrefs::default() {
                        self.picks.insert(scope.into(), prefs);
                    }
                }
                ["favorite", p] if !p.is_empty() => {
                    let p = PathBuf::from(p);
                    if !self.favorites.contains(&p) {
                        self.favorites.push(p);
                    }
                }
                ["cloudmeta", uri, kind, name]
                    if cloud::is_cloud_url(uri) && !name.is_empty() =>
                {
                    if let Some(kind) = cloud::kind_from_key(kind) {
                        self.cloud_meta.insert(
                            PathBuf::from(uri),
                            CloudMeta {
                                name: name.to_owned(),
                                kind,
                                modified_time: None,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
    }

    /// Writes state.txt through a temporary file, so a crash mid-write keeps the old state. The
    /// render loop saves every 30 seconds during playback, so the writing happens in the
    /// background ([`write_later`]); dropping the library waits for it. Paths that are not valid
    /// Unicode are left out.
    pub fn save(&self) -> io::Result<()> {
        if self.unreadable {
            return Ok(());
        }
        let mut out = format!("{STATE_HEADER}\n");
        // One record per line. Paths and URLs can come from feeds and media files, and a tab or
        // newline in one would split it into records of the attacker's choosing, so such a
        // record is left out.
        let mut put = |fields: &[&str]| {
            if !fields.iter().any(|f| f.contains(['\t', '\n', '\r'])) {
                out += &fields.join("\t");
                out.push('\n');
            }
        };
        for (kind, roots) in [("videos", &self.video_roots), ("music", &self.music_roots)] {
            for p in roots.iter().filter_map(|p| p.to_str()) {
                put(&["root", kind, p]);
            }
        }
        for r in &self.recent {
            if let Some(p) = r.path.to_str() {
                put(&[
                    "recent",
                    p,
                    &r.position.to_string(),
                    &r.duration.to_string(),
                ]);
            }
        }
        for (kind, counts) in [("visit", &self.visits), ("plays", &self.plays)] {
            for (p, n) in counts {
                if let Some(p) = p.to_str() {
                    put(&[kind, p, &n.to_string()]);
                }
            }
        }
        for (name, n) in &self.playlist_plays {
            put(&["playlist", name, &n.to_string()]);
        }
        for (name, p) in &self.thumbnails {
            if let Some(p) = p.to_str() {
                put(&["thumb", name, p]);
            }
        }
        for p in self.favorites.iter().filter_map(|p| p.to_str()) {
            put(&["favorite", p]);
        }
        for (scope, t) in &self.picks {
            let value = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".into());
            put(&["tracks", scope, &value(&t.audio), &value(&t.subtitles)]);
        }
        for a in &self.addresses {
            let name = a.name.replace(['\t', '\n', '\r'], " ");
            put(&["address", a.kind.key(), &a.url, &name]);
        }
        // Persist display metadata for cloud items referenced in recent history or favorites.
        let mut referenced: HashSet<&Path> = self.recent.iter().map(|r| r.path.as_path()).collect();
        referenced.extend(self.favorites.iter().map(PathBuf::as_path));
        for (path, meta) in &self.cloud_meta {
            if referenced.contains(path.as_path())
                && let Some(uri) = path.to_str()
            {
                let name = meta.name.replace(['\t', '\n', '\r'], " ");
                put(&["cloudmeta", uri, cloud::kind_key(meta.kind), &name]);
            }
        }
        fs::create_dir_all(&self.dir)?;
        write_later(self.dir.join(STATE_FILE), out.into_bytes());
        Ok(())
    }

    fn root_list(&self, section: Section) -> &[PathBuf] {
        match section {
            Section::Videos => &self.video_roots,
            Section::Music => &self.music_roots,
            _ => &[],
        }
    }

    pub fn roots(&self, section: Section) -> Vec<PathBuf> {
        self.root_list(section).to_vec()
    }

    /// Adds a Videos or Music root; other sections and duplicates are ignored.
    pub fn add_root(&mut self, section: Section, path: PathBuf) {
        let path = abs(&path);
        let roots = match section {
            Section::Videos => &mut self.video_roots,
            Section::Music => &mut self.music_roots,
            _ => return,
        };
        if !roots.contains(&path) {
            roots.push(path);
        }
    }

    /// What a page shows, in display order.
    pub fn entries(&self, place: &Place) -> Vec<Entry> {
        let mut entries = self.raw_entries(place, PAGE);
        let watched: HashMap<&Path, f64> = self
            .recent
            .iter()
            .filter_map(|r| Some((r.path.as_path(), r.fraction()?)))
            .collect();
        for entry in &mut entries {
            if let Entry::Media {
                path,
                progress,
                finished,
                ..
            } = entry
                && let Some(&f) = watched.get(path.as_path())
            {
                *progress = Some(f as f32);
                *finished = f >= FINISHED_AT;
            }
        }
        entries
    }

    /// Entries without watch progress, which [`Library::entries`] fills in. `wait` is how long a
    /// folder listing or Home's checks may wait for the file system the first time.
    fn raw_entries(&self, place: &Place, patience: Patience) -> Vec<Entry> {
        match place {
            Place::Home => self.home(patience.wait),
            Place::Videos | Place::Music => {
                let section = place.section();
                let mut out = vec![action("Add", Action::AddFolder(section))];
                for root in self.root_list(section) {
                    out.push(folder(&name_of(root), Place::Folder(section, root.clone())));
                }
                if section == Section::Music {
                    for (label, view) in music_views() {
                        out.push(folder(label, view));
                    }
                }
                out
            }
            Place::Cloud => {
                let mut out = vec![action("Connect Google Drive", Action::ConnectGoogleDrive)];
                for acc in &self.cloud_accounts {
                    let label = if acc.email.is_empty() {
                        acc.display_name.clone()
                    } else {
                        acc.email.clone()
                    };
                    out.push(folder(&label, Place::CloudAccount(acc.id.clone())));
                }
                out
            }
            Place::CloudAccount(account) => {
                let roots = [
                    DriveTarget::MyDrive,
                    DriveTarget::AllVideos,
                    DriveTarget::SharedWithMe,
                    DriveTarget::Starred,
                    DriveTarget::SharedDrives,
                ];
                roots
                    .into_iter()
                    .map(|target| {
                        let label = target.label();
                        folder(
                            label,
                            Place::CloudDrive {
                                account: account.clone(),
                                target: target.clone(),
                                trail: vec![(label.to_owned(), target)],
                            },
                        )
                    })
                    .collect()
            }
            Place::CloudDrive {
                account,
                target,
                trail,
            } => {
                let key = (account.clone(), target.cache_key());
                match self.cloud_lists.get(&key) {
                    Some(Some(Ok(items))) if items.is_empty() => {
                        vec![notice("No videos, audio or folders here")]
                    }
                    Some(Some(Ok(items))) => items
                        .iter()
                        .map(|item| {
                            if item.is_folder {
                                let child_target = DriveTarget::Folder(item.id.clone());
                                let mut child_trail = trail.clone();
                                child_trail.push((item.name.clone(), child_target.clone()));
                                folder(
                                    &item.name,
                                    Place::CloudDrive {
                                        account: account.clone(),
                                        target: child_target,
                                        trail: child_trail,
                                    },
                                )
                            } else {
                                let path = PathBuf::from(cloud::cloud_uri(account, &item.id));
                                Entry::Media {
                                    label: item.name.clone(),
                                    path,
                                    kind: item.media_kind.unwrap_or(MediaKind::Video),
                                    subtitle: None,
                                    album: None,
                                    progress: None,
                                    finished: false,
                                }
                            }
                        })
                        .collect(),
                    Some(Some(Err(e))) => vec![notice(e)],
                    _ => vec![notice("Loading Google Drive...")],
                }
            }
            Place::Network => {
                let mut out = vec![
                    action("Add Network Stream", Action::AddNetworkStream),
                    folder("Podcasts", Place::Podcasts),
                    folder("Radio", Place::Radio),
                ];
                for a in self.addresses_of(NetKind::Stream) {
                    let path = PathBuf::from(&a.url);
                    out.push(media(&path, a.name.clone(), net::host_of(&a.url), None));
                }
                out
            }
            Place::Podcasts => {
                let mut out = vec![action("Add Podcast", Action::AddPodcast)];
                for a in self.addresses_of(NetKind::Podcast) {
                    out.push(folder(&a.name, Place::Podcast(a.url.clone())));
                }
                out
            }
            Place::Podcast(url) => match self.feeds.get(url) {
                Some(Some(Ok(feed))) => (feed.episodes.iter())
                    .map(|e| stream_media(&e.url, &e.title, e.date.as_deref().map(net::short_date)))
                    .collect(),
                Some(Some(Err(e))) => vec![notice(e)],
                _ => vec![notice("Loading episodes...")],
            },
            Place::Radio => match &self.stations {
                Some(Some(Ok(stations))) => (stations.iter())
                    .map(|s| {
                        let about = [s.tags.split(',').next().unwrap_or(""), &s.country];
                        let about: Vec<&str> =
                            about.into_iter().filter(|t| !t.is_empty()).collect();
                        stream_media(&s.url, &s.name, Some(about.join(" - ")))
                    })
                    .collect(),
                Some(Some(Err(e))) => vec![notice(e)],
                _ => vec![notice("Loading stations...")],
            },
            Place::Playlists => {
                let mut out = vec![action("Create playlist", Action::CreatePlaylist)];
                for name in self.playlists() {
                    out.push(folder(&name, Place::Playlist(name.clone())));
                }
                out
            }
            Place::Recent => self
                .recent
                .iter()
                .map(|r| self.file_media(&r.path))
                .collect(),
            Place::Folder(section, dir) => {
                let Some((dirs, files)) = self.media_dirs.listing(dir, patience) else {
                    return vec![notice("Loading...")];
                };
                let dirs = (self.media_dirs.keep(dirs).into_iter())
                    .map(|(name, d)| folder(&name, Place::Folder(*section, d)));
                let files = files
                    .iter()
                    .filter(|(_, p)| media_kind(p).is_some())
                    .map(|(_, p)| self.file_media(p));
                dirs.chain(files).collect()
            }
            Place::Songs => {
                if !self.music_scanned {
                    return vec![notice("Looking for music...")];
                }
                let mut out: Vec<Entry> = self.tracks.iter().map(track_media).collect();
                out.sort_by(|a, b| natural_cmp(a.label(), b.label()));
                out
            }
            Place::Albums | Place::Artists | Place::Genres => {
                let mut values: Vec<&str> =
                    self.tracks.iter().filter_map(|t| tag(t, place)).collect();
                values.sort_by(|a, b| natural_cmp(a, b));
                values.dedup();
                values
                    .into_iter()
                    .map(|v| {
                        let child = match place {
                            Place::Albums => Place::Album(v.into()),
                            Place::Artists => Place::Artist(v.into()),
                            _ => Place::Genre(v.into()),
                        };
                        folder(v, child)
                    })
                    .collect()
            }
            Place::Album(value) | Place::Artist(value) | Place::Genre(value) => self
                .tracks
                .iter()
                .filter(|t| tag(t, place) == Some(value.as_str()))
                .map(track_media)
                .collect(),
            Place::Playlist(name) => {
                let items = self.playlist_items(name);
                items.iter().map(|p| self.file_media(p)).collect()
            }
        }
    }

    /// Home. Whether the files and folders it shows are still there is looked up off this thread,
    /// as a share may not answer: what isn't known after `wait` shows, and the page is redone
    /// once the answers come.
    fn home(&self, wait: std::time::Duration) -> Vec<Entry> {
        let asked = std::cell::RefCell::new(Vec::new());
        let out = self.home_with(&|p| self.media_dirs.found(p, &mut asked.borrow_mut()));
        if !self.media_dirs.wait_for(asked.into_inner(), wait) {
            return out;
        }
        self.home_with(&|p| self.media_dirs.found(p, &mut Vec::new()))
    }

    /// Home, with `found` telling what is at a path, or None when that isn't known yet.
    fn home_with(&self, found: &dyn Fn(&Path) -> Option<Found>) -> Vec<Entry> {
        let mut out = Vec::new();
        let favorites: Vec<Entry> = self
            .favorites
            .iter()
            .filter_map(|p| self.favorite_entry(p, found))
            .collect();
        if !favorites.is_empty() {
            out.push(Entry::Header {
                label: "Favorites".into(),
                more: None,
            });
            out.extend(favorites);
        }
        let mut section = |label: &str, more: Place, entries: Vec<Entry>| {
            if !entries.is_empty() {
                out.push(Entry::Header {
                    label: label.into(),
                    more: Some(more),
                });
                out.extend(entries);
            }
        };
        // A file deleted or on a drive since unplugged would only show a blank card.
        let of_kind = |kind| {
            let recent = self.recent.iter();
            recent.filter(move |r| self.media_kind_of(&r.path) == Some(kind))
        };

        // A video deleted, or on a drive since unplugged, would only show a blank thumbnail.
        let watching = of_kind(MediaKind::Video)
            .filter(|r| {
                r.fraction()
                    .is_some_and(|f| (RESUME_FROM..FINISHED_AT).contains(&f))
                    && (cloud::is_cloud_path(&r.path) || found(&r.path) != Some(Found::Nothing))
            })
            .take(HOME_RECENT)
            .map(|r| self.file_media(&r.path))
            .collect();
        section("Continue Watching", Place::Recent, watching);

        let listened = of_kind(MediaKind::Audio)
            .take(HOME_RECENT)
            .map(|r| match self.track(&r.path) {
                Some(t) => track_media(t),
                None => media(&r.path, stem_of(&r.path), None, None),
            })
            .collect();
        section("Listen Again", Place::Recent, listened);

        let folders = top(self.visits.iter().map(|(p, n)| (p, *n)))
            .into_iter()
            .filter_map(|p| {
                let section = self.section_of(p)?;
                (found(p).is_none_or(|f| f == Found::Folder))
                    .then(|| folder(&name_of(p), Place::Folder(section, p.clone())))
            })
            .take(4)
            .collect();
        section("Frequently Visited Folders", Place::Videos, folders);

        let names = self.playlists();
        let counts = names
            .iter()
            .filter_map(|n| Some((n, *self.playlist_plays.get(n)?)));
        let playlists = top(counts)
            .into_iter()
            .take(3)
            .map(|n| folder(n, Place::Playlist(n.clone())))
            .collect();
        section("Frequently Visited Playlists", Place::Playlists, playlists);

        let mut by_artist: HashMap<&str, u32> = HashMap::new();
        for (path, n) in &self.plays {
            if let Some(artist) = self.track(path).and_then(|t| t.artist.as_deref()) {
                *by_artist.entry(artist).or_default() += n;
            }
        }
        let artists = top(by_artist)
            .into_iter()
            .take(4)
            .map(|a| folder(a, Place::Artist(a.into())))
            .collect();
        section("Frequently Listened Artists", Place::Artists, artists);

        out
    }

    /// The breadcrumb trail to `place`, starting with its section.
    pub fn crumbs(&self, place: &Place) -> Vec<Crumb> {
        let section = place.section();
        let mut out = vec![crumb(section.label(), section.place())];
        match place {
            Place::Folder(section, path) => {
                let root = self
                    .root_list(*section)
                    .iter()
                    .filter(|r| path.starts_with(r))
                    .max_by_key(|r| r.components().count());
                let Some(root) = root else {
                    out.push(crumb(&name_of(path), place.clone()));
                    return out;
                };
                let mut at = root.clone();
                out.push(crumb(&name_of(root), Place::Folder(*section, at.clone())));
                for part in path.strip_prefix(root).unwrap_or(Path::new("")) {
                    at.push(part);
                    out.push(crumb(
                        &part.to_string_lossy(),
                        Place::Folder(*section, at.clone()),
                    ));
                }
            }
            Place::Songs | Place::Albums | Place::Artists | Place::Genres => {
                out.extend(
                    music_views()
                        .into_iter()
                        .filter(|(_, v)| v == place)
                        .map(|(l, v)| crumb(l, v)),
                );
            }
            Place::Album(x) | Place::Artist(x) | Place::Genre(x) => {
                let (label, view) = match place {
                    Place::Album(_) => ("Albums", Place::Albums),
                    Place::Artist(_) => ("Artists", Place::Artists),
                    _ => ("Genres", Place::Genres),
                };
                out.push(crumb(label, view));
                out.push(crumb(x, place.clone()));
            }
            Place::Playlist(name) => out.push(crumb(name, place.clone())),
            Place::Podcasts => out.push(crumb("Podcasts", Place::Podcasts)),
            Place::Podcast(url) => {
                out.push(crumb("Podcasts", Place::Podcasts));
                out.push(crumb(
                    &self.address_name(NetKind::Podcast, url),
                    place.clone(),
                ));
            }
            Place::CloudAccount(account) => {
                out.push(crumb(
                    &self.cloud_account_label(account),
                    Place::CloudAccount(account.clone()),
                ));
            }
            Place::CloudDrive { account, trail, .. } => {
                out.push(crumb(
                    &self.cloud_account_label(account),
                    Place::CloudAccount(account.clone()),
                ));
                for (i, (label, target)) in trail.iter().enumerate() {
                    out.push(crumb(
                        label,
                        Place::CloudDrive {
                            account: account.clone(),
                            target: target.clone(),
                            trail: trail[..=i].to_vec(),
                        },
                    ));
                }
            }
            Place::Radio => out.push(crumb("Radio", Place::Radio)),
            _ => {}
        }
        out
    }

    /// The track preferences set on a folder or playlist.
    pub fn track_prefs(&self, scope: &str) -> TrackPrefs {
        self.picks.get(scope).cloned().unwrap_or_default()
    }

    /// Sets a folder's or playlist's audio (or subtitle) language; None goes back to Settings.
    pub fn set_track_pref(&mut self, scope: &str, audio: bool, value: Option<String>) {
        let prefs = self.picks.entry(scope.to_owned()).or_default();
        *(if audio {
            &mut prefs.audio
        } else {
            &mut prefs.subtitles
        }) = value;
        if *prefs == TrackPrefs::default() {
            self.picks.remove(scope);
        }
    }

    /// The track preferences for playing `file`: each from the nearest folder above it that sets
    /// one, else from a playlist holding it.
    pub fn tracks_for(&self, file: &Path) -> TrackPrefs {
        let mut found = TrackPrefs::default();
        let mut take = |t: &TrackPrefs| {
            found.audio = found.audio.take().or_else(|| t.audio.clone());
            found.subtitles = found.subtitles.take().or_else(|| t.subtitles.clone());
        };
        let file = abs(file);
        for dir in file.ancestors().skip(1) {
            if let Some(t) = self.picks.get(&folder_scope(dir)) {
                take(t);
            }
        }
        for (scope, t) in &self.picks {
            if let Some(name) = scope.strip_prefix("playlist:")
                && self.playlist_items(name).iter().any(|p| abs(p) == file)
            {
                take(t);
            }
        }
        found
    }

    /// Saved addresses of one kind, most recent first.
    pub fn addresses_of(&self, kind: NetKind) -> impl Iterator<Item = &Address> {
        self.addresses.iter().filter(move |a| a.kind == kind)
    }

    /// Saves `url`, or moves it to the front with its new `name`.
    pub fn add_address(&mut self, kind: NetKind, url: &str, name: &str) {
        self.remove_address(kind, url);
        let address = Address {
            kind,
            url: url.into(),
            name: name.into(),
        };
        self.addresses.insert(0, address);
    }

    pub fn remove_address(&mut self, kind: NetKind, url: &str) {
        self.addresses.retain(|a| a.kind != kind || a.url != url);
    }

    /// The saved name of an address, else one made from the address.
    pub fn address_name(&self, kind: NetKind, url: &str) -> String {
        (self.addresses_of(kind).find(|a| a.url == url))
            .map_or_else(|| net::url_name(url), |a| a.name.clone())
    }

    /// Whether `place` shows something not fetched yet, or a feed/cloud folder fetched longer than
    /// its refresh interval ago, and so needs a fetch.
    pub fn wants_fetch(&self, place: &Place) -> bool {
        match place {
            Place::Podcast(url) => match self.feeds.get(url) {
                None => true,
                Some(Some(Ok(_))) => {
                    (self.feed_times.get(url)).is_none_or(|t| t.elapsed() > FEED_REFRESH)
                }
                _ => false,
            },
            Place::Radio => self.stations.is_none(),
            Place::CloudDrive {
                account, target, ..
            } => {
                let key = (account.clone(), target.cache_key());
                match self.cloud_lists.get(&key) {
                    None => true,
                    Some(Some(Ok(_))) => {
                        (self.cloud_times.get(&key)).is_none_or(|t| t.elapsed() > CLOUD_REFRESH)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Marks a fetch as running, so `wants_fetch` asks only once. A feed or cloud folder being
    /// fetched again keeps showing its entries meanwhile.
    pub fn fetching(&mut self, place: &Place) {
        match place {
            Place::Podcast(url) => {
                self.feed_times
                    .insert(url.clone(), std::time::Instant::now());
                self.feeds.entry(url.clone()).or_insert(None);
            }
            Place::Radio => self.stations = Some(None),
            Place::CloudDrive {
                account, target, ..
            } => {
                let key = (account.clone(), target.cache_key());
                self.cloud_times.insert(key.clone(), std::time::Instant::now());
                self.cloud_lists.entry(key).or_insert(None);
            }
            _ => {}
        }
    }

    /// Replaces the list of connected cloud accounts shown under Cloud.
    pub fn set_cloud_accounts(&mut self, accounts: Vec<CloudAccountInfo>) {
        self.cloud_accounts = accounts;
    }

    pub fn cloud_account_label(&self, account_id: &str) -> String {
        self.cloud_accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(|a| {
                if a.email.is_empty() {
                    a.display_name.clone()
                } else {
                    a.email.clone()
                }
            })
            .unwrap_or_else(|| "Google Drive".to_owned())
    }

    /// Stores a completed Google Drive folder/view listing and caches item titles/timestamps.
    pub fn cloud_fetched(
        &mut self,
        account: &str,
        target: &DriveTarget,
        result: Result<Vec<CloudItem>, String>,
    ) {
        let key = (account.to_owned(), target.cache_key());
        if let Err(e) = &result
            && matches!(self.cloud_lists.get(&key), Some(Some(Ok(_))))
        {
            eprintln!("cloud: can't refresh {}: {e}", target.cache_key());
            return;
        }
        if let Ok(items) = &result {
            for item in items {
                if item.is_folder {
                    continue;
                }
                let path = PathBuf::from(cloud::cloud_uri(account, &item.id));
                self.cloud_meta.insert(
                    path,
                    CloudMeta {
                        name: item.name.clone(),
                        kind: item.media_kind.unwrap_or(MediaKind::Video),
                        modified_time: item.modified_time,
                    },
                );
            }
        }
        self.cloud_lists.insert(key, Some(result));
    }

    /// Clears cached Google Drive listings (e.g. on Resync or account disconnect).
    pub fn forget_cloud_folders(&mut self) {
        self.cloud_lists.clear();
        self.cloud_times.clear();
    }

    pub fn cloud_item_label(&self, path: &Path) -> Option<&str> {
        self.cloud_meta.get(path).map(|m| m.name.as_str())
    }

    /// A feed fetch finished. A feed whose title is known now gets it as its name. A refresh
    /// that failed keeps the episodes fetched before.
    pub fn feed_fetched(&mut self, url: &str, result: Result<Feed, String>) {
        if let Err(e) = &result
            && matches!(self.feeds.get(url), Some(Some(Ok(_))))
        {
            eprintln!("podcast: can't refresh {}: {e}", net::redact(url));
            return;
        }
        if let Ok(feed) = &result
            && !feed.title.is_empty()
            && let Some(a) =
                (self.addresses.iter_mut()).find(|a| a.kind == NetKind::Podcast && a.url == url)
        {
            a.name = feed.title.clone();
        }
        self.feeds.insert(url.into(), Some(result));
    }

    pub fn stations_fetched(&mut self, result: Result<Vec<Station>, String>) {
        self.stations = Some(Some(result));
    }

    /// Forgets a fetch of `place` that failed, so showing it again tries again.
    pub fn retry_failed(&mut self, place: &Place) {
        match place {
            Place::Podcast(url) if matches!(self.feeds.get(url), Some(Some(Err(_)))) => {
                self.feeds.remove(url);
            }
            Place::Radio if matches!(self.stations, Some(Some(Err(_)))) => self.stations = None,
            Place::CloudDrive {
                account, target, ..
            } => {
                let key = (account.clone(), target.cache_key());
                if matches!(self.cloud_lists.get(&key), Some(Some(Err(_)))) {
                    self.cloud_lists.remove(&key);
                }
            }
            _ => {}
        }
    }

    /// The playable files of a place in display order (the play queue for next and previous).
    pub fn media_in(&self, place: &Place) -> Vec<PathBuf> {
        let entries = self.raw_entries(place, QUEUE).into_iter();
        entries
            .filter_map(|e| match e {
                Entry::Media { path, .. } => Some(path),
                _ => None,
            })
            .collect()
    }

    /// Moves `path` to the top of the recent list with its position, both in seconds.
    /// A play counts when a file becomes the most recent one, so calling this every few seconds
    /// during one playback counts once.
    pub fn record_position(&mut self, path: &Path, position: f64, duration: f64) {
        let path = abs(path);
        let finite = |s: f64| if s.is_finite() { s.max(0.0) } else { 0.0 };
        if self.recent.first().is_none_or(|r| r.path != path) {
            *self.plays.entry(path.clone()).or_default() += 1;
        }
        self.recent.retain(|r| r.path != path);
        let (position, duration) = (finite(position), finite(duration));
        self.recent.insert(
            0,
            Recent {
                path,
                position,
                duration,
            },
        );
        self.recent.truncate(MAX_RECENT);
    }

    /// Where to resume `path`: only when 2% to 95% of it has been watched.
    pub fn resume_position(&self, path: &Path) -> Option<f64> {
        let path = abs(path);
        let r = self.recent.iter().find(|r| r.path == path)?;
        let f = r.fraction()?;
        (RESUME_FROM..FINISHED_AT)
            .contains(&f)
            .then_some(r.position)
    }

    /// Settings' "Clear history": forgets what was played, where, and how often.
    pub fn clear_history(&mut self) {
        self.recent.clear();
        self.plays.clear();
        self.visits.clear();
        self.playlist_plays.clear();
    }

    pub fn visit_folder(&mut self, path: &Path) {
        *self.visits.entry(abs(path)).or_default() += 1;
    }

    fn playlist_dir(&self) -> PathBuf {
        self.dir.join("playlists")
    }

    fn playlist_file(&self, name: &str) -> io::Result<PathBuf> {
        check_name(name)?;
        Ok(self.playlist_dir().join(format!("{name}.m3u")))
    }

    /// Playlist names, sorted.
    pub fn playlists(&self) -> Vec<String> {
        let entries = fs::read_dir(self.playlist_dir())
            .into_iter()
            .flatten()
            .flatten();
        let mut names: Vec<String> = entries
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("m3u")))
            .map(|p| stem_of(&p))
            .collect();
        names.sort_by(|a, b| natural_cmp(a, b));
        names
    }

    /// Creates an empty playlist; fails if the name is invalid or taken.
    pub fn create_playlist(&mut self, name: &str) -> io::Result<()> {
        let file = self.playlist_file(name)?;
        fs::create_dir_all(self.playlist_dir())?;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(file)?;
        io::Write::write_all(&mut f, format!("{M3U_HEADER}\n").as_bytes())
    }

    /// Appends `path` to a playlist, creating the playlist if needed.
    pub fn add_to_playlist(&mut self, name: &str, path: &Path) -> io::Result<()> {
        let file = self.playlist_file(name)?;
        let path = abs(path);
        let line = path
            .to_str()
            .filter(|p| !p.contains(['\n', '\r']))
            .ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidInput, "path can't go in a playlist")
            })?;
        // As bytes: a playlist from another program may not be UTF-8, and its lines stay as
        // they are.
        let mut bytes = match fs::read(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        if bytes.is_empty() {
            bytes = format!("{M3U_HEADER}\n").into_bytes();
        } else if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(format!("{line}\n").as_bytes());
        fs::create_dir_all(self.playlist_dir())?;
        write_replacing(&file, &bytes)
    }

    /// The files of a playlist in order. Relative lines resolve against the playlists folder.
    pub fn playlist_items(&self, name: &str) -> Vec<PathBuf> {
        let Ok(file) = self.playlist_file(name) else {
            return Vec::new();
        };
        let Ok(bytes) = fs::read(file) else {
            return Vec::new();
        };
        let dir = self.playlist_dir();
        String::from_utf8_lossy(&bytes)
            .lines()
            .filter_map(|line| playlist_entry(line, &dir))
            .collect()
    }

    pub fn record_playlist_play(&mut self, name: &str) {
        if check_name(name).is_ok() {
            *self.playlist_plays.entry(name.into()).or_default() += 1;
        }
    }

    /// The playlist's .m3u file, which also stands for the playlist in the favourites.
    pub fn playlist_path(&self, name: &str) -> Option<PathBuf> {
        self.playlist_file(name).ok().map(|p| abs(&p))
    }

    /// Renames a playlist with its play count, thumbnail, favourite and track choices. Fails if
    /// either name is invalid or `new` is taken; a change of case only is allowed.
    pub fn rename_playlist(&mut self, old: &str, new: &str) -> io::Result<()> {
        let from = self.playlist_file(old)?;
        let to = self.playlist_file(new)?;
        if old == new {
            return Ok(());
        }
        let same_file = |a: &Path, b: &Path| {
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS,
                FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
                GetFileInformationByHandle, OPEN_EXISTING,
            };
            use windows::core::HSTRING;
            let identity = |path: &Path| unsafe {
                let handle = CreateFileW(
                    &HSTRING::from(path.as_os_str()),
                    FILE_READ_ATTRIBUTES.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
                .ok()?;
                let mut info = BY_HANDLE_FILE_INFORMATION::default();
                let result = GetFileInformationByHandle(handle, &mut info);
                _ = CloseHandle(handle);
                result.ok()?;
                Some((
                    info.dwVolumeSerialNumber,
                    info.nFileIndexHigh,
                    info.nFileIndexLow,
                ))
            };
            match (identity(a), identity(b)) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            }
        };
        if to.exists() && !same_file(&from, &to) {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!("a playlist called {new:?} already exists"),
            ));
        }
        let (old_path, new_path) = (abs(&from), abs(&to));
        fs::rename(from, to)?;
        if let Some(n) = self.playlist_plays.remove(old) {
            self.playlist_plays.insert(new.into(), n);
        }
        if let Some(p) = self.thumbnails.remove(old) {
            self.thumbnails.insert(new.into(), p);
        }
        if let Some(t) = self.picks.remove(&playlist_scope(old)) {
            self.picks.insert(playlist_scope(new), t);
        }
        for p in &mut self.favorites {
            if *p == old_path {
                p.clone_from(&new_path);
            }
        }
        Ok(())
    }

    /// Deletes a playlist file and what the library keeps about it.
    pub fn delete_playlist(&mut self, name: &str) -> io::Result<()> {
        let file = self.playlist_file(name)?;
        let path = abs(&file);
        fs::remove_file(file)?;
        self.playlist_plays.remove(name);
        self.thumbnails.remove(name);
        self.picks.remove(&playlist_scope(name));
        self.favorites.retain(|p| *p != path);
        Ok(())
    }

    /// Removes item `index` (as [`Library::playlist_items`] counts) and its `#EXTINF` line,
    /// keeping every other line of the file byte for byte as it was, line end and encoding too.
    pub fn remove_from_playlist(&mut self, name: &str, index: usize) -> io::Result<()> {
        let file = self.playlist_file(name)?;
        let bytes = fs::read(&file)?;
        // Each line with its line end, and as `playlist_items` reads it.
        let raw: Vec<&[u8]> = bytes.split_inclusive(|&b| b == b'\n').collect();
        let text: Vec<String> = (raw.iter())
            .map(|l| {
                let l = l.strip_suffix(b"\n").unwrap_or(l);
                let l = l.strip_suffix(b"\r").unwrap_or(l);
                String::from_utf8_lossy(l).into_owned()
            })
            .collect();
        let dir = self.playlist_dir();
        let is_item = |l: &str| playlist_entry(l, &dir).is_some();
        let at = (0..text.len())
            .filter(|&i| is_item(&text[i]))
            .nth(index)
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("{name} has no item {index}"),
                )
            })?;
        let mut start = at;
        while start > 0 && text[start - 1].trim().starts_with("#EXTINF") {
            start -= 1;
        }
        write_replacing(&file, &[&raw[..start], &raw[at + 1..]].concat().concat())
    }

    pub fn playlist_thumbnail(&self, name: &str) -> Option<&Path> {
        self.thumbnails.get(name).map(PathBuf::as_path)
    }

    /// Sets or, with None, clears the picture a playlist shows.
    pub fn set_playlist_thumbnail(&mut self, name: &str, image: Option<&Path>) {
        match image {
            Some(p) if check_name(name).is_ok() => _ = self.thumbnails.insert(name.into(), abs(p)),
            _ => _ = self.thumbnails.remove(name),
        }
    }

    /// Marks a file as watched to the end, or clears where it stopped. Marking a file never
    /// played adds it to the end of the recent list, without counting a play.
    pub fn mark_watched(&mut self, path: &Path, watched: bool) {
        let path = abs(path);
        match self.recent.iter_mut().find(|r| r.path == path) {
            Some(r) if watched => {
                // An unknown length still needs a fraction of 1.
                if r.duration <= 0.0 {
                    r.duration = 1.0;
                }
                r.position = r.duration;
            }
            Some(r) => r.position = 0.0,
            None if watched => {
                if self.recent.len() >= MAX_RECENT {
                    self.recent.pop();
                }
                self.recent.push(Recent {
                    path,
                    position: 1.0,
                    duration: 1.0,
                });
            }
            None => {}
        }
    }

    /// Adds `path` (a file, folder or playlist file) to the favourites, or takes it out.
    pub fn set_favorite(&mut self, path: &Path, favorite: bool) {
        let path = abs(path);
        let known = self.favorites.contains(&path);
        if favorite && !known {
            self.favorites.push(path);
        } else if !favorite {
            self.favorites.retain(|p| *p != path);
        }
    }

    pub fn is_favorite(&self, path: &Path) -> bool {
        self.favorites.contains(&abs(path))
    }

    /// How a favourite shows on Home: a playlist, a media file or a folder. Playlists and folders
    /// that are gone are left out; `found` is as for [`Library::home_with`].
    fn favorite_entry(&self, path: &Path, found: &dyn Fn(&Path) -> Option<Found>) -> Option<Entry> {
        let is = |want: Found| found(path).is_none_or(|f| f == want);
        if path.parent() == Some(abs(&self.playlist_dir()).as_path()) {
            let name = stem_of(path);
            return is(Found::File).then(|| folder(&name, Place::Playlist(name.clone())));
        }
        if cloud::is_cloud_path(path) || self.media_kind_of(path).is_some() {
            return Some(self.file_media(path));
        }
        let section = self.section_of(path).unwrap_or(Section::Videos);
        is(Found::Folder).then(|| folder(&name_of(path), Place::Folder(section, path.to_owned())))
    }

    /// Replaces the music index with the result of a scan. Blank tags count as missing.
    pub fn set_tracks(&mut self, mut tracks: Vec<Track>) {
        self.music_scanned = true;
        for t in &mut tracks {
            for tag in [&mut t.title, &mut t.artist, &mut t.album, &mut t.genre] {
                *tag = tag
                    .take()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
            }
        }
        tracks.sort_by(|a, b| natural_cmp(&a.path.to_string_lossy(), &b.path.to_string_lossy()));
        self.track_at = tracks
            .iter()
            .enumerate()
            .map(|(i, t)| (t.path.clone(), i))
            .collect();
        self.tracks = tracks;
    }

    /// Whether the background search changed its answer for a listed folder since the last call,
    /// so the listing on screen should be redone.
    pub fn media_folders_changed(&self) -> bool {
        self.media_dirs.take_changed()
    }

    /// When each of `paths` was last modified, for the date sorts. They are read off the
    /// caller's thread, as a folder's listing is: the last times read, or those read within a
    /// moment the first time. None until then; the page is redone when they come (see
    /// [`Library::media_folders_changed`]).
    pub fn modified_times(&self, paths: &[PathBuf]) -> Option<Vec<Option<SystemTime>>> {
        if paths.iter().any(|p| cloud::is_cloud_path(p)) {
            return Some(
                paths
                    .iter()
                    .map(|p| self.cloud_meta.get(p).and_then(|m| m.modified_time))
                    .collect(),
            );
        }
        self.media_dirs.times(paths, PAGE)
    }

    /// Lists every folder and searches it for media again the next time it shows (Resync).
    pub fn forget_media_folders(&self) {
        self.media_dirs.forget();
    }

    /// Every audio file under the Music roots, for the scanner to probe.
    #[cfg(test)]
    fn music_files(&self) -> Vec<PathBuf> {
        music_files(&self.music_roots)
    }

    pub fn track(&self, path: &Path) -> Option<&Track> {
        self.track_at.get(path).map(|&i| &self.tracks[i])
    }

    /// Media kind of a local path or a known `gdrive://` item.
    fn media_kind_of(&self, path: &Path) -> Option<MediaKind> {
        if let Some(meta) = self.cloud_meta.get(path) {
            return Some(meta.kind);
        }
        if cloud::is_cloud_path(path) {
            return Some(MediaKind::Video);
        }
        media_kind(path)
    }

    /// A file shown by name, with its artist and album when the music index knows them.
    fn file_media(&self, path: &Path) -> Entry {
        if let Some(meta) = self.cloud_meta.get(path) {
            return Entry::Media {
                label: meta.name.clone(),
                path: path.to_path_buf(),
                kind: meta.kind,
                subtitle: Some("Google Drive".into()),
                album: None,
                progress: None,
                finished: false,
            };
        }
        if cloud::is_cloud_path(path) {
            return Entry::Media {
                label: cloud::lookup_display_name(path)
                    .unwrap_or_else(|| "Google Drive Video".into()),
                path: path.to_path_buf(),
                kind: MediaKind::Video,
                subtitle: Some("Google Drive".into()),
                album: None,
                progress: None,
                finished: false,
            };
        }
        let track = self.track(path);
        let artist = track.and_then(|t| t.artist.clone());
        media(
            path,
            name_of(path),
            artist,
            track.and_then(|t| t.album.clone()),
        )
    }

    /// The root section a folder belongs to.
    fn section_of(&self, path: &Path) -> Option<Section> {
        [Section::Videos, Section::Music]
            .into_iter()
            .find(|&s| self.root_list(s).iter().any(|r| path.starts_with(r)))
    }
}

/// The last save before quitting is on disk before the process ends.
impl Drop for Library {
    fn drop(&mut self) {
        finish_writes();
    }
}

/// Video or audio, by extension, ignoring case.
pub fn media_kind(path: &Path) -> Option<MediaKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if VIDEO_EXTS.contains(&ext.as_str()) {
        Some(MediaKind::Video)
    } else if AUDIO_EXTS.contains(&ext.as_str()) {
        Some(MediaKind::Audio)
    } else {
        None
    }
}

fn music_views() -> [(&'static str, Place); 4] {
    [
        ("Songs", Place::Songs),
        ("Albums", Place::Albums),
        ("Artists", Place::Artists),
        ("Genres", Place::Genres),
    ]
}

/// The tag a music view groups by.
fn tag<'a>(t: &'a Track, view: &Place) -> Option<&'a str> {
    match view {
        Place::Albums | Place::Album(_) => t.album.as_deref(),
        Place::Artists | Place::Artist(_) => t.artist.as_deref(),
        Place::Genres | Place::Genre(_) => t.genre.as_deref(),
        _ => None,
    }
}

fn folder(label: &str, place: Place) -> Entry {
    Entry::Folder {
        label: label.into(),
        place,
    }
}

fn action(label: &str, action: Action) -> Entry {
    Entry::Action {
        label: label.into(),
        action,
    }
}

fn crumb(label: &str, place: Place) -> Crumb {
    Crumb {
        label: label.into(),
        place,
    }
}

fn media(path: &Path, label: String, subtitle: Option<String>, album: Option<String>) -> Entry {
    Entry::Media {
        label,
        path: path.to_path_buf(),
        kind: media_kind(path).unwrap_or(MediaKind::Video),
        subtitle,
        album,
        progress: None,
        finished: false,
    }
}

/// A podcast episode or radio station: played from its address, listed as audio.
fn stream_media(url: &str, title: &str, subtitle: Option<String>) -> Entry {
    Entry::Media {
        label: title.into(),
        path: PathBuf::from(url),
        kind: MediaKind::Audio,
        subtitle: subtitle.filter(|s| !s.is_empty()),
        album: None,
        progress: None,
        finished: false,
    }
}

/// A line in place of a list that isn't there: still loading, or why it failed.
fn notice(text: &str) -> Entry {
    Entry::Header {
        label: text.into(),
        more: None,
    }
}

fn track_media(t: &Track) -> Entry {
    let title = t.title.clone().unwrap_or_else(|| stem_of(&t.path));
    media(&t.path, title, t.artist.clone(), t.album.clone())
}

/// The file or folder name, or the whole path for a drive root like `D:\`.
fn name_of(path: &Path) -> String {
    // A stream's name comes from its path, never its user name and password.
    if net::is_url_path(path) {
        return net::url_name(&path.to_string_lossy());
    }
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

fn stem_of(path: &Path) -> String {
    if net::is_url_path(path) {
        let name = name_of(path);
        return Path::new(&name)
            .file_stem()
            .map_or(name.clone(), |s| s.to_string_lossy().into_owned());
    }
    path.file_stem()
        .map_or_else(|| name_of(path), |n| n.to_string_lossy().into_owned())
}

/// Absolute form of `path`, so lookups match however the file was opened. A stream address
/// stays as it is; it would read as a path relative to the current folder.
///
/// Windows resolves dot components before following junctions. Use the same path rules
/// without resolving the junction itself, so existing library keys stay stable.
pub fn abs(path: &Path) -> PathBuf {
    if crate::net::is_address(path) {
        return path.to_path_buf();
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Keys with a nonzero count, highest count first, ties in key order.
fn top<K: Ord>(counts: impl IntoIterator<Item = (K, u32)>) -> Vec<K> {
    let mut v: Vec<(K, u32)> = counts.into_iter().filter(|c| c.1 > 0).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v.into_iter().map(|c| c.0).collect()
}

/// Rejects playlist names that can't be a file name on Windows.
pub fn check_name(name: &str) -> io::Result<()> {
    let device = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (device.len() == 4
            && (device.starts_with("COM") || device.starts_with("LPT"))
            && device.ends_with(|c: char| c.is_ascii_digit()));
    let bad = name.trim().is_empty()
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
        || reserved;
    if bad {
        Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("invalid playlist name {name:?}"),
        ))
    } else {
        Ok(())
    }
}

type Named = Vec<(String, PathBuf)>;

/// Settings' "Show hidden files": folder listings include hidden and dot files.
pub static SHOW_HIDDEN: AtomicBool = AtomicBool::new(false);

/// What is at a path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Found {
    Folder,
    File,
    Nothing,
}

/// What is at `path`, following links. Anything that can't be read counts as nothing.
fn found_at(path: &Path) -> Found {
    #[cfg(test)]
    tests::stall(path);
    match fs::metadata(path) {
        Ok(m) if m.is_dir() => Found::Folder,
        Ok(_) => Found::File,
        Err(_) => Found::Nothing,
    }
}

/// When `path` was last modified, following links; None when it can't be read.
fn modified_at(path: &Path) -> Option<SystemTime> {
    #[cfg(test)]
    tests::stall(path);
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The visible subfolders and files of `dir`, each sorted by name in natural order.
fn list_dir(dir: &Path) -> (Named, Named) {
    list_dir_as(dir, SHOW_HIDDEN.load(Relaxed))
}

/// [`list_dir`], with hidden files and folders shown when `show_hidden` is set.
fn list_dir_as(dir: &Path, show_hidden: bool) -> (Named, Named) {
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    #[cfg(test)]
    tests::stall(dir);
    let (mut dirs, mut files) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // The hidden attribute also covers $RECYCLE.BIN and System Volume Information on drive roots.
        let hidden = entry
            .metadata()
            .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0);
        if (hidden || name.starts_with('.')) && !show_hidden {
            continue;
        }
        let path = entry.path();
        // Follow symlinks and junctions to folders; the depth caps keep loops finite.
        let is_dir = entry
            .file_type()
            .is_ok_and(|t| t.is_dir() || t.is_symlink() && path.is_dir());
        if is_dir {
            dirs.push((name, path))
        } else {
            files.push((name, path))
        }
    }
    dirs.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    files.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    (dirs, files)
}

/// Which folders hold media, searched for by one background thread so a listing never waits on
/// it: a drive root can hold thousands of folders, and the window froze for minutes walking them.
/// A subfolder lists until the search finds it holds no media. A listing shows the answers it has
/// at once and checks those older than `MEDIA_RECHECK` again, so a folder that gains or loses its
/// media shows or goes the next time its parent is opened. `forget` (Resync) drops them all.
///
/// The pages' own file system calls (a folder's listing, Home's checks that what it shows is
/// still there, the date sorts' modification times) are made off the caller's thread too, each [`Ask`] on a thread of its own, since
/// a share that doesn't answer holds a call up for the network timeout. See [`MediaDirs::look`].
#[derive(Default)]
struct MediaDirs(Arc<(Mutex<DirSearch>, Condvar)>);

/// How old a folder's answer gets before a listing has it searched again. Long enough that the
/// listings the search's own answers redo don't start it over.
const MEDIA_RECHECK: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a page waits for an answer it has never had before showing without it, so a local
/// folder still lists at once. Tests allow longer, since they run many at a time.
const LOOKUP_WAIT: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(test) { 1000 } else { 100 });
/// How long making a play queue from a folder waits for its listing: a queue made without it
/// would hold nothing.
const QUEUE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// How old an answer gets before the page that uses it has it asked again, showing the old
/// answer meanwhile.
const LOOK_AGAIN: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a caller waits for the file system's answers, and whether one older than
/// `LOOK_AGAIN` will do meanwhile.
#[derive(Clone, Copy, Debug)]
struct Patience {
    wait: std::time::Duration,
    fresh: bool,
}

/// A page shows at once with what it knows, and is redone when newer answers come.
const PAGE: Patience = Patience {
    wait: LOOKUP_WAIT,
    fresh: false,
};
/// A play queue is made once and nothing redoes it, so it waits for the folder as it is now,
/// taking the old listing only when the new one doesn't come in time.
const QUEUE: Patience = Patience {
    wait: QUEUE_WAIT,
    fresh: true,
};
/// Answers kept; the oldest goes beyond that.
const MAX_ANSWERS: usize = 1000;

/// A page's question for the file system.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Ask {
    /// A folder's visible subfolders and files, as [`list_dir`] gives them, and whether hidden
    /// ones show (`SHOW_HIDDEN`), so a listing made before that changed isn't shown after.
    List(PathBuf, bool),
    /// What is at a path, as [`found_at`] tells.
    Kind(PathBuf),
    /// When each of a page's files and folders was last modified, all in one go.
    Times(Vec<PathBuf>),
}

#[derive(Clone, PartialEq, Debug)]
enum Answer {
    List(Named, Named),
    Kind(Found),
    Times(Vec<Option<SystemTime>>),
}

#[derive(Default)]
struct DirSearch {
    /// Whether each folder holds media, and when that was found.
    known: HashMap<PathBuf, (bool, std::time::Instant)>,
    /// The folders the latest listing asked about and the search hasn't reached.
    queue: VecDeque<PathBuf>,
    running: bool,
    /// Set when the search's answer for a listed folder changed, or a page's answer came after
    /// the page was shown without it, so the page should be redone.
    changed: bool,
    /// The pages' answers, and when each was found.
    answers: HashMap<Ask, (Answer, std::time::Instant)>,
    /// The asks a thread is answering, and those of them a caller is waiting for.
    asking: HashSet<Ask>,
    waiting: HashSet<Ask>,
}

impl MediaDirs {
    fn state(&self) -> std::sync::MutexGuard<'_, DirSearch> {
        self.0.0.lock().unwrap()
    }

    /// The answer to `ask` known now, if any. One not known yet, or older than `LOOK_AGAIN`, is
    /// asked for on a thread of its own unless a thread is on it already. Those a thread is
    /// answering and the caller has no answer for go into `asked`, for
    /// [`MediaDirs::wait_for`]; with `fresh`, those it has only an old answer for too.
    fn look(&self, ask: &Ask, asked: &mut Vec<Ask>, fresh: bool) -> Option<Answer> {
        let mut s = self.state();
        let known = s.answers.get(ask).cloned();
        let old = known
            .as_ref()
            .is_none_or(|(_, at)| at.elapsed() > LOOK_AGAIN);
        if old && s.asking.insert(ask.clone()) {
            let (shared, question) = (self.0.clone(), ask.clone());
            let spawned = std::thread::Builder::new().spawn(move || answer(&shared, question));
            if spawned.is_err() {
                s.asking.remove(ask);
            }
        }
        if s.asking.contains(ask) && (known.is_none() || (fresh && old)) {
            asked.push(ask.clone());
        }
        known.map(|(answer, _)| answer)
    }

    /// Waits up to `wait` for the answers to `asks`, and says whether any came.
    fn wait_for(&self, asks: Vec<Ask>, wait: std::time::Duration) -> bool {
        if asks.is_empty() {
            return false;
        }
        let deadline = std::time::Instant::now() + wait;
        let mut s = self.state();
        s.waiting.extend(asks.iter().cloned());
        while asks.iter().any(|a| s.asking.contains(a)) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            s = self.0.1.wait_timeout(s, left).unwrap().0;
        }
        for a in &asks {
            s.waiting.remove(a);
        }
        asks.iter().any(|a| !s.asking.contains(a))
    }

    /// What is at `path`, if known yet; see [`MediaDirs::look`].
    fn found(&self, path: &Path, asked: &mut Vec<Ask>) -> Option<Found> {
        match self.look(&Ask::Kind(path.to_owned()), asked, false)? {
            Answer::Kind(found) => Some(found),
            _ => None,
        }
    }

    /// The answer to `ask`: the last one, or if there is none yet (or, as `patience` says, only
    /// an old one), the one that comes within its wait, else the old one.
    fn answer_within(&self, ask: &Ask, patience: Patience) -> Option<Answer> {
        let mut asked = Vec::new();
        let known = self.look(ask, &mut asked, patience.fresh);
        if self.wait_for(asked, patience.wait) {
            return self.state().answers.get(ask).map(|(a, _)| a.clone());
        }
        known
    }

    /// `dir`'s listing; see [`MediaDirs::answer_within`].
    fn listing(&self, dir: &Path, patience: Patience) -> Option<(Named, Named)> {
        let ask = Ask::List(dir.to_owned(), SHOW_HIDDEN.load(Relaxed));
        match self.answer_within(&ask, patience)? {
            Answer::List(dirs, files) => Some((dirs, files)),
            _ => None,
        }
    }

    /// When each of `paths` was last modified; see [`MediaDirs::answer_within`].
    fn times(&self, paths: &[PathBuf], patience: Patience) -> Option<Vec<Option<SystemTime>>> {
        if paths.is_empty() {
            return Some(Vec::new());
        }
        match self.answer_within(&Ask::Times(paths.to_vec()), patience)? {
            Answer::Times(times) => Some(times),
            _ => None,
        }
    }

    /// The subfolders of `dirs` to list. Those not searched yet are kept; they and those with an
    /// old answer are queued, in place of what an earlier listing queued.
    fn keep(&self, dirs: Named) -> Named {
        let mut s = self.state();
        s.queue.clear();
        let kept: Named = dirs
            .into_iter()
            .filter(|(_, d)| {
                let known = s.known.get(d).copied();
                if known.is_none_or(|(_, at)| at.elapsed() > MEDIA_RECHECK) {
                    s.queue.push_back(d.clone());
                }
                known.is_none_or(|(has, _)| has)
            })
            .collect();
        if !s.queue.is_empty() && !s.running {
            s.running = true;
            let shared = self.0.clone();
            std::thread::spawn(move || search_dirs(&shared.0));
        }
        kept
    }

    /// Whether a search changed its answer for a listed folder since the last call.
    fn take_changed(&self) -> bool {
        std::mem::take(&mut self.state().changed)
    }

    fn forget(&self) {
        let mut s = self.state();
        s.known.clear();
        s.answers.clear();
    }

    /// Makes every answer old enough to be searched again.
    #[cfg(test)]
    fn age(&self) {
        let then = std::time::Instant::now() - 2 * MEDIA_RECHECK;
        for (_, at) in self.state().known.values_mut() {
            *at = then;
        }
    }

    /// Makes the pages' answers old, as though they were found a while ago.
    #[cfg(test)]
    fn age_answers(&self) {
        let then = std::time::Instant::now() - 2 * LOOK_AGAIN;
        for (_, at) in self.state().answers.values_mut() {
            *at = then;
        }
    }

    /// Waits for the queued searches and the asks being answered.
    #[cfg(test)]
    fn settle(&self) {
        while self.state().running || !self.state().asking.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

fn search_dirs(state: &Mutex<DirSearch>) {
    loop {
        let dir = {
            let mut s = state.lock().unwrap();
            let Some(dir) = s.queue.pop_front() else {
                s.running = false;
                return;
            };
            dir
        };
        // Only a folder known to hold no media goes from the listing.
        let has = has_media(&dir, MEDIA_SEARCH_DEPTH) != Some(false);
        let mut s = state.lock().unwrap();
        // A folder listed before its first answer only changes the listing if it goes.
        let was = s.known.get(&dir).is_none_or(|&(had, _)| had);
        s.known.insert(dir, (has, std::time::Instant::now()));
        s.changed |= has != was;
    }
}

/// Answers `ask`, on a thread of its own (see [`MediaDirs::look`]).
fn answer(shared: &(Mutex<DirSearch>, Condvar), ask: Ask) {
    let new = match &ask {
        Ask::List(dir, hidden) => {
            let (dirs, files) = list_dir_as(dir, *hidden);
            Answer::List(dirs, files)
        }
        Ask::Kind(path) => Answer::Kind(found_at(path)),
        Ask::Times(paths) => Answer::Times(paths.iter().map(|p| modified_at(p)).collect()),
    };
    let mut s = shared.0.lock().unwrap();
    s.asking.remove(&ask);
    // A caller waiting shows this answer itself. A page shown before it came shows the answer
    // before, or none: a folder still loading, or a path taken to be there. A page may show
    // the answer before even when another caller (a play queue) waited for this one.
    let old = s.answers.get(&ask);
    let differs = old.is_none_or(|(old, _)| *old != new);
    s.changed |= differs && (old.is_some() || !s.waiting.contains(&ask));
    s.answers.insert(ask, (new, std::time::Instant::now()));
    if s.answers.len() > MAX_ANSWERS {
        let oldest = (s.answers.iter())
            .min_by_key(|(_, (_, at))| *at)
            .map(|(ask, _)| ask.clone());
        if let Some(oldest) = oldest {
            s.answers.remove(&oldest);
        }
    }
    shared.1.notify_all();
}

/// Every audio file under the Music folders `roots`, each once.
pub fn music_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut folders = Folders::default();
    for root in roots {
        walk(root, MUSIC_SCAN_DEPTH, &mut folders, &mut |p| {
            if media_kind(&p) == Some(MediaKind::Audio) && seen.insert(p.clone()) {
                out.push(p);
            }
        });
    }
    out
}

/// Whether `dir` or its subfolders, `depth` levels in all, hold any media file. None when the
/// search stopped before it could tell: subfolders deeper than `depth`, or more folders than a
/// walk lists, are left unsearched, and the media may be in them.
fn has_media(dir: &Path, depth: usize) -> Option<bool> {
    fn search(dir: &Path, depth: usize, folders: &mut Folders) -> Option<bool> {
        if folders.full() {
            return None;
        }
        if !folders.first_visit(dir) {
            // Searched already, by another path to it.
            return Some(false);
        }
        let (dirs, files) = list_dir(dir);
        if files.iter().any(|(_, p)| media_kind(p).is_some()) {
            return Some(true);
        }
        if dirs.is_empty() {
            return Some(false);
        }
        if depth <= 1 {
            return None;
        }
        let mut unknown = false;
        for (_, d) in &dirs {
            match search(d, depth - 1, folders) {
                Some(true) => return Some(true),
                Some(false) => {}
                None => unknown = true,
            }
        }
        (!unknown).then_some(false)
    }
    search(dir, depth, &mut Folders::default())
}

/// The folders a walk has been in. Junctions and links are followed, so without this a folder
/// with a few links back to itself would be walked an exponential number of times.
#[derive(Default)]
struct Folders(HashSet<PathBuf>);

impl Folders {
    /// Most folders one walk lists: a share can make up endless ones that resolve to no
    /// folder seen before.
    const MAX: usize = 100_000;

    /// Whether to go into `dir`: not seen before, by where it really is, and under the cap.
    fn first_visit(&mut self, dir: &Path) -> bool {
        let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
        !self.full() && self.0.insert(real)
    }

    /// Whether the walk has listed as many folders as it may.
    fn full(&self) -> bool {
        self.0.len() >= Self::MAX
    }
}

/// Calls `found` for every visible file in `dir` and up to `depth` levels below it.
fn walk(dir: &Path, depth: usize, folders: &mut Folders, found: &mut impl FnMut(PathBuf)) {
    if !folders.first_visit(dir) {
        return;
    }
    let (dirs, files) = list_dir(dir);
    for (_, p) in files {
        found(p);
    }
    if depth > 0 {
        for (_, d) in dirs {
            walk(&d, depth - 1, folders, found);
        }
    }
}

/// Case-insensitive order with digit runs compared as numbers, so "E2" sorts before "E10".
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    let digits = |it: &mut std::iter::Peekable<std::str::Chars>| {
        let mut s = String::new();
        while let Some(c) = it.next_if(char::is_ascii_digit) {
            s.push(c);
        }
        s
    };
    loop {
        let ord = match (x.peek().copied(), y.peek().copied()) {
            (None, None) => break,
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let (m, n) = (digits(&mut x), digits(&mut y));
                let (m, n) = (m.trim_start_matches('0'), n.trim_start_matches('0'));
                m.len().cmp(&n.len()).then_with(|| m.cmp(n))
            }
            (Some(c), Some(d)) => {
                x.next();
                y.next();
                c.to_lowercase().cmp(d.to_lowercase())
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    // Equal apart from case or leading zeros: fall back to a plain compare so the order is stable.
    a.cmp(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    /// A fresh folder under the system temp folder, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Relaxed);
            let dir = env::temp_dir().join(format!("wushang-lib-test-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        /// Creates an empty file and its parent folders.
        fn touch(&self, rel: &str) -> PathBuf {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"").unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Folders whose file system calls wait, as those on a share that doesn't answer do, until
    /// the test that put them here takes them out.
    static STALLED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(super) fn stall(path: &Path) {
        while STALLED.lock().unwrap().iter().any(|p| path.starts_with(p)) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The entries' labels joined by "|", which keeps the expected lists on one line.
    fn labels(entries: &[Entry]) -> String {
        entries
            .iter()
            .map(Entry::label)
            .collect::<Vec<_>>()
            .join("|")
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["E10", "e2", "E1", "Season 10", "season 9", "a", "B", "E02"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            v,
            ["a", "B", "E1", "E02", "e2", "E10", "season 9", "Season 10"]
        );
    }

    #[test]
    fn kinds_by_extension() {
        assert_eq!(media_kind(Path::new(r"C:\a\b.MKV")), Some(MediaKind::Video));
        assert_eq!(media_kind(Path::new("song.Flac")), Some(MediaKind::Audio));
        assert_eq!(media_kind(Path::new("notes.txt")), None);
        assert_eq!(media_kind(Path::new("noext")), None);
    }

    #[test]
    fn folder_entries_sorted_and_empty_folders_skipped() {
        let tmp = TempDir::new();
        let shows = tmp.0.join("Shows");
        for f in [
            "Shows/E10.mp4",
            "Shows/E2.mp4",
            "Shows/e1.mkv",
            "Shows/readme.txt",
            "Shows/.secret.mp4",
            "Shows/Season 10/a.mp4",
            "Shows/Season 2/a.mp4",
            "Shows/season 1/a.mp4",
            "Shows/Empty/notes.txt",
            "Shows/.hidden/x.mp4",
            "Shows/Deep/a/b/c/d.mp3",
            "Shows/TooDeep/a/b/c/d/e.mp3",
            "Shows/Bare/a/b/c/notes.txt",
        ] {
            tmp.touch(f);
        }
        let mut lib = Library::open(&tmp.0.join("state"), false);
        lib.add_root(Section::Videos, shows.clone());

        let place = Place::Folder(Section::Videos, shows.clone());
        // Subfolders list at once, and those without media drop out once the search is done.
        // One whose media may be deeper than the search goes stays, since it isn't known to be
        // empty.
        assert_eq!(
            labels(&lib.entries(&place)),
            "Bare|Deep|Empty|season 1|Season 2|Season 10|TooDeep|e1.mkv|E2.mp4|E10.mp4"
        );
        lib.media_dirs.settle();
        assert!(lib.media_folders_changed());
        assert!(!lib.media_folders_changed());
        let entries = lib.entries(&place);
        assert_eq!(
            labels(&entries),
            "Deep|season 1|Season 2|Season 10|TooDeep|e1.mkv|E2.mp4|E10.mp4"
        );
        // A video added to an empty folder shows once its answer is old and the folder is
        // listed again.
        tmp.touch("Shows/Empty/new.mp4");
        assert!(!labels(&lib.entries(&place)).contains("Empty"));
        lib.media_dirs.settle();
        assert!(!lib.media_folders_changed());
        lib.media_dirs.age();
        assert!(!labels(&lib.entries(&place)).contains("Empty"));
        lib.media_dirs.settle();
        assert!(lib.media_folders_changed());
        assert!(labels(&lib.entries(&place)).starts_with("Deep|Empty|season 1"));
        assert_eq!(
            entries[1],
            folder(
                "season 1",
                Place::Folder(Section::Videos, shows.join("season 1"))
            )
        );
        assert_eq!(
            lib.media_in(&place),
            ["e1.mkv", "E2.mp4", "E10.mp4"].map(|f| shows.join(f))
        );

        let page = lib.entries(&Place::Videos);
        assert_eq!(page[0], action("Add", Action::AddFolder(Section::Videos)));
        assert_eq!(page[1], folder("Shows", place));
    }

    /// A play queue is made from the folder as it is now: a file that came since a page last
    /// listed it joins, rather than the queue being that old listing, which nothing redoes.
    #[test]
    fn a_queue_lists_the_folder_as_it_is_now() {
        let tmp = TempDir::new();
        let show = tmp.0.join("Show");
        tmp.touch("Show/E01.mkv");
        let lib = Library::open(&tmp.0.join("state"), false);
        let place = Place::Folder(Section::Videos, show.clone());
        assert_eq!(lib.media_in(&place), [show.join("E01.mkv")]);
        tmp.touch("Show/E02.mkv");
        lib.media_dirs.age_answers();
        lib.media_dirs.settle();
        _ = lib.media_folders_changed();
        assert_eq!(
            lib.media_in(&place),
            [show.join("E01.mkv"), show.join("E02.mkv")]
        );
        // The page that showed the old listing is redone too.
        assert!(
            lib.media_folders_changed(),
            "the page keeps the old listing"
        );
    }

    /// A folder listing and Home's checks for what is still there wait for the file system off
    /// the caller's thread, so a share that doesn't answer can't freeze the window.
    #[test]
    fn a_share_that_does_not_answer_holds_up_no_page() {
        let tmp = TempDir::new();
        let share = tmp.0.join("Share");
        let film = tmp.touch("Share/film.mkv");
        tmp.touch("Share/Sub/x.mp4");
        let mut lib = Library::open(&tmp.0.join("state"), false);
        lib.add_root(Section::Videos, share.clone());
        lib.record_position(&film, 50.0, 100.0);
        lib.set_favorite(&share.join("Sub"), true);
        lib.visit_folder(&share);
        let place = Place::Folder(Section::Videos, share.clone());

        STALLED.lock().unwrap().push(share.clone());
        let shown = std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            let (lib, place) = (&lib, &place);
            s.spawn(move || _ = tx.send((lib.entries(place), lib.entries(&Place::Home))));
            // Each page waits up to LOOKUP_WAIT before showing what it has.
            let shown = rx.recv_timeout(std::time::Duration::from_secs(10));
            STALLED.lock().unwrap().retain(|p| *p != share);
            shown
        });
        let (listing, home) = shown.expect("the pages waited for the share");
        assert_eq!(labels(&listing), "Loading...");
        // Home shows what it couldn't check yet.
        assert_eq!(
            labels(&home),
            "Favorites|Sub|Continue Watching|film.mkv|Frequently Visited Folders|Share"
        );

        // Once the share answers, the pages are redone with what is there.
        lib.media_dirs.settle();
        assert!(lib.media_folders_changed());
        assert_eq!(labels(&lib.entries(&place)), "Sub|film.mkv");
    }

    /// The date sorts' modification times are read off the caller's thread too.
    #[test]
    fn modification_times_wait_for_no_share() {
        let tmp = TempDir::new();
        let share = tmp.0.join("Share");
        let film = tmp.touch("Share/film.mkv");
        let gone = share.join("gone.mkv");
        let lib = Library::open(&tmp.0.join("state"), false);
        let paths = [film.clone(), gone];

        STALLED.lock().unwrap().push(share.clone());
        let shown = std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            let (lib, paths) = (&lib, &paths);
            s.spawn(move || _ = tx.send(lib.modified_times(paths)));
            let shown = rx.recv_timeout(std::time::Duration::from_secs(10));
            STALLED.lock().unwrap().retain(|p| *p != share);
            shown
        });
        assert_eq!(shown.expect("the sort waited for the share"), None);

        // Once the share answers, the page is redone with the times.
        lib.media_dirs.settle();
        assert!(lib.media_folders_changed());
        let modified = fs::metadata(&film).unwrap().modified().ok();
        assert_eq!(lib.modified_times(&paths), Some(vec![modified, None]));
        assert_eq!(lib.modified_times(&[]), Some(Vec::new()));
    }

    #[test]
    fn crumbs_for_nested_folder() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        let root = PathBuf::from(r"C:\v\Shows");
        lib.add_root(Section::Videos, root.clone());
        let at = |p: &str| Place::Folder(Section::Videos, root.join(p));

        let crumbs = lib.crumbs(&at(r"The Wand\S01"));
        let expected = [
            crumb("Videos", Place::Videos),
            crumb("Shows", at("")),
            crumb("The Wand", at("The Wand")),
            crumb("S01", at(r"The Wand\S01")),
        ];
        assert_eq!(crumbs, expected);
        assert_eq!(lib.crumbs(&Place::Home), [crumb("Home", Place::Home)]);
        let album = Place::Album("Arrival".into());
        assert_eq!(
            lib.crumbs(&album),
            [
                crumb("Music", Place::Music),
                crumb("Albums", Place::Albums),
                crumb("Arrival", album.clone())
            ]
        );
    }

    #[test]
    fn state_roundtrip() {
        let tmp = TempDir::new();
        let videos = PathBuf::from(r"D:\Mÿ Vídeos\ドラマ");
        let film = PathBuf::from(r"D:\Mÿ Vídeos\a film.mkv");
        let song = PathBuf::from(r"E:\Music\b song.mp3");
        let mut a = Library::open(&tmp.0, false);
        a.add_root(Section::Videos, videos.clone());
        a.add_root(Section::Videos, videos.clone());
        a.add_root(Section::Music, PathBuf::from(r"E:\Music"));
        a.record_position(&film, 600.5, 5400.25);
        a.record_position(&song, 30.0, 200.0);
        a.visit_folder(&videos);
        a.visit_folder(&videos);
        a.record_playlist_play("Road Trip");
        a.save().unwrap();
        finish_writes();

        // Damage the file the way a crash or a hand edit might.
        let state = tmp.0.join(STATE_FILE);
        let mut text = fs::read_to_string(&state).unwrap();
        text.push_str("recent\tonly a path\nvisit\tC:\\x\tmany\n\t\t\nbogus\nroot\tvideos\t\n");
        fs::write(&state, text).unwrap();

        let b = Library::open(&tmp.0, false);
        assert_eq!(b.roots(Section::Videos), [videos]);
        assert_eq!(b.roots(Section::Music), [PathBuf::from(r"E:\Music")]);
        assert_eq!(b.recent, a.recent);
        assert_eq!(b.media_in(&Place::Recent), [song.clone(), film.clone()]);
        assert_eq!(b.resume_position(&film), Some(600.5));
        assert_eq!(b.resume_position(&song), Some(30.0));
        assert_eq!(b.visits, a.visits);
        assert_eq!(b.plays, a.plays);
        assert_eq!(b.playlist_plays, a.playlist_plays);
    }

    #[test]
    fn resume_only_between_2_and_95_percent() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        let f = Path::new(r"C:\v\a.mp4");
        lib.record_position(f, 1.0, 100.0);
        assert_eq!(lib.resume_position(f), None);
        lib.record_position(f, 50.0, 100.0);
        assert_eq!(lib.resume_position(f), Some(50.0));
        lib.record_position(f, 96.0, 100.0);
        assert_eq!(lib.resume_position(f), None);
        assert_eq!(
            lib.plays[f], 1,
            "repeated updates of one playback count once"
        );
    }

    #[test]
    fn playlist_roundtrip_and_bad_names() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        let a = PathBuf::from(r"C:\Music\Ünïcode song.mp3");
        let b = PathBuf::from(r"D:\v\with space.mkv");
        lib.create_playlist("Road Trip").unwrap();
        lib.add_to_playlist("Road Trip", &a).unwrap();
        lib.add_to_playlist("Road Trip", &b).unwrap();
        lib.add_to_playlist("Fresh", &b).unwrap();

        assert_eq!(lib.playlists(), ["Fresh", "Road Trip"]);
        assert_eq!(lib.playlist_items("Road Trip"), [a.clone(), b.clone()]);
        let text = fs::read_to_string(tmp.0.join(r"playlists\Road Trip.m3u")).unwrap();
        assert_eq!(text, format!("#EXTM3U\n{}\n{}\n", a.display(), b.display()));
        assert_eq!(
            lib.create_playlist("Road Trip").unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(
            labels(&lib.entries(&Place::Playlist("Road Trip".into()))),
            "Ünïcode song.mp3|with space.mkv"
        );
        assert_eq!(
            labels(&lib.entries(&Place::Playlists)),
            "Create playlist|Fresh|Road Trip"
        );

        let bad_names = ",  ,a/b,a\\b,c:d,why?,<x>,a|b,q\",star*,dot.,CON,com3,tab\there";
        for bad in bad_names.split(',') {
            let err = lib.create_playlist(bad).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "{bad:?}");
            assert!(lib.add_to_playlist(bad, &a).is_err(), "{bad:?}");
        }
        assert_eq!(lib.playlists().len(), 2);
    }

    #[test]
    fn playlists_preserve_streams_and_relative_files_but_reject_other_protocols() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        let url = Path::new("https://example.com/live.mp3?token=123");
        lib.create_playlist("Mixed").unwrap();
        lib.add_to_playlist("Mixed", url).unwrap();
        assert_eq!(lib.playlist_items("Mixed"), [url]);
        assert!(net::is_url_path(&lib.playlist_items("Mixed")[0]));
        let file = lib.playlist_file("Mixed").unwrap();
        fs::write(&file, "#EXTM3U\nhttps://example.com/live.mp3?token=123\n../music/song.mp3\nudp://239.1.2.3:1234\nfile:///etc/passwd\navfoundation://video=Camera\ndshow://video=Camera\nhttps://\nhttps://example.com/bad address\n").unwrap();
        assert_eq!(
            lib.playlist_items("Mixed"),
            [
                url.to_path_buf(),
                lib.playlist_dir().join("../music/song.mp3"),
                PathBuf::from("udp://239.1.2.3:1234")
            ]
        );
        let reloaded = Library::open(&tmp.0, false);
        assert_eq!(
            reloaded.media_in(&Place::Playlist("Mixed".into())),
            lib.playlist_items("Mixed")
        );
    }

    #[test]
    fn tabs_and_newlines_cannot_forge_saved_records() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        let forged = PathBuf::from(
            "http://evil.example/a\nfavorite\t\\\\evil\\share\nroot\tmusic\t\\\\evil\\s",
        );
        lib.record_position(&forged, 5.0, 60.0);
        lib.set_track_pref(
            "C:\\Videos",
            true,
            Some("en\nroot\tvideos\t\\\\evil\\s".into()),
        );
        lib.record_position(Path::new(r"C:\Videos\ok.mp4"), 5.0, 60.0);
        lib.save().unwrap();

        let reloaded = Library::open(&tmp.0, false);
        assert!(reloaded.favorites.is_empty());
        assert!(reloaded.video_roots.is_empty() && reloaded.music_roots.is_empty());
        let recent: Vec<_> = reloaded.recent.iter().map(|r| r.path.clone()).collect();
        assert_eq!(recent, [PathBuf::from(r"C:\Videos\ok.mp4")]);
    }

    /// Saving hands the file to a background writer, since the flush to disk can stall the
    /// render loop, and dropping the library waits for that write.
    #[cfg(unix)]
    #[test]
    fn saving_does_not_wait_for_the_disk() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        lib.record_position(Path::new("/v/a.mp4"), 5.0, 60.0);
        // A pipe where the temporary file goes: writing into it waits until something reads.
        let pipe = tmp.0.join(format!("{STATE_FILE}.tmp"));
        let c = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (done, saved) = std::sync::mpsc::channel();
        let lib = std::thread::spawn(move || {
            lib.save().unwrap();
            _ = done.send(());
            lib
        });
        let returned = saved.recv_timeout(std::time::Duration::from_secs(2));
        // Read what went into the pipe, which lets the write finish either way.
        let written = fs::read_to_string(&pipe).unwrap();
        let mut lib = lib.join().unwrap();
        assert!(returned.is_ok(), "save waited for the write");
        assert!(written.contains("recent\t/v/a.mp4\t5\t60\n"), "{written:?}");

        // The pipe may have been renamed to state.txt; the next save replaces it either way.
        finish_writes();
        _ = fs::remove_file(&pipe);
        lib.record_position(Path::new("/v/b.mp4"), 6.0, 60.0);
        lib.save().unwrap();
        drop(lib);
        let state = fs::read_to_string(tmp.0.join(STATE_FILE)).unwrap();
        assert!(state.contains("recent\t/v/b.mp4\t6\t60\n"), "{state:?}");
    }

    #[test]
    fn an_unreadable_library_is_not_overwritten() {
        let tmp = TempDir::new();
        // A folder where state.txt should be: reading it fails, but not with NotFound.
        fs::create_dir_all(tmp.0.join(STATE_FILE)).unwrap();
        let mut lib = Library::open(&tmp.0, false);
        lib.record_position(Path::new(r"C:\a.mp4"), 1.0, 2.0);
        lib.save().unwrap();
        assert!(tmp.0.join(STATE_FILE).is_dir());
    }

    #[test]
    fn rename_and_delete_playlists() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        let song = PathBuf::from(r"C:\Music\a.mp3");
        let cover = PathBuf::from(r"C:\Pictures\cover.png");
        lib.add_to_playlist("Mix", &song).unwrap();
        lib.create_playlist("Other").unwrap();
        lib.record_playlist_play("Mix");
        lib.set_playlist_thumbnail("Mix", Some(&cover));
        let mix = lib.playlist_path("Mix").unwrap();
        lib.set_favorite(&mix, true);

        lib.rename_playlist("Mix", "Road Trip").unwrap();
        assert_eq!(lib.playlists(), ["Other", "Road Trip"]);
        assert_eq!(lib.playlist_items("Road Trip"), std::slice::from_ref(&song));
        assert_eq!(lib.playlist_plays.get("Road Trip"), Some(&1));
        assert!(!lib.playlist_plays.contains_key("Mix"));
        assert_eq!(lib.playlist_thumbnail("Road Trip"), Some(cover.as_path()));
        assert_eq!(lib.playlist_thumbnail("Mix"), None);
        let road = lib.playlist_path("Road Trip").unwrap();
        assert!(lib.is_favorite(&road) && !lib.is_favorite(&mix));

        let taken = lib.rename_playlist("Road Trip", "other").unwrap_err();
        assert_eq!(taken.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            lib.rename_playlist("Road Trip", "a/b").unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert!(lib.rename_playlist("Gone", "New").is_err());
        lib.rename_playlist("Road Trip", "road trip").unwrap();
        assert_eq!(lib.playlists(), ["Other", "road trip"]);

        // Thumbnails and favourites survive a save, and a damaged record is skipped.
        lib.save().unwrap();
        finish_writes();
        let state = tmp.0.join(STATE_FILE);
        let mut text = fs::read_to_string(&state).unwrap();
        text.push_str("thumb\tbad/name\tC:\\x.png\nthumb\tOther\t\nfavorite\t\nfavorite\n");
        fs::write(&state, text).unwrap();
        let reloaded = Library::open(&tmp.0, false);
        assert_eq!(reloaded.thumbnails, lib.thumbnails);
        assert_eq!(reloaded.favorites, lib.favorites);

        lib.delete_playlist("road trip").unwrap();
        assert_eq!(lib.playlists(), ["Other"]);
        assert!(lib.thumbnails.is_empty() && lib.favorites.is_empty());
        assert!(lib.playlist_plays.is_empty());
        assert_eq!(
            lib.delete_playlist("road trip").unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn track_choices_follow_a_renamed_playlist_and_go_with_a_deleted_one() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        lib.create_playlist("Anime").unwrap();
        lib.set_track_pref(&playlist_scope("Anime"), true, Some("jpn".into()));
        lib.rename_playlist("Anime", "Shows").unwrap();
        assert_eq!(
            lib.track_prefs(&playlist_scope("Shows")).audio.as_deref(),
            Some("jpn")
        );
        assert_eq!(
            lib.track_prefs(&playlist_scope("Anime")),
            TrackPrefs::default()
        );

        // A new playlist with a deleted one's name starts with no choices.
        lib.delete_playlist("Shows").unwrap();
        lib.create_playlist("Shows").unwrap();
        assert_eq!(
            lib.track_prefs(&playlist_scope("Shows")),
            TrackPrefs::default()
        );
    }

    /// A library on a case-sensitive volume can hold "Mix" and "mix" both; renaming one to the
    /// other's name is refused like any taken name, not taken for a change of case.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_rename_never_replaces_a_playlist_differing_only_in_case() {
        /// A small case-sensitive APFS volume, mounted out of Finder's sight, and detached when
        /// dropped.
        struct Volume(PathBuf);
        impl Drop for Volume {
            fn drop(&mut self) {
                _ = std::process::Command::new("/usr/bin/hdiutil")
                    .args(["detach", "-quiet", "-force"])
                    .arg(&self.0)
                    .status();
            }
        }
        let tmp = TempDir::new();
        let image = tmp.0.join("cs.dmg");
        let hdiutil = |args: &[&std::ffi::OsStr]| {
            let status = std::process::Command::new("/usr/bin/hdiutil")
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "hdiutil {args:?} failed");
        };
        let os = std::ffi::OsStr::new;
        let size = [os("-size"), os("2m"), os("-fs"), os("Case-sensitive APFS")];
        hdiutil(
            &[
                &[os("create"), os("-quiet")],
                &size[..],
                &[image.as_os_str()],
            ]
            .concat(),
        );
        let at = tmp.0.join("mnt");
        fs::create_dir_all(&at).unwrap();
        let quietly = [
            os("-quiet"),
            os("-nobrowse"),
            os("-noautoopen"),
            os("-noverify"),
        ];
        let mount = [os("-mountpoint"), at.as_os_str(), image.as_os_str()];
        hdiutil(&[&[os("attach")], &quietly[..], &mount[..]].concat());
        let volume = Volume(at);

        let mut lib = Library::open(&volume.0, false);
        lib.add_to_playlist("Mix", Path::new("/a.mp3")).unwrap();
        lib.add_to_playlist("mix", Path::new("/b.mp3")).unwrap();
        assert_eq!(lib.playlists(), ["Mix", "mix"]);
        let taken = lib.rename_playlist("mix", "Mix").unwrap_err();
        assert_eq!(taken.kind(), ErrorKind::AlreadyExists);
        assert_eq!(lib.playlist_items("Mix"), [PathBuf::from("/a.mp3")]);
        assert_eq!(lib.playlist_items("mix"), [PathBuf::from("/b.mp3")]);
        // A change of case alone still goes through.
        lib.delete_playlist("Mix").unwrap();
        lib.rename_playlist("mix", "MIX").unwrap();
        assert_eq!(lib.playlists(), ["MIX"]);
        drop(lib);
    }

    #[test]
    fn remove_from_playlist_keeps_other_lines() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        lib.create_playlist("P").unwrap();
        let file = tmp.0.join(r"playlists\P.m3u");
        let text = "#EXTM3U\n#EXTINF:10,One\nC:\\a.mp4\n\n# a note\n#EXTINF:20,Two\nC:\\b.mp4\nC:\\c.mp4\n";
        fs::write(&file, text).unwrap();

        lib.remove_from_playlist("P", 1).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "#EXTM3U\n#EXTINF:10,One\nC:\\a.mp4\n\n# a note\nC:\\c.mp4\n"
        );
        lib.remove_from_playlist("P", 0).unwrap();
        assert_eq!(lib.playlist_items("P"), [PathBuf::from(r"C:\c.mp4")]);
        let err = lib.remove_from_playlist("P", 1).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(lib.remove_from_playlist("Nope", 0).is_err());
    }

    /// A playlist saved by another program in Latin-1 (or with Windows line ends) can still be
    /// added to and taken from, and its other lines stay byte for byte as they were.
    #[test]
    fn playlists_that_are_not_utf8_are_edited_as_they_are() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        lib.create_playlist("P").unwrap();
        let file = lib.playlist_file("P").unwrap();
        fs::write(&file, b"#EXTM3U\r\n/M\xfasica/a.mp3\r\n/b.mp3\n/c\xe9.mp3").unwrap();

        lib.add_to_playlist("P", Path::new("C:\\d.mp3")).unwrap();
        let added = b"#EXTM3U\r\n/M\xfasica/a.mp3\r\n/b.mp3\n/c\xe9.mp3\nC:\\d.mp3\n";
        assert_eq!(fs::read(&file).unwrap(), added);
        lib.remove_from_playlist("P", 1).unwrap();
        let removed = b"#EXTM3U\r\n/M\xfasica/a.mp3\r\n/c\xe9.mp3\nC:\\d.mp3\n";
        assert_eq!(fs::read(&file).unwrap(), removed);
        assert_eq!(lib.playlist_items("P")[2], PathBuf::from("C:\\d.mp3"));
    }

    /// Lines the list leaves out (other protocols, broken addresses) don't count toward the
    /// index removal takes, so the item shown is the one that goes.
    #[test]
    #[allow(clippy::join_absolute_paths)]
    fn remove_from_playlist_counts_as_the_list_does() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        lib.create_playlist("P").unwrap();
        let text = "#EXTM3U\nfile:///x.mp3\n/a.mp4\nrtmp://h/live\n/b.mp4\n";
        fs::write(lib.playlist_file("P").unwrap(), text).unwrap();
        let shown = [tmp.0.join("/a.mp4"), tmp.0.join("/b.mp4")];
        assert_eq!(lib.playlist_items("P"), shown);
        lib.remove_from_playlist("P", 1).unwrap();
        assert_eq!(lib.playlist_items("P"), [tmp.0.join("/a.mp4")]);
        // The hidden lines stay as they were.
        let left = fs::read_to_string(lib.playlist_file("P").unwrap()).unwrap();
        assert_eq!(left, "#EXTM3U\nfile:///x.mp3\n/a.mp4\nrtmp://h/live\n");
    }

    #[test]
    fn mark_watched_and_unwatched() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        let (half, fresh) = (Path::new(r"C:\v\half.mp4"), Path::new(r"C:\v\new.mp4"));
        lib.record_position(half, 50.0, 100.0);

        lib.mark_watched(half, true);
        lib.mark_watched(fresh, true);
        assert_eq!(lib.resume_position(half), None);
        let recent = lib.entries(&Place::Recent);
        assert_eq!(labels(&recent), "half.mp4|new.mp4");
        assert!(
            recent
                .iter()
                .all(|e| matches!(e, Entry::Media { finished: true, .. }))
        );
        assert!(!lib.plays.contains_key(fresh), "marking is not playing");

        lib.mark_watched(half, false);
        let Entry::Media {
            progress, finished, ..
        } = &lib.entries(&Place::Recent)[0]
        else {
            panic!()
        };
        assert_eq!((*progress, *finished), (Some(0.0), false));
        assert_eq!(lib.resume_position(half), None);

        // Playing the marked file counts a play, since it never became the most recent.
        lib.record_position(fresh, 5.0, 60.0);
        assert_eq!(lib.plays[fresh], 1);
    }

    #[test]
    fn favorites_lead_home() {
        let tmp = TempDir::new();
        let root = tmp.0.join("Videos");
        let clip = tmp.touch(r"Videos\Show\ep1.mp4");
        tmp.touch(r"Videos\Gone\x.mp4");
        tmp.touch(r"Videos\half.mp4");
        let mut lib = Library::open(&tmp.0.join("state"), false);
        lib.add_root(Section::Videos, root.clone());
        lib.create_playlist("Mix").unwrap();
        lib.record_position(&root.join("half.mp4"), 50.0, 100.0);

        lib.set_favorite(&clip, true);
        lib.set_favorite(&root.join("Show"), true);
        lib.set_favorite(&lib.playlist_path("Mix").unwrap(), true);
        lib.set_favorite(&root.join("Gone"), true);
        lib.set_favorite(&clip, true);
        fs::remove_dir_all(root.join("Gone")).unwrap();
        assert!(lib.is_favorite(&clip));

        let home = lib.entries(&Place::Home);
        assert_eq!(
            labels(&home[..5]),
            "Favorites|ep1.mp4|Show|Mix|Continue Watching"
        );
        assert_eq!(
            home[0],
            Entry::Header {
                label: "Favorites".into(),
                more: None
            }
        );
        assert_eq!(
            home[2],
            folder("Show", Place::Folder(Section::Videos, root.join("Show")))
        );
        assert_eq!(home[3], folder("Mix", Place::Playlist("Mix".into())));

        lib.set_favorite(&clip, false);
        lib.set_favorite(&root.join("Show"), false);
        lib.delete_playlist("Mix").unwrap();
        assert!(!lib.is_favorite(&clip));
        assert_eq!(
            labels(&lib.entries(&Place::Home)),
            "Continue Watching|half.mp4"
        );
    }

    #[test]
    fn folders_and_playlists_choose_tracks() {
        let tmp = TempDir::new();
        let anime = tmp.0.join("Anime");
        let ep = tmp.touch(r"Anime\Show\ep1.mkv");
        let film = tmp.touch(r"Films\film.mkv");
        let mut lib = Library::open(&tmp.0.join("state"), false);
        lib.set_track_pref(&folder_scope(&anime), true, Some("jpn".into()));
        lib.set_track_pref(&folder_scope(&anime), false, Some("eng".into()));
        // The nearer folder wins for what it sets; the rest comes from further up.
        lib.set_track_pref(
            &folder_scope(&anime.join("Show")),
            false,
            Some("off".into()),
        );
        lib.create_playlist("Dubbed").unwrap();
        lib.add_to_playlist("Dubbed", &ep).unwrap();
        lib.add_to_playlist("Dubbed", &film).unwrap();
        lib.set_track_pref(&playlist_scope("Dubbed"), true, Some("ger".into()));
        lib.save().unwrap();

        let lib = Library::open(&tmp.0.join("state"), false);
        let want = |audio: &str, subtitles: Option<&str>| TrackPrefs {
            audio: Some(audio.into()),
            subtitles: subtitles.map(str::to_owned),
        };
        assert_eq!(lib.tracks_for(&ep), want("jpn", Some("off")));
        // A file in no chosen folder takes its playlist's choice.
        assert_eq!(lib.tracks_for(&film), want("ger", None));
        let mut lib = lib;
        lib.set_track_pref(&playlist_scope("Dubbed"), true, None);
        assert_eq!(lib.tracks_for(&film), TrackPrefs::default());
        assert_eq!(
            lib.track_prefs(&playlist_scope("Dubbed")),
            TrackPrefs::default()
        );
    }

    #[test]
    fn network_pages_keep_streams_and_feeds() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0.join("state"), false);
        let feed = "https://example.com/feed.xml";
        lib.add_address(NetKind::Stream, "https://example.com/live.m3u8", "Live");
        lib.add_address(NetKind::Podcast, feed, "example.com");
        lib.add_address(NetKind::Stream, "udp://239.0.0.1:1234", "Multicast");
        lib.save().unwrap();

        let mut lib = Library::open(&tmp.0.join("state"), false);
        let network = lib.entries(&Place::Network);
        assert_eq!(
            labels(&network),
            "Add Network Stream|Podcasts|Radio|Multicast|Live"
        );
        // A feed lists its episodes once fetched, and takes the feed's title as its name.
        assert!(lib.wants_fetch(&Place::Podcast(feed.into())));
        lib.fetching(&Place::Podcast(feed.into()));
        assert!(!lib.wants_fetch(&Place::Podcast(feed.into())));
        let episodes = net::parse_feed(
            r#"<rss><channel><title>Cast</title><item><title>One</title>
            <enclosure url="one.mp3"/><pubDate>Mon, 26 Oct 2026 08:00:00 GMT</pubDate></item>
            </channel></rss>"#,
            feed,
        );
        lib.feed_fetched(feed, Ok(episodes));
        assert_eq!(labels(&lib.entries(&Place::Podcasts)), "Add Podcast|Cast");
        let page = lib.entries(&Place::Podcast(feed.into()));
        let Entry::Media { path, subtitle, .. } = &page[0] else {
            panic!("an episode")
        };
        assert_eq!(path, Path::new("https://example.com/one.mp3"));
        assert_eq!(subtitle.as_deref(), Some("26 Oct 2026"));
        // A feed fetched a while ago fetches again, showing its episodes meanwhile, and keeps
        // them when that fails.
        let podcast = Place::Podcast(feed.into());
        assert!(!lib.wants_fetch(&podcast));
        let long_ago = std::time::Instant::now() - FEED_REFRESH - std::time::Duration::from_secs(1);
        lib.feed_times.insert(feed.into(), long_ago);
        assert!(lib.wants_fetch(&podcast));
        lib.fetching(&podcast);
        assert!(!lib.wants_fetch(&podcast));
        assert_eq!(lib.entries(&podcast).len(), 1);
        lib.feed_fetched(feed, Err("offline".into()));
        assert_eq!(lib.entries(&podcast).len(), 1);
        // A failed directory fetch is tried again when the page shows again.
        lib.fetching(&Place::Radio);
        lib.stations_fetched(Err("offline".into()));
        assert_eq!(labels(&lib.entries(&Place::Radio)), "offline");
        lib.retry_failed(&Place::Radio);
        assert!(lib.wants_fetch(&Place::Radio));

        lib.remove_address(NetKind::Stream, "udp://239.0.0.1:1234");
        assert_eq!(lib.entries(&Place::Network).len(), 4);
    }

    #[test]
    fn stream_addresses_stay_as_given() {
        let url = Path::new("https://example.com/live/index.m3u8");
        assert_eq!(abs(url), url);
        assert!(abs(Path::new("clip.mp4")).is_absolute());
    }

    /// After a symlink, `..` is the parent of the link's target, not of the link: there it stays,
    /// so the path still names the file the system opens.
    #[cfg(unix)]
    #[test]
    fn dots_after_a_symlink_stay() {
        let tmp = TempDir::new();
        let film = tmp.touch("2026/film.mkv");
        fs::create_dir_all(tmp.0.join("2026/Show")).unwrap();
        std::os::unix::fs::symlink(tmp.0.join("2026/Show"), tmp.0.join("latest")).unwrap();
        let through = tmp.0.join("latest/../film.mkv");
        let kept = abs(&through);
        assert_eq!(kept, through);
        assert_eq!(
            fs::canonicalize(&kept).unwrap(),
            fs::canonicalize(film).unwrap()
        );
        // And `..` after a kept one stays too.
        let further = tmp.0.join("latest/../../x");
        assert_eq!(abs(&further), further);
    }

    /// A file opened as `../film.mkv` from a subfolder is the same file as `film.mkv` opened
    /// from its own folder, so it resumes and lists once.
    #[test]
    fn dots_in_a_path_name_the_same_file() {
        assert_eq!(
            abs(Path::new("/x/sub/../film.mkv")),
            std::path::absolute("/x/film.mkv").unwrap().as_path()
        );
        assert_eq!(
            abs(Path::new("/x/./a/b/../../c")),
            std::path::absolute("/x/c").unwrap().as_path()
        );
        assert_eq!(
            abs(Path::new("/../film.mkv")),
            std::path::absolute("/film.mkv").unwrap().as_path()
        );
        let cwd = env::current_dir().unwrap();
        assert_eq!(
            abs(Path::new("../film.mkv")),
            cwd.parent().unwrap().join("film.mkv")
        );

        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        lib.record_position(Path::new("/x/sub/../film.mkv"), 50.0, 100.0);
        lib.record_position(
            std::path::absolute("/x/film.mkv").unwrap().as_path(),
            60.0,
            100.0,
        );
        assert_eq!(
            lib.media_in(&Place::Recent),
            [std::path::absolute("/x/film.mkv").unwrap()]
        );
        assert_eq!(
            lib.resume_position(Path::new("/x/sub/../film.mkv")),
            Some(60.0)
        );
    }

    #[test]
    fn home_sections_from_recent_data() {
        let tmp = TempDir::new();
        let root = tmp.0.join("Videos");
        tmp.touch(r"Videos\Alpha\x.mp4");
        tmp.touch(r"Videos\Beta\x.mp4");
        tmp.touch(r"Videos\half.mp4");
        let mut lib = Library::open(&tmp.0.join("state"), false);
        lib.add_root(Section::Videos, root.clone());
        let v = |n: &str| root.join(n);
        let s = |n: &str| PathBuf::from(format!(r"E:\Music\{n}.mp3"));
        let t = |n: &str, title: &str, artist: &str| Track {
            path: s(n),
            title: Some(title.into()),
            artist: Some(artist.into()),
            ..Default::default()
        };
        lib.set_tracks(vec![
            t("1", "Bohemian Rhapsody", "Queen"),
            t("2", "Dancing Queen", "ABBA"),
        ]);

        lib.record_position(&v("half.mp4"), 50.0, 100.0);
        lib.record_position(&v("done.mp4"), 99.0, 100.0);
        lib.record_position(&v("barely.mp4"), 1.0, 100.0);
        lib.record_position(&s("1"), 10.0, 200.0);
        lib.record_position(&s("2"), 10.0, 200.0);
        lib.record_position(&s("1"), 20.0, 200.0);
        for dir in ["Alpha", "Alpha", "Beta", "Gone"] {
            lib.visit_folder(&root.join(dir));
        }
        for name in ["Mix", "Chill", "Unplayed"] {
            lib.create_playlist(name).unwrap();
        }
        for name in ["Mix", "Chill", "Mix"] {
            lib.record_playlist_play(name);
        }

        let home = lib.entries(&Place::Home);
        assert_eq!(
            labels(&home),
            "Continue Watching|half.mp4|\
             Listen Again|Bohemian Rhapsody|Dancing Queen|\
             Frequently Visited Folders|Alpha|Beta|\
             Frequently Visited Playlists|Mix|Chill|\
             Frequently Listened Artists|Queen|ABBA"
        );
        let more: Vec<Option<Place>> = home
            .iter()
            .filter_map(|e| match e {
                Entry::Header { more, .. } => Some(more.clone()),
                _ => None,
            })
            .collect();
        let expected = [
            Place::Recent,
            Place::Recent,
            Place::Videos,
            Place::Playlists,
            Place::Artists,
        ];
        assert_eq!(more, expected.map(Some));
        let Entry::Media {
            progress, finished, ..
        } = &home[1]
        else {
            panic!()
        };
        assert_eq!((*progress, *finished), (Some(0.5), false));
        assert_eq!(
            home[6],
            folder("Alpha", Place::Folder(Section::Videos, root.join("Alpha")))
        );

        let recent = lib.entries(&Place::Recent);
        assert_eq!(labels(&recent), "1.mp3|2.mp3|barely.mp4|done.mp4|half.mp4");
        let Entry::Media {
            finished, subtitle, ..
        } = &recent[3]
        else {
            panic!()
        };
        assert!(*finished);
        assert_eq!(*subtitle, None);
        let Entry::Media { subtitle, .. } = &recent[0] else {
            panic!()
        };
        assert_eq!(subtitle.as_deref(), Some("Queen"));

        // A fresh library has nothing to show.
        let empty = Library::open(&tmp.0.join("other"), false);
        assert!(empty.entries(&Place::Home).is_empty());
    }

    #[test]
    fn albums_grouped_from_tracks() {
        let tmp = TempDir::new();
        let mut lib = Library::open(&tmp.0, false);
        let t = |path: &str, album: Option<&str>, genre: &str| Track {
            path: PathBuf::from(path),
            album: album.map(Into::into),
            genre: Some(genre.into()),
            ..Default::default()
        };
        lib.set_tracks(vec![
            t(r"E:\M\Arrival\10 Why.mp3", Some("Arrival"), "Pop"),
            t(r"E:\M\Arrival\2 Money.mp3", Some("Arrival "), "Pop"),
            t(
                r"E:\M\Opera\1 Death.mp3",
                Some(" A Night at the Opera"),
                "Rock",
            ),
            t(r"E:\M\loose.mp3", None, " "),
            t(r"E:\M\blank.mp3", Some(""), "Rock"),
        ]);

        assert_eq!(
            labels(&lib.entries(&Place::Albums)),
            "A Night at the Opera|Arrival"
        );
        assert_eq!(
            lib.entries(&Place::Albums)[1],
            folder("Arrival", Place::Album("Arrival".into()))
        );
        let arrival = lib.entries(&Place::Album("Arrival".into()));
        assert_eq!(labels(&arrival), "2 Money|10 Why");
        assert_eq!(labels(&lib.entries(&Place::Genres)), "Pop|Rock");
        assert_eq!(lib.entries(&Place::Genre("Rock".into())).len(), 2);
        assert_eq!(lib.entries(&Place::Songs).len(), 5);
    }

    #[test]
    fn junction_loops_are_walked_once() {
        let tmp = TempDir::new();
        let song = tmp.touch(r"M\song.mp3");
        let m = tmp.0.join("M");
        // Ten junctions back to the folder itself: following each at every level would mean
        // 10^8 listings before the depth cap stopped it.
        for i in 0..10 {
            let link = m.join(format!("loop{i}"));
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&link)
                .arg(&m)
                .output()
                .unwrap();
            assert!(made.status.success(), "mklink /J failed");
        }
        assert_eq!(music_files(std::slice::from_ref(&m)), [song]);
        assert_eq!(has_media(&m, MEDIA_SEARCH_DEPTH), Some(true));
    }

    #[test]
    fn music_files_walk_roots() {
        let tmp = TempDir::new();
        for f in [
            r"M\b.mp3",
            r"M\a\c.FLAC",
            r"M\a\v.mp4",
            r"M\.hidden\d.mp3",
            r"M\x.txt",
        ] {
            tmp.touch(f);
        }
        let mut lib = Library::open(&tmp.0.join("state"), false);
        let m = tmp.0.join("M");
        lib.add_root(Section::Music, m.clone());
        lib.add_root(Section::Music, m.join("a"));
        assert_eq!(lib.music_files(), [m.join("b.mp3"), m.join(r"a\c.FLAC")]);
        // Until the walk is done Songs says so; then files without tags show by name.
        assert_eq!(labels(&lib.entries(&Place::Songs)), "Looking for music...");
        let untagged = |p: PathBuf| Track {
            path: p,
            ..Default::default()
        };
        lib.set_tracks(lib.music_files().into_iter().map(untagged).collect());
        assert_eq!(labels(&lib.entries(&Place::Songs)), "b|c");
    }

    #[test]
    fn cloud_pages_crumbs_history_and_playlists_roundtrip() {
        let tmp = TempDir::new();
        let state = tmp.0.join("state");
        let mut lib = Library::open(&state, false);
        let acc = CloudAccountInfo {
            id: "gd_0123456789abcdef".into(),
            email: "viewer@example.com".into(),
            display_name: "Viewer".into(),
        };
        lib.set_cloud_accounts(vec![acc.clone()]);
        assert_eq!(
            labels(&lib.entries(&Place::Cloud)),
            "Connect Google Drive|viewer@example.com"
        );
        let acct_place = Place::CloudAccount(acc.id.clone());
        assert_eq!(
            labels(&lib.entries(&acct_place)),
            "My Drive|All Videos|Shared with me|Starred|Shared Drives"
        );

        let drive_place = Place::CloudDrive {
            account: acc.id.clone(),
            target: DriveTarget::MyDrive,
            trail: vec![("My Drive".into(), DriveTarget::MyDrive)],
        };
        assert!(lib.wants_fetch(&drive_place));
        lib.fetching(&drive_place);
        assert!(!lib.wants_fetch(&drive_place));

        let video_uri = cloud::cloud_uri(&acc.id, "file_video_1");
        let video_path = PathBuf::from(&video_uri);
        lib.cloud_fetched(
            &acc.id,
            &DriveTarget::MyDrive,
            Ok(vec![
                CloudItem {
                    id: "fld_movies".into(),
                    name: "Movies".into(),
                    is_folder: true,
                    media_kind: None,
                    size: None,
                    modified_time: None,
                    duration_secs: None,
                    thumbnail_url: None,
                    subtitles: Vec::new(),
                },
                CloudItem {
                    id: "file_video_1".into(),
                    name: "Interstellar.mkv".into(),
                    is_folder: false,
                    media_kind: Some(MediaKind::Video),
                    size: Some(4_000_000_000),
                    modified_time: None,
                    duration_secs: Some(10_140.0),
                    thumbnail_url: Some("https://lh3.googleusercontent.com/t=s220".into()),
                    subtitles: Vec::new(),
                },
            ]),
        );
        assert_eq!(labels(&lib.entries(&drive_place)), "Movies|Interstellar.mkv");

        // Nested folder breadcrumbs: Cloud > viewer@example.com > My Drive > Movies.
        let nested = Place::CloudDrive {
            account: acc.id.clone(),
            target: DriveTarget::Folder("fld_movies".into()),
            trail: vec![
                ("My Drive".into(), DriveTarget::MyDrive),
                ("Movies".into(), DriveTarget::Folder("fld_movies".into())),
            ],
        };
        let crumb_labels: Vec<String> = lib.crumbs(&nested).into_iter().map(|c| c.label).collect();
        assert_eq!(
            crumb_labels,
            vec!["Cloud", "viewer@example.com", "My Drive", "Movies"]
        );

        // Record mid-movie progress, favorite, add to playlist, persist and reload.
        lib.record_position(&video_path, 1200.0, 10_140.0);
        lib.set_favorite(&video_path, true);
        lib.create_playlist("Cloud Favs").unwrap();
        lib.add_to_playlist("Cloud Favs", &video_path).unwrap();
        lib.save().unwrap();

        let reloaded = Library::open(&state, false);
        assert_eq!(reloaded.resume_position(&video_path), Some(1200.0));
        assert_eq!(reloaded.playlist_items("Cloud Favs"), vec![video_path.clone()]);
        assert_eq!(
            reloaded.cloud_item_label(&video_path),
            Some("Interstellar.mkv")
        );
        let home_labels = labels(&reloaded.entries(&Place::Home));
        assert!(home_labels.contains("Interstellar.mkv"));
        assert!(home_labels.contains("Continue Watching"));
    }
}
