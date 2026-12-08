//! wushang: a small video player built in the shape of VLC's pipeline, with the interface from
//! Juxtopposed's VLC redesign.
//!
//! demux thread -> video and audio decoder threads -> D3D11 renderer + Direct2D UI (this thread)
//!                                                 -> WASAPI callback (drives the clock)
// A GUI program: started from Explorer it opens no console window. See `main` for the log.
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod ass;
mod assoc;
mod audio;
mod bookmarks;
mod captions;
mod capture;
mod cloud;
mod codepage;
mod convert;
mod disc;
mod dsp;
mod hdr;
mod library;
mod net;
mod nv12;
mod player;
mod prefs;
mod probe;
mod profiles;
mod queue;
mod record;
mod render;
mod session;
mod snapshot;
mod stream;
mod subs;
mod tags;
mod thumbs;
mod tonemap;
mod ui;
mod update;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use ffmpeg_next as ff;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, GetMonitorInfoW, GetStockObject, HBRUSH, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect, MonitorFromWindow, ScreenToClient,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetStartupInfoW, STARTF_USESHOWWINDOW, STARTUPINFOW, SetThreadPriority,
    THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, GetDpiForWindow,
    GetSystemMetricsForDpi, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{
    DragAcceptFiles, DragFinish, DragQueryFileW, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT,
    FOS_PICKFOLDERS, FileOpenDialog, FileSaveDialog, HDROP, IFileOpenDialog, IFileSaveDialog,
    SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use bookmarks::Bookmarks;
use captions::CaptionStyle;
use dsp::{EQ_PRESETS, StereoMode};
use library::{Entry, Library, MediaKind, Place, Section, Track};
use net::NetKind;
use player::{HwDevice, Shared, VideoFrame};
use prefs::Prefs;
use queue::{Queue, Repeat};
use render::{DeviceLock, Flip, Renderer, VideoAdjust, Zoom};
use session::{Session, TrackChoice, TrackKind};
use subs::Cues;
use ui::panels::{ASPECT, CROP};
use ui::{
    Action, Category, Dialog, DialogAction, Hit, Layout, MenuAction, Page, Panel, PanelAction,
    PanelData, PrefsAction, QueueAction, QueueData, QueueItem, Scene, TabInfo, TrackTab, Ui,
};

/// The window's event handler is a plain function, so it reaches shared state through statics:
/// here the playback state of the tab on screen, swapped as tabs switch.
static SHARED: Mutex<Option<Arc<Shared>>> = Mutex::new(None);
/// The length in seconds of the file on screen, as f64 bits, for seek clicks.
static DURATION: AtomicU64 = AtomicU64::new(0);
/// The window closed: the render loop ends.
static QUIT: AtomicBool = AtomicBool::new(false);
/// A file dropped on the window; the render loop opens it.
static OPEN: Mutex<Option<PathBuf>> = Mutex::new(None);
/// Files forwarded from another launch (Explorer double-click, Open With, or command line) while
/// running; the render loop plays each batch in a new tab.
static OPEN_PLAY: Mutex<Vec<Vec<PathBuf>>> = Mutex::new(Vec::new());
static RESIZED: AtomicBool = AtomicBool::new(false);
/// Screens changed (HDR mode, brightness, layout) or the window moved: check for HDR again.
static DISPLAY_CHANGED: AtomicBool = AtomicBool::new(false);
/// HWND style and placement saved while in borderless fullscreen.
static WINDOWED: Mutex<Option<(isize, WINDOWPLACEMENT)>> = Mutex::new(None);
/// The full window's placement, saved while it is the mini player.
static MINI: Mutex<Option<WINDOWPLACEMENT>> = Mutex::new(None);
/// Thumbnail size in pixels: the grid tile at 125% scaling, 16:9.
const THUMB_SIZE: (u32, u32) = (400, 225);
/// Pixels across the seek bar preview's still; it shows 200 DIPs wide, so this stays sharp up to
/// 200% scaling.
const SEEK_STILL_WIDTH: u32 = 400;
/// How often playback positions go into the library while playing.
const RECORD_EVERY: Duration = Duration::from_secs(5);
const SAVE_EVERY: Duration = Duration::from_secs(30);
/// Smallest window in DIPs.
const MIN_SIZE: (f32, f32) = (800.0, 450.0);

thread_local! {
    static PICKER_OWNER: std::cell::Cell<HWND> = const { std::cell::Cell::new(HWND(std::ptr::null_mut())) };
    /// Pointer state, shared by the window procedure and the render loop on the UI thread.
    static UI: RefCell<Ui> = RefCell::new(Ui::new());
    /// Clicks the render loop handles, because they need the library or open files.
    static PENDING: RefCell<Vec<Hit>> = const { RefCell::new(Vec::new()) };
    /// Changes from the tracks and settings popups, applied by the render loop.
    static PANEL_ACTIONS: RefCell<Vec<PanelAction>> = const { RefCell::new(Vec::new()) };
    /// Changes from the queue panel, applied by the render loop.
    static QUEUE_ACTIONS: RefCell<Vec<QueueAction>> = const { RefCell::new(Vec::new()) };
    /// Menus to open (what was clicked, and where) and menu choices, handled by the render
    /// loop because they need the library and the open file.
    static MENU_REQUESTS: RefCell<Vec<(Hit, f32, f32)>> = const { RefCell::new(Vec::new()) };
    static MENU_ACTIONS: RefCell<Vec<MenuAction>> = const { RefCell::new(Vec::new()) };
    /// Requests from the open dialog, applied by the render loop.
    static DIALOG_ACTIONS: RefCell<Vec<DialogAction>> = const { RefCell::new(Vec::new()) };
    /// Ctrl+I asked for the Properties dialog; the render loop knows which file.
    static WANT_PROPERTIES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The render loop saves the frame on screen, which only it holds.
    static WANT_SNAPSHOT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The settings in force. The window procedure reads the keys', wheel's and clicks'; the
    /// render loop applies the rest.
    static PREFS: RefCell<Prefs> = RefCell::new(Prefs::default());
    /// Requests from the Settings window, applied by the render loop.
    static PREFS_ACTIONS: RefCell<Vec<PrefsAction>> = const { RefCell::new(Vec::new()) };
    /// Requests from the first-run welcome, applied by the render loop.
    static ONBOARDING_ACTIONS: RefCell<Vec<ui::onboarding::OnboardingAction>> =
        const { RefCell::new(Vec::new()) };
    /// Into the mini player (None) or out of it to a page. The render loop does it, since
    /// moving the window sends messages to the window procedure, which borrows `UI`.
    static MINI_REQUEST: std::cell::Cell<Option<Option<Page>>> = const { std::cell::Cell::new(None) };
    /// Where the mini player last was: its left and bottom edges on screen, in pixels.
    static MINI_SPOT: std::cell::Cell<Option<(i32, i32)>> = const { std::cell::Cell::new(None) };
    /// The mini player's card in DIPs, as the user last sized it (the design's at first).
    static MINI_CARD: std::cell::Cell<(f32, f32)> = const { std::cell::Cell::new((ui::mini::W, ui::mini::H)) };
    /// Whether the mini player window is sized with its queue open.
    static MINI_QUEUE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the last press was on the title bar, for its double-click.
    static PRESSED_CAPTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn prefs() -> Prefs {
    PREFS.with_borrow(Clone::clone)
}

/// Sleep timer choices in minutes, by index into the panel's list; the last one is "End of file".
const SLEEP_MINUTES: [u64; 5] = [0, 15, 30, 45, 60];
const SLEEP_END_OF_FILE: usize = 5;
/// The zoom every video opens with, by index into `ui::panels::ZOOM`: Fill, so the picture
/// covers the window with no black bars.
const DEFAULT_ZOOM: usize = 1;

fn main() {
    // Take the current folder out of the DLL search, so a DLL planted beside a video the user
    // double-clicks (in Downloads, say) can't load into wushang. Ours sit beside the exe.
    unsafe { _ = windows::Win32::System::LibraryLoader::SetDllDirectoryW(w!("")) };
    use_parent_console();
    let result = run();
    update::finish();
    if let Err(e) = result {
        eprintln!("wushang: {e}");
        std::process::exit(1);
    }
}

/// A GUI program has no console. Started from a terminal, its log goes to that terminal; with
/// stderr already redirected (a pipe, a file) it stays where it was sent.
fn use_parent_console() {
    use windows::Win32::Foundation::GENERIC_WRITE;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        SetStdHandle,
    };
    unsafe {
        // windows-rs reports an unset handle as an error carrying a success code.
        let unset = GetStdHandle(STD_ERROR_HANDLE).map_or(true, |h| h.is_invalid());
        if !unset || AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            return;
        }
        // Attaching leaves the standard handles unset; point them at the console.
        let console = CreateFileW(
            w!("CONOUT$"),
            GENERIC_WRITE.0,
            FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        );
        if let Ok(console) = console {
            _ = SetStdHandle(STD_OUTPUT_HANDLE, console);
            _ = SetStdHandle(STD_ERROR_HANDLE, console);
        }
    }
}

/// What the render loop owns besides the window: the library, and the tabs with what they play.
struct App {
    /// The open tabs, in the title bar's order; never none. A tab with nothing open is the
    /// library with nothing playing.
    tabs: Vec<Tab>,
    /// The tab on screen, and the only one heard.
    active: usize,
    /// The GPU decoder device; Settings can turn its use off for the next file.
    hw: Option<HwDevice>,
    library: Library,
    library_changed: bool,
    /// An update downloading: what it saved, or why it failed.
    downloading: Option<mpsc::Receiver<Result<update::Saved, String>>>,
    /// Lengths of the queues' files, probed in the background.
    durations: HashMap<PathBuf, f64>,
    queue_prober: thumbs::Prober,
    bookmarks: Bookmarks,
    /// Settings' subtitle look; each tab has its own size.
    caption: CaptionStyle,
    test_tone: Vec<u8>,
    devices: Vec<String>,
    /// Index into the panel's sleep list, and when a timed one runs out.
    sleep: usize,
    sleep_at: Option<Instant>,
    show_statistics: bool,
    /// The file just opened wants fullscreen ("Start videos in fullscreen"); the render loop
    /// has the window.
    enter_fullscreen: bool,
    /// When the settings changed last without being saved; saved a moment later, so a dragged
    /// slider doesn't write the file at every step.
    prefs_changed: Option<Instant>,
    profiles: profiles::Profiles,
    /// The line over the video and when it appeared.
    notice: Option<(String, Instant)>,
    /// Lines for the notice from other threads, such as the snapshot writer.
    notices: (mpsc::Sender<String>, mpsc::Receiver<String>),
    /// Podcast feeds and the radio directory, fetched in the background.
    fetcher: net::Fetcher,
    /// Google Drive OAuth, folder listings, thumbnails, and sibling subtitles (lazy).
    cloud: cloud::CloudManager,
    /// The library page shown last, to notice when the Network pages are entered.
    shown_place: Option<Place>,
    /// Names for stream addresses played from a library page: a station or episode name.
    stream_titles: HashMap<PathBuf, String>,
    /// The capture menu's devices, found on a thread of their own.
    capture_devices: Arc<Mutex<Vec<capture::Device>>>,
    /// The conversion running, one at a time.
    converting: Option<convert::Job>,
    /// The playlist the next `play` comes from, which only playing from a playlist sets.
    next_playlist: Option<String>,
    /// Closed tabs' last recording and stream, until the notice has said how they ended.
    closed: Vec<(Option<record::Control>, Option<record::Control>)>,
}

/// One tab: a file playing, or nothing yet, with its own clock, sound output, queue and
/// picture settings. Tabs out of sight play on without sound.
struct Tab {
    shared: Arc<Shared>,
    audio: Arc<audio::Device>,
    /// The frame on screen. It holds a decoder surface, so it goes before its session.
    current: Option<VideoFrame>,
    session: Option<Session>,
    /// Files previous and next step through: the place the file was opened from, then what
    /// the queue panel changed.
    queue: Queue,
    /// The queue's files watched to the end, dimmed in the panel.
    watched: HashSet<PathBuf>,
    recorded: Instant,
    /// Flip, rotation, zoom, crop and colour, from the settings panel's Video tab.
    adjust: VideoAdjust,
    /// The panel's zoom, aspect and crop choices, kept as list indices.
    zoom: usize,
    aspect: usize,
    crop: usize,
    /// The embedded subtitle track's decoder thread and cues.
    embedded: Option<(thread::JoinHandle<()>, Arc<Cues>)>,
    /// The fonts the open file carries, for its styled subtitles alone.
    fonts: ass::Fonts,
    /// Subtitle files next to the open file, loaded when first chosen, and the one shown.
    external: Vec<(PathBuf, Option<Arc<Cues>>)>,
    external_selected: Option<usize>,
    /// Positive shows subtitles later.
    sub_delay: f64,
    /// Subtitle size, as a multiple of the design's.
    sub_size: f32,
    /// How fast the subtitles' clock runs (1 = as written), and how many times longer each line
    /// stays (0 = as written).
    sub_speed: f64,
    sub_duration: f64,
    /// Playing backwards: the position last stepped back to, and when.
    reverse: Option<(f64, Instant)>,
    /// What opens on a thread of its own, so the window never waits on it.
    opening: Option<Opening>,
    /// Where the last recording reports back; it outlives the session it recorded.
    record_control: Option<record::Control>,
    /// The HTTP server players connect to while streaming out, and where its errors come back.
    stream_server: Option<stream::Server>,
    stream_control: Option<record::Control>,
    /// The playlist the queue came from, for the bars' playlist name.
    playing_playlist: Option<String>,
    /// The seek bar being dragged; see `Tab::scrub`.
    scrub: Option<Scrub>,
}

/// The most tabs open at once.
const MAX_TABS: usize = 8;
/// `MenuAction::SelectTab`'s index for the last tab, however many there are (Command+9).
const LAST_TAB: usize = usize::MAX;

/// Whether another tab fits beside `count`, or the one on screen is `empty` and can be used.
fn has_room(count: usize, empty: bool) -> bool {
    empty || count < MAX_TABS
}

/// The tab on screen once tab `closed` of `count` goes, given the one on screen before: the
/// same tab, where it now sits; for the closed one itself, its right-hand neighbour, else
/// its left.
fn active_after_close(active: usize, closed: usize, count: usize) -> usize {
    if active > closed || (active == closed && closed + 1 == count) {
        active - 1
    } else {
        active
    }
}

/// The tab `delta` places from `active` among `count`, wrapping around at either end.
fn tab_step(active: usize, count: usize, delta: isize) -> usize {
    (active as isize + delta).rem_euclid(count as isize) as usize
}

/// A drag of the seek bar, which shows the video at the pointer as it moves, as YouTube does.
struct Scrub {
    /// Playing when the drag began, so it plays again when it ends.
    resume: bool,
    /// The last target sent, when, and the serial the seek before it had.
    sent: f64,
    at: Instant,
    serial: u64,
    /// Whether that seek was exact.
    exact: bool,
}

/// While dragging, a quick seek goes out once the last one's frame is on screen, or after this
/// long if it never comes.
const SCRUB_WAIT: Duration = Duration::from_millis(250);
/// A pointer that rests this long gets an exact seek, for the frame under it.
const SCRUB_REST: Duration = Duration::from_millis(150);

/// A file opening on a thread of its own: a stream, disc or device connecting, or the next file
/// of a tab out of sight, so the window never waits on it.
struct Opening {
    path: PathBuf,
    /// What the title bar calls the tab meanwhile.
    title: String,
    ready: mpsc::Receiver<Result<ff::format::context::Input, String>>,
    cancel: Arc<AtomicBool>,
    /// For a tab `in_new_tab` made for it, the tab on screen before, to show again if it fails.
    back: Option<Weak<Shared>>,
    /// Opened by moving on through the queue: how many more of its files to try if this one
    /// fails, passing it over. None for a file asked for, whose failure stops there.
    skips: Option<usize>,
}

/// What came of a file a tab was opening.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Opened {
    /// It plays, or the queue's next file opens in its place.
    Playing,
    /// It didn't open, and the tab is left empty.
    Failed,
    /// It didn't open, and nothing after it in the queue did: the queue's end.
    Ended,
    /// It didn't open in a tab made for it, which went.
    Gone,
}

impl App {
    /// The window's state, opening with tab `first`, with the library and the rest kept in
    /// `dir`.
    fn new(first: Tab, hw: Option<HwDevice>, settings: &Prefs, dir: &Path) -> App {
        let cloud = cloud::CloudManager::load(dir);
        let mut library = Library::load(dir);
        library.set_cloud_accounts(cloud.accounts());
        App {
            tabs: vec![first],
            active: 0,
            hw,
            library,
            library_changed: false,
            downloading: None,
            durations: HashMap::new(),
            queue_prober: thumbs::Prober::new(),
            bookmarks: Bookmarks::load(dir),
            caption: settings.caption(),
            test_tone: Vec::new(),
            devices: audio::output_devices(),
            sleep: 0,
            sleep_at: None,
            show_statistics: false,
            enter_fullscreen: false,
            prefs_changed: None,
            profiles: profiles::Profiles::load(dir),
            notice: None,
            notices: mpsc::channel(),
            fetcher: net::Fetcher::new(),
            cloud,
            shown_place: None,
            stream_titles: HashMap::new(),
            capture_devices: Arc::default(),
            converting: None,
            next_playlist: None,
            closed: Vec::new(),
        }
    }

    fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    /// What the tab on screen plays.
    fn session(&self) -> Option<&Session> {
        self.tab().session.as_ref()
    }

    /// Counts a play of playlist `name` and marks the next `play` as coming from it.
    fn mark_playlist(&mut self, name: &str) {
        self.library.record_playlist_play(name);
        self.next_playlist = Some(name.to_owned());
    }

    /// Plays `path` from where it was left, in the tab on screen, with `queue` for previous and
    /// next. Repeat and shuffle carry over from the last queue, as in VLC.
    fn play(&mut self, path: &Path, queue: Vec<PathBuf>) -> bool {
        let i = self.active;
        self.tabs[i].playing_playlist = self.next_playlist.take();
        let old = &self.tabs[i].queue;
        let (repeat, shuffle) = (old.repeat(), old.shuffle());
        let mut queue = Queue::new(queue, Some(path));
        queue.set_repeat(repeat);
        queue.set_shuffle(shuffle);
        self.tabs[i].queue = queue;
        self.queue_changed();
        self.open(i, path)
    }

    /// Opens `path` from where it was left in tab `i`, keeping its queue as it is. A stream
    /// address connects in the background and starts playing once it answers. So does every
    /// file in a tab out of sight, so a tab moving on to its next file never holds up the window.
    fn open(&mut self, i: usize, path: &Path) -> bool {
        self.stop(i);
        let p = prefs();
        let options = session::NetOptions {
            timeout: p.net_timeout,
            reconnect: p.net_reconnect,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let address = net::is_address(path);
        let seen = i == self.active;
        if seen && !address {
            let input = session::open_input(path, options, &cancel);
            return self.start(i, path, input.map(|input| (input, cancel)));
        }
        let (done, ready) = mpsc::channel();
        let (url, flag) = (path.to_owned(), cancel.clone());
        thread::spawn(move || _ = done.send(session::open_input(&url, options, &flag)));
        if seen {
            // Disc and capture addresses have "://" too, but no host.
            let host = net::is_url_path(path)
                .then(|| net::host_of(&path.to_string_lossy()))
                .flatten();
            let line = match host {
                Some(host) => format!("Connecting to {host}..."),
                None if cloud::is_cloud_path(path) => "Connecting to Google Drive...".to_owned(),
                None if disc::is_disc_path(path) => "Opening the disc...".to_owned(),
                None => "Opening the capture device...".to_owned(),
            };
            self.notice = Some((line, Instant::now()));
        }
        let title = match self.stream_titles.get(path) {
            Some(title) => title.clone(),
            None if !address => session::file_title(path),
            None if cloud::is_cloud_path(path) => self
                .library
                .cloud_item_label(path)
                .map(|n| session::file_title(Path::new(n)))
                .or_else(|| {
                    cloud::lookup_display_name(path).map(|n| session::file_title(Path::new(&n)))
                })
                .unwrap_or_else(|| "Google Drive Video".to_owned()),
            None if disc::is_disc_path(path) => disc::title(path),
            None if net::is_url_path(path) => net::url_name(&path.to_string_lossy()),
            None => "Capture".to_owned(),
        };
        self.tabs[i].opening = Some(Opening {
            path: path.to_owned(),
            title,
            ready,
            cancel,
            back: None,
            skips: None,
        });
        true
    }

    /// Starts playing what `open` opened at `path` in tab `i`.
    fn start(
        &mut self,
        i: usize,
        path: &Path,
        input: Result<(ff::format::context::Input, Arc<AtomicBool>), String>,
    ) -> bool {
        // A new file plays forwards.
        self.tabs[i].reverse = None;
        // A folder's or playlist's track choices go over Settings' for its files.
        let mut p = prefs();
        let tracks = self.library.tracks_for(path);
        if let Some(audio) = tracks.audio {
            p.audio_language = audio;
        }
        match tracks.subtitles.as_deref() {
            Some("off") => p.subtitles = false,
            Some(language) => {
                p.subtitles = true;
                p.sub_language = language.to_owned();
            }
            None => {}
        }
        let start = if p.resume == 0 {
            self.library.resume_position(path)
        } else {
            None
        };
        let choice = TrackChoice {
            audio_language: p.audio_language.clone(),
            sub_language: p.sub_language.clone(),
            subtitles: p.subtitles,
        };
        let hw = self.hw.as_ref().filter(|_| p.hw_decoding);
        let tab = &self.tabs[i];
        let opened = input.map_err(Into::into).and_then(|(input, cancel)| {
            Session::open_with(
                input,
                cancel,
                session::NetOptions {
                    timeout: p.net_timeout,
                    reconnect: p.net_reconnect,
                },
                path,
                start,
                &choice,
                &tab.shared,
                hw,
                &tab.audio,
            )
        });
        match opened {
            Ok(mut s) => {
                if let Some(title) = self.stream_titles.get(path) {
                    s.title = title.clone();
                }
                if s.duration > 0.0 {
                    self.durations.insert(path.to_owned(), s.duration);
                }
                // Only for the tab on screen: one out of sight moving on doesn't take the window.
                if i == self.active {
                    self.enter_fullscreen = p.start_fullscreen && s.video_size.is_some();
                }
                let tab = &mut self.tabs[i];
                tab.session = Some(s);
                // Each file starts at the default speed and aspect ratio, as in VLC.
                let effects = tab.audio.effects();
                effects.set_speed(p.speed);
                tab.shared.clock.set_speed(effects.speed());
                tab.aspect = ASPECT.iter().position(|a| *a == p.aspect).unwrap_or(0);
                tab.adjust.aspect = ratio(ASPECT.get(tab.aspect).copied());
                // Opening left it playing.
                if !p.autoplay {
                    tab.shared.toggle_pause();
                }
                tab.start_subtitles(&p);
                if cloud::is_cloud_path(path) {
                    self.cloud.request_subtitles_for(path);
                }
                self.record(i);
                self.refresh_watched(i);
                true
            }
            Err(e) => {
                eprintln!("wushang: {e}");
                if net::is_address(path) {
                    let host = net::is_url_path(path)
                        .then(|| net::host_of(&path.to_string_lossy()))
                        .flatten();
                    let line = match host {
                        Some(host) => format!("Can't play the stream from {host}"),
                        None if cloud::is_cloud_path(path) => {
                            "Can't play the video from Google Drive".to_owned()
                        }
                        None if disc::is_disc_path(path) => {
                            "Can't play the disc (an encrypted one needs AACS or CSS keys)"
                                .to_owned()
                        }
                        None => "Can't open the capture device".to_owned(),
                    };
                    self.notice = Some((line, Instant::now()));
                }
                false
            }
        }
    }

    /// Starts what tab `i` was opening once it has opened: None until then, else what came of it.
    /// A tab `in_new_tab` made whose stream failed goes again.
    fn finish_opening(&mut self, i: usize) -> Option<Opened> {
        let tab = &mut self.tabs[i];
        let input = tab.opening.as_ref()?.ready.try_recv().ok()?;
        let o = tab.opening.take()?;
        // The notice said it was connecting.
        if i == self.active {
            self.notice = None;
        }
        if self.start(i, &o.path, input.map(|input| (input, o.cancel))) {
            return Some(Opened::Playing);
        }
        if let Some(back) = o.back {
            self.drop_new_tab(i, &back);
            return Some(Opened::Gone);
        }
        Some(match o.skips {
            None => Opened::Failed,
            Some(tries) => {
                let next = self.tabs[i].queue.next();
                if self.open_from_queue(i, next, tries) {
                    Opened::Playing
                } else {
                    self.stop(i);
                    Opened::Ended
                }
            }
        })
    }

    /// Closes tab `i`, which `in_new_tab` made for a file that never opened, as long as `back`,
    /// the tab on screen before it, is still open; that one shows again if `i` was on screen.
    fn drop_new_tab(&mut self, i: usize, back: &Weak<Shared>) {
        let Some(back) =
            (self.tabs.iter()).position(|t| Weak::ptr_eq(back, &Arc::downgrade(&t.shared)))
        else {
            return;
        };
        let shown = if i == self.active { back } else { self.active };
        self.tabs.remove(i);
        self.active = if shown > i { shown - 1 } else { shown };
        self.sync_active();
    }

    /// A file dropped on the window: a subtitle file joins the file open, on a playlist's page
    /// (`playlist`) a file joins the playlist, and anything else plays. Returns whether it
    /// plays.
    fn open_dropped(&mut self, path: PathBuf, playlist: Option<String>) -> bool {
        if subs::is_subtitle_file(&path) && !self.tab().is_empty() {
            self.tab_mut().show_subtitle_file(path);
            return false;
        }
        if let Some(name) = playlist {
            match self.library.add_to_playlist(&name, &path) {
                Ok(()) => UI.with_borrow_mut(|ui| ui.browse.stale = true),
                Err(e) => eprintln!("library: cannot add to {name}: {e}"),
            }
            return false;
        }
        self.play_file(&path)
    }

    /// Plays a file opened from outside the library, queued with the rest of its folder.
    fn play_file(&mut self, path: &Path) -> bool {
        if net::is_address(path) {
            return self.play(path, vec![path.to_owned()]);
        }
        // A DVD or Blu-ray folder, or a Blu-ray image, opened or dropped like a file.
        if (path.is_dir()
            || path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("iso")))
            && let Some(address) = disc::address(path)
        {
            return self.play(&address, vec![address.clone()]);
        }
        let queue = path.parent().map_or_else(Vec::new, |dir| {
            self.library
                .media_in(&Place::Folder(section_of(path), dir.to_owned()))
        });
        self.play(path, queue)
    }

    /// Starts recording the open file (into Videos\wushang unless Settings says otherwise), or
    /// stops; the notice says where it went.
    fn toggle_record(&mut self) {
        // A notice about the last recording would otherwise be lost under the new one's.
        self.take_recordings();
        let Some(session) = self.session() else {
            return;
        };
        if session.recording() {
            session.set_recording(None);
            return;
        }
        let (dir, ext) = PREFS.with_borrow(|p| {
            let key = prefs::RECORD_DIR.get(p.record_dir).map_or("", |c| c.0);
            let own = &windows::Win32::UI::Shell::FOLDERID_Videos;
            let ext = prefs::RECORD_FORMAT
                .get(p.record_format)
                .map_or("mkv", |c| c.0);
            (snapshot::output_dir(key, own, &session.path), ext)
        });
        let dir = match dir.map_err(|e| e.message()) {
            Ok(dir) => dir,
            Err(e) => {
                self.notice = Some((format!("Can't record ({e})"), Instant::now()));
                return;
            }
        };
        let stem = snapshot::stem(&session.path, &session.title);
        let seconds = session.place();
        let path = snapshot::free_path(&dir, &snapshot::file_name(&stem, seconds), ext);
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        session.set_recording(Some(path));
        let control = session.record_control();
        self.tab_mut().record_control = Some(control);
        self.notice = Some((format!("Recording to {name}"), Instant::now()));
    }

    /// Converts `path` into Videos\wushang (MP4) or Music\wushang (MP3) in the background.
    fn convert(&mut self, path: &Path, target: convert::Target) {
        if let Some(job) = &self.converting {
            let name = job.output.file_name().unwrap_or_default().to_string_lossy();
            self.notice = Some((format!("Still converting {name}"), Instant::now()));
            return;
        }
        let folder = match target {
            convert::Target::Mp4 => &windows::Win32::UI::Shell::FOLDERID_Videos,
            convert::Target::Mp3 => &windows::Win32::UI::Shell::FOLDERID_Music,
        };
        let dir = snapshot::known_folder(folder)
            .map(|d| d.join("wushang"))
            .map_err(|e| e.message())
            .and_then(|dir| {
                std::fs::create_dir_all(&dir)
                    .map(|()| dir)
                    .map_err(|e| e.to_string())
            });
        match dir {
            Ok(dir) => {
                let stem = snapshot::stem(path, "");
                let output = snapshot::free_path(&dir, &stem, target.extension());
                self.converting = Some(convert::Job::start(path, target, output));
            }
            Err(e) => self.notice = Some((format!("Can't convert ({e})"), Instant::now())),
        }
    }

    /// Keeps the notice on the running conversion's progress, and says how it ended.
    fn watch_conversion(&mut self) {
        let Some(job) = &self.converting else { return };
        let name = job
            .output
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let line = match job.finished() {
            None => format!("Converting to {name}: {:.0}%", job.progress() * 100.0),
            Some(result) => {
                self.converting = None;
                match result {
                    Ok(path) => format!("Converted to {}", path.display()),
                    Err(e) if e == "cancelled" => "Conversion stopped".to_owned(),
                    Err(e) => format!("Can't convert {name}: {e}"),
                }
            }
        };
        // While it runs, the notice stays up; the final line then lasts the usual while.
        if self.notice.as_ref().is_none_or(|(text, _)| *text != line) {
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        self.notice = Some((line, Instant::now()));
    }

    /// Shows how the last recordings ended, once their files are closed, in every tab and in
    /// those closed since.
    fn take_recordings(&mut self) {
        // A closed tab's recording and stream ended with it, so this is the last they say.
        let closed = std::mem::take(&mut self.closed);
        let closed = (closed.iter()).map(|(record, stream)| (record.as_ref(), stream.as_ref()));
        let open =
            (self.tabs.iter()).map(|t| (t.record_control.as_ref(), t.stream_control.as_ref()));
        let mut line = None;
        for (record, stream) in closed.chain(open) {
            if let Some(control) = record {
                for result in std::mem::take(&mut control.lock().unwrap().done) {
                    line = Some(match result {
                        Ok(path) => format!("Recording saved to {}", path.display()),
                        Err(e) => format!("Can't record: {e}"),
                    });
                }
            }
            if let Some(control) = stream {
                let done = std::mem::take(&mut control.lock().unwrap().done);
                if let Some(e) = done.into_iter().filter_map(Result::err).next_back() {
                    line = Some(format!("Can't stream: {e}"));
                }
            }
        }
        if let Some(line) = line {
            self.notice = Some((line, Instant::now()));
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        for tab in &mut self.tabs {
            // The stream ended with its media, or failed: let the players go.
            if tab.stream_server.is_some() && !tab.session.as_ref().is_some_and(Session::streaming)
            {
                tab.stream_server = None;
            }
        }
    }

    /// Starts streaming the open media to other devices over HTTP, or stops.
    fn toggle_stream(&mut self) {
        self.take_recordings();
        let Some(session) = self.session() else {
            return;
        };
        if session.streaming() {
            session.set_streaming(None);
            self.tab_mut().stream_server = None;
            self.notice = Some(("Streaming stopped".to_owned(), Instant::now()));
            return;
        }
        // Every network interface, so other devices reach it; Windows may ask to let it through.
        let port = PREFS.with_borrow(|p| p.stream_port);
        let server = match stream::Server::start(std::net::Ipv4Addr::UNSPECIFIED.into(), port) {
            Ok(server) => server,
            Err(e) => {
                self.notice = Some((format!("Can't stream ({e})"), Instant::now()));
                return;
            }
        };
        session.set_streaming(Some(server.broadcast.clone()));
        let control = session.stream_control();
        let line = format!(
            "Streaming at {}: open it in a player on another device",
            server.url()
        );
        self.notice = Some((line, Instant::now()));
        let tab = self.tab_mut();
        tab.stream_control = Some(control);
        tab.stream_server = Some(server);
    }

    /// Closes tab `i`'s file, keeping where it was.
    fn stop(&mut self, i: usize) {
        self.record(i);
        self.tabs[i].stop();
    }

    /// Pauses every tab, those out of sight too: the sleep timer ran out. A tab playing
    /// backwards stops stepping back, as reverse playback runs paused.
    fn pause_all(&mut self) {
        for tab in &mut self.tabs {
            tab.reverse = None;
            if !tab.shared.paused.load(Relaxed) {
                tab.shared.toggle_pause();
            }
        }
    }

    /// Keeps tab `i` playing out of sight, as the render loop plays the tab on screen: starts
    /// what it opens once it is open, takes its frames as they come due (keeping the newest, so
    /// it shows at once when switched to, and the decoder gets its surfaces back), starts its
    /// clock from video when it has no sound, and moves on at the end of a file. Returns whether
    /// it reached the end of its queue and stopped.
    fn play_unseen(&mut self, i: usize) -> bool {
        match self.finish_opening(i) {
            // A new tab whose stream failed may have gone.
            Some(Opened::Gone | Opened::Failed) => return false,
            Some(Opened::Ended) => return true,
            Some(Opened::Playing) | None => {}
        }
        let tab = &mut self.tabs[i];
        tab.step_reverse();
        let Some(session) = &tab.session else {
            return false;
        };
        let shared = &tab.shared;
        let serial = shared.serial.load(Relaxed);
        let paused = shared.paused.load(Relaxed);
        let fresh = tab.current.as_ref().is_none_or(|c| c.serial != serial);
        clock_from_video(shared, tab.current.as_ref());
        let clock = (paused, shared.clock.get());
        // Frames dropped out of sight aren't the statistics' to count.
        let mut dropped = 0;
        if let Some(f) = session
            .frames
            .with(|q| due_frame(q, serial, fresh, clock, &mut dropped))
        {
            tab.current = Some(f);
        }
        if paused || !session.finished() {
            return false;
        }
        // Continue Watching and Recent follow, as they do for the tab on screen.
        UI.with_borrow_mut(|ui| {
            ui.browse.stale = true;
            ui.dirty = true;
        });
        if self.advance(i) {
            return false;
        }
        self.stop(i);
        true
    }

    /// Keeps every tab out of sight playing (`play_unseen`). Returns whether one of them
    /// reached the end of its queue.
    fn play_out_of_sight(&mut self) -> bool {
        // Followed by identity, as a new tab whose stream failed goes meanwhile.
        let unseen: Vec<Arc<Shared>> = (self.tabs.iter().enumerate())
            .filter(|(i, _)| *i != self.active)
            .map(|(_, t)| t.shared.clone())
            .collect();
        let mut ended = false;
        for shared in unseen {
            if let Some(i) = (self.tabs.iter()).position(|t| Arc::ptr_eq(&t.shared, &shared)) {
                ended |= self.play_unseen(i);
            }
        }
        ended
    }

    /// Whether every tab has ended and Settings say to quit when playback does.
    fn quit_at_end(&self) -> bool {
        PREFS.with_borrow(|p| p.at_end == 1) && self.tabs.iter().all(Tab::is_empty)
    }

    /// Whether a tab besides the one on screen has something open or opening.
    fn others_open(&self) -> bool {
        (self.tabs.iter().enumerate()).any(|(i, t)| i != self.active && !t.is_empty())
    }

    /// Whether the player page has nothing to show: nothing open or opening in any tab, and no
    /// notice saying why. With other tabs open, it stays up with the empty one, so the tab strip
    /// leads back to them.
    fn nothing_to_show(&self) -> bool {
        self.tab().is_empty() && self.notice.is_none() && !self.others_open()
    }

    /// Whether the library page shows its mini card: for the file on screen, or with that tab
    /// empty, as the way back to the player page and the other tabs.
    fn has_card(&self) -> bool {
        self.session().is_some() || self.others_open()
    }

    /// Makes tab `i` the one on screen and heard, at its own volume and mute; the window's keys
    /// and seek bar act on it from now on.
    fn show_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        if i != self.active {
            // A drag of the seek bar ends with the tab it was on.
            self.tab_mut().scrub(None);
        }
        self.active = i;
        self.sync_active();
    }

    /// After the tab on screen changed: it is heard and the others silenced, and the window's
    /// keys, seek bar, title bar, popups and Settings follow it.
    fn sync_active(&mut self) {
        for (i, tab) in self.tabs.iter().enumerate() {
            tab.shared.silenced.store(i != self.active, Relaxed);
        }
        let shown = self.tab().shared.clone();
        let before = SHARED.lock().unwrap().replace(shown.clone());
        let changed = before.is_none_or(|b| !Arc::ptr_eq(&b, &shown));
        let duration = self.session().map_or(0.0, |s| s.duration);
        DURATION.store(duration.to_bits(), Relaxed);
        // Settings show this tab's sound, subtitle size and repeat from now on, so whatever is
        // changed there next starts from them.
        self.sync_prefs();
        UI.with_borrow_mut(|ui| {
            // A press or a drag of the seek bar belonged to the tab before.
            if changed {
                ui.end_pointer();
            }
            ui.relayout = true;
            ui.dirty = true;
        });
    }

    /// Closes tab `i`, keeping where its file was. When it was on screen, the tab to its right
    /// shows, else the one to its left. The last tab only stops, as Stop does.
    fn close_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        self.stop(i);
        if self.tabs.len() == 1 {
            return;
        }
        self.active = active_after_close(self.active, i, self.tabs.len());
        let tab = self.tabs.remove(i);
        // Its recording or stream says how it ended once the notice looks.
        self.closed.push((tab.record_control, tab.stream_control));
        self.sync_active();
    }

    /// Whether a tab can open; if not, the notice says to close one first. An empty tab on
    /// screen is room enough: what opens "in a new tab" goes into it.
    fn room_for_tab(&mut self) -> bool {
        let room = has_room(self.tabs.len(), self.tab().is_empty());
        if !room {
            let line = format!("Close a tab first: {MAX_TABS} is the most that can be open");
            self.notice = Some((line, Instant::now()));
        }
        room
    }

    /// Asks for files to play in a new tab.
    fn new_tab(&mut self) {
        if self.room_for_tab() {
            pick_media_files(Picked::NewTab);
        }
    }

    /// Does `play` (which plays in the tab on screen) in a new tab at the end, shown at once;
    /// an empty tab on screen is used as it is. When nothing opens, the new tab goes again and
    /// the one before shows, with the notice saying why.
    fn in_new_tab(&mut self, play: impl FnOnce(&mut App) -> bool) -> bool {
        if !self.room_for_tab() {
            return false;
        }
        let back = self.active;
        let added = !self.tab().is_empty();
        if added {
            let tab = Tab::new(&prefs());
            // From then on its volume is its own, as its mute and sound effects are.
            tab.shared.set_volume(self.tab().shared.volume());
            self.tabs.push(tab);
            self.show_tab(self.tabs.len() - 1);
        }
        let played = play(self);
        if added && !played {
            self.show_tab(back);
            self.tabs.pop();
        } else if added {
            // A stream connects for a while yet, and can still fail.
            let back = Arc::downgrade(&self.tabs[back].shared);
            if let Some(o) = self.tabs.last_mut().and_then(|t| t.opening.as_mut()) {
                o.back = Some(back);
            }
        }
        played
    }

    /// Plays files opened from Explorer or another launch while running in a new tab, so what
    /// plays already plays on: one file with the rest of its folder queued, several in their
    /// order.
    fn play_opened(&mut self, opened: Vec<PathBuf>) -> bool {
        let Some(first) = opened.first().cloned() else {
            return false;
        };
        self.in_new_tab(|app| {
            if opened.len() > 1 {
                app.play(&first, opened)
            } else {
                app.play_file(&first)
            }
        })
    }

    /// The subtitle look: Settings', at the size of the tab on screen.
    fn caption(&self) -> CaptionStyle {
        CaptionStyle {
            size_ratio: CaptionStyle::default().size_ratio * self.tab().sub_size,
            ..self.caption.clone()
        }
    }

    /// What the tracks and settings popups show.
    fn panel_data(&self) -> PanelData {
        let tab = self.tab();
        let s = tab.session.as_ref();
        let labels = |k| {
            s.map_or_else(Vec::new, |s| {
                s.tracks(k).iter().map(|t| t.label.clone()).collect()
            })
        };
        let effects = tab.audio.effects();
        let eq = effects.eq();
        let current = tab.audio.current_output();
        let p = prefs();
        PanelData {
            video_tracks: labels(TrackKind::Video),
            video_selected: tab.track_index(TrackKind::Video),
            audio_tracks: labels(TrackKind::Audio),
            audio_selected: tab.track_index(TrackKind::Audio),
            sub_tracks: labels(TrackKind::Subtitle),
            sub_selected: if tab.external_selected.is_some() {
                None
            } else {
                tab.track_index(TrackKind::Subtitle)
            },
            external_subs: tab
                .external
                .iter()
                .map(|(p, _)| {
                    p.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect(),
            external_selected: tab.external_selected,
            devices: self.devices.clone(),
            device_selected: current
                .and_then(|c| self.devices.iter().position(|d| *d == c))
                .unwrap_or(0),
            speed: effects.speed(),
            audio_delay: effects.delay(),
            sub_delay: tab.sub_delay,
            eq_presets: EQ_PRESETS.iter().map(|p| p.name.to_owned()).collect(),
            eq_preset: eq.enabled.then_some(eq.preset).flatten(),
            eq_custom: eq.enabled && eq.preset.is_none(),
            eq_bands: eq.bands,
            // The panel shows the preamp around 0; VLC's scale has unity at 12 dB.
            eq_preamp: eq.preamp - dsp::PREAMP_UNITY_DB,
            two_pass: eq.two_pass,
            recording: s.is_some_and(Session::recording),
            // The address to open, and how many players have it open.
            streaming: (tab.stream_server.as_ref())
                .filter(|_| s.is_some_and(Session::streaming))
                .map(|s| (s.url(), s.broadcast.players())),
            stereo: StereoMode::ALL
                .iter()
                .position(|m| *m == effects.stereo())
                .unwrap_or(0),
            flip: match tab.adjust.flip {
                Flip::None => 0,
                Flip::Horizontal => 1,
                Flip::Vertical => 2,
            },
            rotate: i32::from(tab.adjust.rotate),
            zoom: tab.zoom,
            aspect: tab.aspect,
            crop: tab.crop,
            brightness: tab.adjust.brightness,
            contrast: tab.adjust.contrast,
            hue: tab.adjust.hue,
            saturation: tab.adjust.saturation,
            sleep_timer: self.sleep,
            show_statistics: self.show_statistics,
            sub_size: tab.sub_size,
            video_sizes: s.map_or_else(Vec::new, |s| {
                s.tracks(TrackKind::Video).iter().map(|t| t.size).collect()
            }),
            reverse: tab.reverse.is_some(),
            visualizer: p.visualizer,
            sub_timeline: p.sub_timeline,
            sub_styles: p.sub_styles,
            hdr: p.hdr,
            sub_speed: tab.sub_speed as f32,
            sub_duration: tab.sub_duration as f32,
            sub_font: p.sub_font,
            sub_color: p.sub_color,
            outline_color: p.outline_color,
            profiles: self.profiles.names().to_vec(),
            profile: (self.profiles.names().iter())
                .position(|n| n == self.profiles.current())
                .unwrap_or(0),
        }
    }

    /// Applies one change from the popups.
    fn apply(&mut self, hwnd: HWND, action: PanelAction) {
        let effects = self.tab().audio.effects();
        match action {
            PanelAction::SelectTrack(tab, i) => self.tab_mut().select_track(tab, i),
            PanelAction::SelectExternal(i) => self.tab_mut().show_external(i),
            PanelAction::AddSubtitleFile => pick_subtitle_file(Picked::SubtitleFile),
            PanelAction::AddAudioFile => pick_audio_file(),
            PanelAction::SelectDevice(i) => {
                // The list starts with the system default, which also follows Windows' choice.
                let name = (i > 0).then(|| self.devices.get(i)).flatten();
                for tab in &self.tabs {
                    tab.audio.switch_to(name.map(String::as_str));
                }
                // The choice sticks, as Settings' "Output device".
                let device = name.cloned().unwrap_or_default();
                PREFS.with_borrow_mut(|p| p.device = device);
                self.prefs_changed = Some(Instant::now());
            }
            PanelAction::RefreshDevices => self.devices = audio::output_devices(),
            PanelAction::SetSpeed(v) => {
                effects.set_speed(v);
                self.tab().shared.clock.set_speed(effects.speed());
            }
            PanelAction::SetAudioDelay(v) => effects.set_delay(v),
            PanelAction::SetSubDelay(v) => self.tab_mut().sub_delay = v.clamp(-10.0, 10.0),
            PanelAction::SetEqPreset(i) => effects.set_eq(i),
            PanelAction::SetEqBand(band, db) => {
                let eq = effects.eq();
                let mut bands = eq.bands;
                bands[band] = db;
                effects.set_eq_bands(bands, eq.preamp);
            }
            PanelAction::SetPreamp(db) => {
                let bands = effects.eq().bands;
                effects.set_eq_bands(bands, db + dsp::PREAMP_UNITY_DB);
            }
            PanelAction::SetTwoPass(on) => effects.set_two_pass(on),
            PanelAction::SetStereo(i) => effects.set_stereo(StereoMode::ALL[i.min(4)]),
            PanelAction::SetFlip(f) => {
                self.tab_mut().adjust.flip = match f {
                    1 => Flip::Horizontal,
                    2 => Flip::Vertical,
                    _ => Flip::None,
                }
            }
            PanelAction::SetRotate(deg) => {
                self.tab_mut().adjust.rotate = deg.rem_euclid(360) as u16
            }
            PanelAction::SetZoom(i) => self.tab_mut().zoom = i,
            PanelAction::SetAspect(i) => {
                let tab = self.tab_mut();
                tab.aspect = i;
                tab.adjust.aspect = ratio(ASPECT.get(i).copied());
            }
            PanelAction::SetCrop(i) => {
                let tab = self.tab_mut();
                tab.crop = i;
                tab.adjust.crop = ratio(CROP.get(i).copied());
            }
            PanelAction::SetBrightness(v) => self.tab_mut().adjust.brightness = v,
            PanelAction::SetContrast(v) => self.tab_mut().adjust.contrast = v,
            PanelAction::SetHue(v) => self.tab_mut().adjust.hue = v,
            PanelAction::SetSaturation(v) => self.tab_mut().adjust.saturation = v,
            PanelAction::ResetVideo => {
                let tab = self.tab_mut();
                tab.adjust = VideoAdjust::default();
                (tab.zoom, tab.aspect, tab.crop) = (DEFAULT_ZOOM, 0, 0);
            }
            PanelAction::SetSleepTimer(i) => {
                self.sleep = i;
                self.sleep_at = SLEEP_MINUTES
                    .get(i)
                    .filter(|m| **m > 0)
                    .map(|m| Instant::now() + Duration::from_secs(m * 60));
            }
            PanelAction::SetShowStatistics(on) => self.show_statistics = on,
            PanelAction::SetSubSize(v) => self.tab_mut().sub_size = v.clamp(0.5, 2.0),
            PanelAction::SetReverse(on) => self.tab_mut().set_reverse(on),
            PanelAction::SetVisualizer(i) => self.change_prefs(hwnd, |p| p.visualizer = i),
            PanelAction::SetSubTimeline(on) => self.change_prefs(hwnd, |p| p.sub_timeline = on),
            PanelAction::SetHdr(on) => self.change_prefs(hwnd, |p| p.hdr = on),
            PanelAction::SetResolution(i) => {
                let i = i.or_else(|| ui::panels::best_video(&self.panel_data().video_sizes));
                if i.is_some() {
                    self.tab_mut().select_track(TrackTab::Video, i);
                }
            }
            PanelAction::SetStreaming(on) => {
                if on != self.session().is_some_and(Session::streaming) {
                    self.toggle_stream();
                }
            }
            PanelAction::TestStereo => self.test_stereo(),
            PanelAction::SetSubSpeed(v) => self.tab_mut().sub_speed = f64::from(v.clamp(0.5, 2.0)),
            PanelAction::SetSubDuration(v) => {
                self.tab_mut().sub_duration = f64::from(v.clamp(0.0, 4.0))
            }
            PanelAction::SetSubStyles(on) => self.change_prefs(hwnd, |p| p.sub_styles = on),
            PanelAction::SetSubFont(i) => {
                if let Some(font) = prefs::FONTS.get(i) {
                    self.change_prefs(hwnd, |p| p.sub_font = (*font).to_owned());
                }
            }
            PanelAction::SetSubColor(i) => {
                if let Some((rgb, _)) = prefs::COLORS.get(i) {
                    self.change_prefs(hwnd, |p| p.sub_color = *rgb);
                }
            }
            PanelAction::SetOutlineColor(i) => {
                if let Some((rgb, _)) = prefs::COLORS.get(i) {
                    self.change_prefs(hwnd, |p| p.outline_color = *rgb);
                }
            }
            PanelAction::SetProfile(i) => {
                if let Some(name) = self.profiles.names().get(i).cloned()
                    && let Err(e) = self.switch_profile(hwnd, &name, false)
                {
                    eprintln!("profiles: cannot switch to {name}: {e}");
                }
            }
            PanelAction::EditSubtitle => self.tab().edit_subtitle(),
        }
    }

    /// One line per fact, for the statistics overlay.
    fn statistics(&self, shown: u64, dropped: u64) -> Option<String> {
        let tab = self.tab();
        let s = tab.session.as_ref().filter(|_| self.show_statistics)?;
        let video = s
            .selected(TrackKind::Video)
            .and_then(|v| s.tracks(TrackKind::Video).iter().find(|t| t.stream == v));
        let audio = s
            .selected(TrackKind::Audio)
            .and_then(|a| s.tracks(TrackKind::Audio).iter().find(|t| t.stream == a));
        let decoding = match tab.current.as_ref().map(|c| c.frame.format()) {
            Some(ff::format::Pixel::D3D11) => "GPU (D3D11VA)",
            Some(_) => "software",
            None => "-",
        };
        let (w, h) = s.video_size.unwrap_or((0, 0));
        Some(format!(
            "Video  {} {w}x{h}, {decoding}\nAudio  {}\nFrames  {shown} shown, {dropped} dropped\nSpeed  {:.2}x",
            video.map_or("none", |t| t.codec.as_str()),
            audio.map_or("none", |t| t.codec.as_str()),
            tab.audio.effects().speed(),
        ))
    }

    /// Saves where tab `i`'s file is, for Continue Watching and resuming.
    fn record(&mut self, i: usize) {
        let tab = &mut self.tabs[i];
        tab.recorded = Instant::now();
        let Some(s) = &tab.session else { return };
        // A camera has no place to resume from.
        if !PREFS.with_borrow(|p| p.save_recent) || capture::is_capture_path(&s.path) {
            return;
        }
        let position = if s.finished() { s.duration } else { s.place() };
        self.library.record_position(&s.path, position, s.duration);
        self.library_changed = true;
    }

    /// Plays the next (`delta` > 0) or previous file in the queue's order.
    fn step(&mut self, delta: isize) -> bool {
        let queue = &mut self.tab_mut().queue;
        let path = if delta > 0 {
            queue.next()
        } else {
            queue.previous()
        };
        path.is_some_and(|p| self.open(self.active, &p))
    }

    /// At the end of tab `i`'s file: the same one again under Repeat One, else the next.
    fn advance(&mut self, i: usize) -> bool {
        let tries = self.tabs[i].queue.items().len();
        let path = self.tabs[i].queue.on_end();
        self.open_from_queue(i, path, tries)
    }

    /// Opens `path`, which moving on through tab `i`'s queue reached, passing over files that
    /// can't open (moved or deleted), as VLC's playlist does. At most `tries` files are tried,
    /// so a queue of missing files under Repeat All still ends. A file that opens later (a
    /// stream, or in a tab out of sight) carries the rest of the tries, for `finish_opening`.
    fn open_from_queue(&mut self, i: usize, mut path: Option<PathBuf>, mut tries: usize) -> bool {
        while let Some(p) = path {
            if tries == 0 {
                return false;
            }
            tries -= 1;
            if self.open(i, &p) {
                if let Some(o) = self.tabs[i].opening.as_mut() {
                    o.skips = Some(tries);
                }
                return true;
            }
            path = self.tabs[i].queue.next();
        }
        false
    }

    /// Appends files to the queue, for the panel's + and the menus' "Add to Queue".
    pub fn add_to_queue(&mut self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            let tab = self.tab_mut();
            tab.queue.add(paths);
            // A stream still connecting moves on to them if it fails, with tries enough for the
            // whole queue, and a tab made for it stays for them.
            if let Some(o) = tab.opening.as_mut() {
                let n = tab.queue.items().len();
                o.skips = Some(o.skips.map_or(n, |s| s.max(n)));
                o.back = None;
            }
            self.queue_changed();
        }
    }

    /// Asks for the lengths of files new to the queue, and which of them were watched.
    fn queue_changed(&mut self) {
        let unknown = (self.tab().queue.items().iter())
            .filter(|p| !self.durations.contains_key(*p))
            .cloned()
            .collect();
        self.queue_prober.request_all(unknown);
        self.refresh_watched(self.active);
    }

    /// Files finished before in tab `i`'s queue, from the library's recent list.
    fn refresh_watched(&mut self, i: usize) {
        let finished: HashSet<PathBuf> = (self.library.entries(&Place::Recent).into_iter())
            .filter_map(|e| match e {
                Entry::Media {
                    path,
                    finished: true,
                    ..
                } => Some(path),
                _ => None,
            })
            .collect();
        // The recent list keeps absolute paths; the queue keeps them as listed.
        let tab = &mut self.tabs[i];
        tab.watched = (tab.queue.items().iter())
            .filter(|p| finished.contains(&library::abs(p)))
            .cloned()
            .collect();
    }

    /// What the queue panel shows.
    fn queue_data(&self) -> QueueData {
        let tab = self.tab();
        let session = tab.session.as_ref();
        QueueData {
            items: (tab.queue.items().iter())
                .map(|p| QueueItem {
                    name: p
                        .file_name()
                        .unwrap_or(p.as_os_str())
                        .to_string_lossy()
                        .into_owned(),
                    duration: self.durations.get(p).copied().filter(|d| *d > 0.0),
                    watched: tab.watched.contains(p),
                })
                .collect(),
            current: tab.queue.current(),
            repeat: tab.queue.repeat(),
            shuffle: tab.queue.shuffle(),
            bookmarks: session.map_or_else(Vec::new, |s| {
                (self.bookmarks.for_file(&s.path).into_iter())
                    .map(|b| (b.name.clone(), b.seconds))
                    .collect()
            }),
            chapters: session.map_or_else(Vec::new, |s| s.chapters().to_vec()),
        }
    }

    /// Applies one change from the queue panel.
    fn apply_queue(&mut self, action: QueueAction) {
        let queue = &mut self.tab_mut().queue;
        match action {
            QueueAction::Play(i) => {
                if let Some(path) = queue.play_at(i) {
                    self.open(self.active, &path);
                }
            }
            QueueAction::Move(from, to) => queue.move_item(from, to),
            QueueAction::PlayNext(i) => queue.play_next(i),
            QueueAction::Remove(i) => _ = queue.remove(i),
            QueueAction::AddFiles => pick_media_files(Picked::QueueFiles),
            QueueAction::Sort => queue.sort_by_name(),
            QueueAction::CycleRepeat => queue.cycle_repeat(),
            QueueAction::ToggleShuffle => queue.toggle_shuffle(),
            QueueAction::AddBookmark | QueueAction::RemoveBookmark(_) => {
                let Some(s) = &self.tabs[self.active].session else {
                    return;
                };
                if let QueueAction::RemoveBookmark(i) = action {
                    self.bookmarks.remove(&s.path, i);
                } else {
                    self.bookmarks.add(&s.path, s.place());
                }
                if let Err(e) = self.bookmarks.save() {
                    eprintln!("bookmarks: cannot save ({e})");
                }
            }
            QueueAction::SeekTo(t) => self.tab().shared.seek_to(t),
        }
    }

    fn save(&mut self) {
        if self.library_changed {
            if let Err(e) = self.library.save() {
                eprintln!("library: cannot save ({e})");
            }
            self.library_changed = false;
        }
    }

    /// Settings from the Settings window. What changed takes effect now, except the per-file
    /// defaults (speed, aspect ratio, tracks, decoding, fullscreen), which the next file uses.
    /// The sound effects, subtitle size, repeat and shuffle change the tab on screen, as the
    /// popups and the queue do, and are where tabs opened later start; the rest is the window's.
    fn apply_prefs(&mut self, hwnd: HWND, new: Prefs) {
        let old = prefs();
        if new.on_top != old.on_top {
            set_topmost(hwnd, new.on_top);
        }
        UI.with_borrow_mut(|ui| {
            ui.auto_hide = new.auto_hide;
            ui.hide_after = Duration::from_secs_f32(new.hide_after);
            if new.show_hidden != old.show_hidden {
                ui.browse.stale = true;
            }
        });
        library::SHOW_HIDDEN.store(new.show_hidden, Relaxed);
        ass::STYLES.store(new.sub_styles, Relaxed);
        let restyle = new.sub_styles != old.sub_styles;
        if new.device != old.device {
            let name = (!new.device.is_empty()).then_some(new.device.as_str());
            for tab in &self.tabs {
                tab.audio.switch_to(name);
            }
        }
        apply_effects(&self.tab().audio, Some(&old), &new);
        let tab = self.tab_mut();
        if new.sub_size != old.sub_size {
            tab.sub_size = new.sub_size;
        }
        if new.repeat != old.repeat {
            tab.queue.set_repeat(REPEAT[new.repeat.min(2)]);
        }
        if new.shuffle != old.shuffle {
            tab.queue.set_shuffle(new.shuffle);
        }
        self.caption = new.caption();
        ui::theme::set(theme_of(&new));
        PREFS.set(new);
        self.prefs_changed = Some(Instant::now());
        if restyle {
            for tab in &mut self.tabs {
                tab.reload_subtitles();
            }
        }
    }

    /// Applies `change` to the settings, as the Settings window would.
    fn change_prefs(&mut self, hwnd: HWND, change: impl FnOnce(&mut Prefs)) {
        let mut p = prefs();
        change(&mut p);
        self.apply_prefs(hwnd, p);
    }

    /// The stereo "Test": a tone on the left, then the right, as the stereo mode plays them.
    // ponytail: the system plays it on the default device at its own volume; mix it into the
    // player's output if the chosen device or volume should count.
    fn test_stereo(&mut self) {
        use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
        let tone = dsp::test_tone(self.tab().audio.effects().stereo());
        unsafe {
            _ = PlaySoundW(PCWSTR::null(), None, SND_ASYNC);
            self.test_tone = tone;
            _ = PlaySoundW(
                PCWSTR(self.test_tone.as_ptr().cast()),
                None,
                SND_ASYNC | SND_MEMORY | SND_NODEFAULT,
            );
        }
    }

    /// Switches to a settings profile, adding it first when `create`, and applies its settings.
    fn switch_profile(&mut self, hwnd: HWND, name: &str, create: bool) -> std::io::Result<()> {
        let live = prefs();
        let new = if create {
            self.profiles.create(name, &live)?
        } else {
            self.profiles.switch(name, &live)?
        };
        self.apply_prefs(hwnd, new);
        // Saved now, along with profile.txt, rather than a moment later.
        self.prefs_changed = None;
        prefs().save(&Library::default_dir())
    }

    /// Changes the panels, queue and menus make to things Settings also holds, so the
    /// equalizer, stereo mode, subtitle size, repeat and shuffle stick across launches. Settings
    /// hold the tab on screen's.
    fn sync_prefs(&mut self) {
        let tab = self.tab();
        let effects = tab.audio.effects();
        let eq = effects.eq();
        let custom = eq.enabled && eq.preset.is_none();
        let preset = match eq.preset.and_then(|i| EQ_PRESETS.get(i)) {
            _ if !eq.enabled => String::new(),
            Some(e) => e.name.to_owned(),
            None => prefs::EQ_CUSTOM.to_owned(),
        };
        let stereo = (StereoMode::ALL.iter())
            .position(|m| *m == effects.stereo())
            .unwrap_or(0);
        let size = tab.sub_size;
        let repeat = REPEAT.iter().position(|r| *r == tab.queue.repeat());
        let shuffle = tab.queue.shuffle();
        let changed = PREFS.with_borrow_mut(|p| {
            let old = p.clone();
            p.eq_preset = preset;
            if custom {
                p.eq_bands[0] = eq.preamp;
                p.eq_bands[1..].copy_from_slice(&eq.bands);
            }
            p.two_pass = eq.two_pass;
            p.stereo = stereo;
            p.sub_size = (size * 20.0).round() / 20.0;
            p.repeat = repeat.unwrap_or(0);
            p.shuffle = shuffle;
            *p != old
        });
        if changed {
            self.prefs_changed = Some(Instant::now());
        }
    }
}

impl Tab {
    /// A tab with nothing open, its sound going to the output Settings name, with Settings'
    /// sound effects, subtitle size, repeat and shuffle.
    fn new(p: &Prefs) -> Tab {
        let shared = Arc::new(Shared::new());
        let device = (!p.device.is_empty()).then_some(p.device.as_str());
        let audio = audio::Device::open(shared.clone(), device);
        apply_effects(&audio, None, p);
        let mut queue = Queue::default();
        queue.set_repeat(REPEAT[p.repeat.min(2)]);
        queue.set_shuffle(p.shuffle);
        Tab {
            shared,
            audio,
            current: None,
            session: None,
            queue,
            watched: HashSet::new(),
            recorded: Instant::now(),
            adjust: VideoAdjust::default(),
            zoom: DEFAULT_ZOOM,
            aspect: 0,
            crop: 0,
            embedded: None,
            fonts: ass::Fonts::default(),
            external: Vec::new(),
            external_selected: None,
            sub_delay: 0.0,
            sub_size: p.sub_size,
            sub_speed: 1.0,
            sub_duration: 0.0,
            reverse: None,
            opening: None,
            record_control: None,
            stream_server: None,
            stream_control: None,
            playing_playlist: None,
            scrub: None,
        }
    }

    /// Nothing open and nothing connecting.
    fn is_empty(&self) -> bool {
        self.session.is_none() && self.opening.is_none()
    }

    /// Something open and playing. Reverse playback pauses underneath, but it is playing.
    fn playing(&self) -> bool {
        self.session.is_some() && (!self.shared.paused.load(Relaxed) || self.reverse.is_some())
    }

    /// What the title bar calls the tab: the file playing, else the stream or disc connecting.
    fn info(&self) -> TabInfo {
        let title = match (&self.session, &self.opening) {
            (Some(s), _) => s.title.clone(),
            (None, Some(o)) => o.title.clone(),
            (None, None) => "New Tab".to_owned(),
        };
        TabInfo {
            title,
            playing: self.playing(),
        }
    }

    /// Closes the file, with whatever decodes its subtitles. `App::stop` keeps where it was.
    fn stop(&mut self) {
        self.reverse = None;
        if let Some(o) = self.opening.take() {
            o.cancel.store(true, Relaxed);
        }
        self.current = None;
        self.session = None;
        // The clock stops with it, so the bars of a tab left empty don't count on.
        self.shared.clock.invalidate();
        // The session's stop flag ends the subtitle decoder too.
        if let Some((thread, _)) = self.embedded.take() {
            _ = thread.join();
        }
        self.external.clear();
        self.external_selected = None;
        self.fonts = ass::Fonts::default();
    }

    /// The file's starting subtitles: the embedded track the session picked (a default+forced
    /// one, or one in the preferred language), else a matching subtitle file next to it, as VLC
    /// loads them automatically. Settings can turn off subtitles, or just the files.
    fn start_subtitles(&mut self, p: &Prefs) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        // Fonts the file carries, which its styled subtitles ask for by name, unless Settings'
        // Extensions turned them off. They are this file's alone: no other file or tab gets them.
        let fonts = session.take_fonts();
        self.fonts = match p.embedded_fonts {
            true => ass::Fonts::new(&fonts),
            false => ass::Fonts::default(),
        };
        let initial = session.take_initial_subtitles();
        // A file picked while a stream connected stays picked over the file's own choice.
        let picked = (self.external_selected)
            .and_then(|i| self.external.get(i))
            .map(|(p, _)| p.clone());
        self.external_selected = None;
        self.external = subs::find_external(&session.path)
            .into_iter()
            .map(|p| (p, None))
            .collect();
        match initial {
            Some(stream) => self.decode_embedded(stream),
            None if p.subtitles && p.auto_subs && !self.external.is_empty() => {
                self.show_external(Some(0))
            }
            None => {}
        }
        if let Some(path) = picked {
            self.show_subtitle_file(path);
        }
    }

    /// The canvas styled (ASS) subtitles are drawn on: the video's stored and shown sizes, for
    /// audio a 1080p one.
    fn subtitle_canvas(&self) -> ass::Canvas {
        let session = self.session.as_ref();
        match session.and_then(|s| Some((s.video_size?, s.display_size()?))) {
            Some((stored, shown)) => ass::Canvas { stored, shown },
            None => (1920, 1080).into(),
        }
    }

    fn decode_embedded(&mut self, stream: session::SubtitleStream) {
        let decoder = subs::spawn_embedded(
            stream.parameters,
            stream.time_base,
            stream.packets,
            self.shared.clone(),
            self.subtitle_canvas(),
            &self.fonts,
        );
        if let Some((old, _)) = self.embedded.replace(decoder) {
            _ = old.join();
        }
    }

    fn show_external(&mut self, i: Option<usize>) {
        self.external_selected = None;
        let canvas = self.subtitle_canvas();
        let Some((path, cues)) = i.and_then(|i| self.external.get_mut(i)) else {
            return;
        };
        if cues.is_none() {
            match subs::load_external(path, canvas, &self.fonts) {
                Ok(c) => *cues = Some(c),
                Err(e) => {
                    eprintln!("subtitles: {e}");
                    return;
                }
            }
        }
        self.external_selected = i;
    }

    /// Shows the subtitle file at `path`, listing it first if it isn't.
    fn show_subtitle_file(&mut self, path: PathBuf) {
        let i = match self.external.iter().position(|(p, _)| *p == path) {
            Some(i) => i,
            None => {
                self.external.push((path, None));
                self.external.len() - 1
            }
        };
        self.show_external(Some(i));
    }

    /// Follows a drag of the seek bar, `fraction` along it (None once it ends): playback pauses,
    /// and the video shows the keyframe under the pointer as it moves, then the exact frame
    /// where it rests. The drop's own exact seek comes from the bar; playing resumes after it.
    fn scrub(&mut self, fraction: Option<f64>) {
        let shared = &self.shared;
        let duration = self.session.as_ref().map_or(0.0, |s| s.duration);
        let Some(fraction) = fraction.filter(|_| duration > 0.0) else {
            if let Some(scrub) = self.scrub.take()
                && scrub.resume
                && shared.paused.load(Relaxed)
            {
                shared.toggle_pause();
            }
            return;
        };
        let target = fraction * duration;
        let serial = shared.serial.load(Relaxed);
        let scrub = self.scrub.get_or_insert_with(|| {
            let resume = !shared.paused.load(Relaxed);
            if resume {
                shared.toggle_pause();
            }
            Scrub {
                resume,
                sent: f64::NAN,
                at: Instant::now(),
                serial,
                exact: false,
            }
        });
        // The last seek is done once the demuxer has made it and its first frame is up.
        let shown =
            serial != scrub.serial && self.current.as_ref().is_some_and(|c| c.serial == serial);
        let ready = shown || scrub.at.elapsed() > SCRUB_WAIT;
        if target != scrub.sent && ready {
            shared.seek_quick(target);
        } else if target == scrub.sent && !scrub.exact && ready && scrub.at.elapsed() > SCRUB_REST {
            shared.seek_to(target);
            scrub.exact = true;
            scrub.at = Instant::now();
            scrub.serial = serial;
            return;
        } else {
            return;
        }
        scrub.sent = target;
        scrub.exact = false;
        scrub.at = Instant::now();
        scrub.serial = serial;
    }

    /// The cues to show at media time `t`.
    fn cues_at(&self, t: f64) -> Vec<subs::Cue> {
        let t = (t - self.sub_delay) * self.sub_speed;
        self.subtitles()
            .map_or_else(Vec::new, |c| c.active_stretched(t, self.sub_duration))
    }

    /// The subtitle track on screen.
    fn subtitles(&self) -> Option<&Arc<Cues>> {
        match self.external_selected {
            Some(i) => self.external.get(i)?.1.as_ref(),
            None => self.embedded.as_ref().map(|(_, c)| c),
        }
    }

    /// Where the subtitles have lines, in media time, for the seek bar's timeline.
    fn subtitle_spans(&self) -> Vec<(f64, f64)> {
        let at = |t: f64| t / self.sub_speed + self.sub_delay;
        let stretch = |(s, e): (f64, f64)| match self.sub_duration {
            f if f > 0.0 => (s, s + (e - s) * f),
            _ => (s, e),
        };
        let spans = self.subtitles().map_or_else(Vec::new, |c| c.spans());
        (spans.into_iter().map(stretch))
            .map(|(s, e)| (at(s), at(e)))
            .collect()
    }

    /// Where the `kind` track playing is in the session's list of them.
    fn track_index(&self, kind: TrackKind) -> Option<usize> {
        let s = self.session.as_ref()?;
        let stream = s.selected(kind)?;
        s.tracks(kind).iter().position(|t| t.stream == stream)
    }

    fn select_track(&mut self, tab: TrackTab, i: Option<usize>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let kind = match tab {
            TrackTab::Video => TrackKind::Video,
            TrackTab::Audio => TrackKind::Audio,
            TrackTab::Subtitles => TrackKind::Subtitle,
        };
        let stream = i
            .and_then(|i| session.tracks(kind).get(i))
            .map(|t| t.stream);
        match session.select(kind, stream) {
            Ok(Some(subtitles)) => {
                self.external_selected = None;
                self.decode_embedded(subtitles);
                // The demuxer reads ahead, so the line on screen now was already read past; seek
                // in place (exact, so nothing jumps) to read it again.
                self.shared.seek_by(0.0);
            }
            Ok(None) => match kind {
                TrackKind::Subtitle => {
                    self.external_selected = None;
                    if let Some((old, _)) = self.embedded.take() {
                        _ = old.join();
                    }
                }
                // A turned-off video track leaves no picture behind.
                TrackKind::Video if stream.is_none() => self.current = None,
                _ => {}
            },
            Err(e) => eprintln!("tracks: {e}"),
        }
    }

    /// Opens the subtitles on screen again, so "Embedded Sub Format" applies to them.
    fn reload_subtitles(&mut self) {
        for (_, cues) in &mut self.external {
            *cues = None;
        }
        if let Some(i) = self.external_selected {
            self.show_external(Some(i));
        } else if self.embedded.is_some() {
            let selected = self.track_index(TrackKind::Subtitle);
            self.select_track(TrackTab::Subtitles, selected);
        }
    }

    /// Plays backwards (VLC's "Reverse"), or forwards again. Backwards, playback stays paused
    /// and the frame loop steps the picture back with exact seeks, as fast as they decode.
    fn set_reverse(&mut self, on: bool) {
        if on == self.reverse.is_some() {
            return;
        }
        let paused = self.shared.paused.load(Relaxed);
        if on {
            // Where it is, or where it's going while the clock waits after a seek.
            let Some(at) = self.session.as_ref().map(Session::place) else {
                return;
            };
            if !paused {
                self.shared.toggle_pause();
            }
            self.reverse = Some((at, Instant::now()));
        } else {
            self.reverse = None;
            if paused {
                self.shared.toggle_pause();
            }
        }
    }

    /// One step of reverse playback, from the frame loop: once the last step's picture is up,
    /// seek back by the time since. Play or pause while reversing stops, paused.
    fn step_reverse(&mut self) {
        let Some((at, since)) = self.reverse else {
            return;
        };
        if self.session.is_none() {
            self.reverse = None;
            return;
        }
        if !self.shared.paused.load(Relaxed) {
            self.reverse = None;
            self.shared.toggle_pause();
            return;
        }
        let serial = self.shared.serial.load(Relaxed);
        let landed = self.current.as_ref().is_none_or(|c| c.serial == serial);
        if !landed || since.elapsed() < REVERSE_STEP {
            return;
        }
        let to = at - since.elapsed().as_secs_f64() * f64::from(self.audio.effects().speed());
        self.shared.seek_to(to.max(0.0));
        self.reverse = (to > 0.0).then(|| (to, Instant::now()));
    }

    /// Opens the chosen subtitle file in the user's text editor.
    fn edit_subtitle(&self) {
        if let Some((path, _)) = self.external_selected.and_then(|i| self.external.get(i)) {
            use windows::Win32::UI::Shell::ShellExecuteW;
            unsafe {
                _ = ShellExecuteW(
                    None,
                    w!("open"),
                    w!("notepad.exe"),
                    &HSTRING::from(format!("\"{}\"", path.display())),
                    None,
                    SW_SHOWNORMAL,
                );
            };
        }
    }
}

/// Settings' "Repeat" choices, by `prefs::REPEAT`.
const REPEAT: [Repeat; 3] = [Repeat::Off, Repeat::All, Repeat::One];

/// The equalizer, its two-pass mode and the stereo mode from settings; with `old`, only what
/// changed, so a hand-tuned equalizer survives turning two-pass on.
fn apply_effects(audio: &audio::Device, old: Option<&Prefs>, new: &Prefs) {
    let effects = audio.effects();
    let custom = new.eq_preset == prefs::EQ_CUSTOM;
    if custom && old.is_none_or(|o| o.eq_preset != new.eq_preset || o.eq_bands != new.eq_bands) {
        let [preamp, bands @ ..] = new.eq_bands;
        effects.set_eq_bands(bands, preamp);
    } else if !custom && old.is_none_or(|o| o.eq_preset != new.eq_preset) {
        effects.set_eq(EQ_PRESETS.iter().position(|e| e.name == new.eq_preset));
    }
    if old.is_none_or(|o| o.two_pass != new.two_pass) {
        effects.set_two_pass(new.two_pass);
    }
    if old.is_none_or(|o| o.stereo != new.stereo) {
        effects.set_stereo(StereoMode::ALL[new.stereo.min(StereoMode::ALL.len() - 1)]);
    }
}

/// "Keep window above other windows".
fn set_topmost(hwnd: HWND, on: bool) {
    let after = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe { _ = SetWindowPos(hwnd, Some(after), 0, 0, 0, 0, flags) };
}

/// The colours `p` asks for; "System" follows Windows' app mode.
fn theme_of(p: &Prefs) -> ui::theme::Theme {
    ui::theme::Theme {
        light: match p.theme {
            1 => true,
            2 => ui::theme::system_light(),
            _ => false,
        },
        accent: p.accent,
    }
}

/// The settings window opened at `category`, with the output devices as the tracks panel
/// lists them. It shows the tab on screen's sound, subtitle size and repeat.
fn open_preferences(app: &mut App, category: Category) {
    app.sync_prefs();
    UI.with_borrow_mut(|ui| ui.open_preferences(prefs(), app.devices.clone(), category));
}

fn section_of(path: &Path) -> Section {
    match library::media_kind(path) {
        Some(MediaKind::Audio) => Section::Music,
        _ => Section::Videos,
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let started = Instant::now();
    const USAGE: &str = "usage: wushang [--sw] [--play-and-exit] [file or stream address ...]";
    let mut software = false;
    let mut play_and_exit = false;
    let mut paths: Vec<PathBuf> = Vec::new();
    for arg in std::env::args_os().skip(1) {
        if arg == "--sw" {
            software = true;
        } else if arg == "--play-and-exit" {
            play_and_exit = true;
        } else if arg.to_string_lossy().starts_with("--") {
            return Err(format!("unknown option {arg:?}\n{USAGE}").into());
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    if play_and_exit && paths.len() != 1 {
        return Err(USAGE.into());
    }
    // If another wushang window for the same home is already open, hand the files to it so they
    // open in a new tab there instead of starting a second player.
    if !paths.is_empty() && !play_and_exit && !software && forward_to_running(&paths) {
        return Ok(());
    }
    // Off the window's thread; it only writes the registry when the exe has moved.
    thread::spawn(assoc::register);

    ff::init()?;
    // Sets up Winsock and TLS once, instead of on every stream opened.
    unsafe { ff::ffi::avformat_network_init() };
    ff::util::log::set_level(ff::util::log::Level::Error);
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    // No settings yet means wushang hasn't run here before: the welcome shows.
    let first_run = !Library::default_dir().join("settings.txt").exists();
    let settings = Prefs::load(&Library::default_dir());
    // The audio device can take a moment to open, so start now, while the window comes up.
    let first = Tab::new(&settings);
    first.shared.set_volume(settings.startup_volume());
    *SHARED.lock().unwrap() = Some(first.shared.clone());
    library::SHOW_HIDDEN.store(settings.show_hidden, Relaxed);
    ass::STYLES.store(settings.sub_styles, Relaxed);
    ui::theme::set(theme_of(&settings));
    UI.with_borrow_mut(|ui| ui.toolbar = ui::Toolbar::load(&Library::default_dir()));
    UI.with_borrow_mut(|ui| {
        ui.auto_hide = settings.auto_hide;
        ui.hide_after = Duration::from_secs_f32(settings.hide_after);
    });
    PREFS.set(settings.clone());

    let device = render::create_device()?;
    let hw = if software {
        None
    } else {
        HwDevice::from_d3d11(&device)
    };
    let mut app = App::new(first, hw, &settings, &Library::default_dir());
    refresh_devices(&app.capture_devices);
    if let Some(first) = paths.first().cloned() {
        let opened = if play_and_exit {
            // Measurement runs play exactly this file from the start.
            let tab = &mut app.tabs[0];
            tab.session = Some(Session::open(
                &first,
                None,
                &TrackChoice::default(),
                &tab.shared,
                app.hw.as_ref(),
                &tab.audio,
            )?);
            true
        } else if paths.len() > 1 {
            app.play(&first, paths)
        } else {
            app.play_file(&first)
        };
        if !opened {
            return Err(format!("cannot play {first:?}").into());
        }
        UI.with_borrow_mut(|ui| ui.show(Page::Player));
    }

    let mut shown_tabs: Vec<TabInfo> = Vec::new();
    let mut shown_title = window_title(app.session());
    let size = app.session().and_then(|s| s.video_size);
    let hwnd = create_window(&shown_title, size.unwrap_or((1600, 900)))?;
    PICKER_OWNER.set(hwnd);
    let maximized = restore_placement(hwnd, &settings);
    if settings.on_top {
        set_topmost(hwnd, true);
    }
    let lock = app.hw.as_ref().and_then(|h| DeviceLock::from_hw(h.d3d11()));
    let mut renderer = Renderer::new(hwnd, client_size(hwnd), device, lock)?;
    // Show the window the way the launcher asked (a "Run: Minimized" shortcut, or a script that
    // starts us minimized without focus). The swap chain already exists, so a window that starts
    // minimized still gets full-size buffers.
    let show = if maximized && !launched_minimized() {
        SW_SHOWMAXIMIZED
    } else {
        SW_SHOWDEFAULT
    };
    unsafe { _ = ShowWindow(hwnd, show) };
    unsafe { DragAcceptFiles(hwnd, true) };
    // libdav1d keeps every core busy in bursts, and at normal priority this render loop then woke
    // up 40 ms late and skipped frames. VLC runs its video output thread above normal for the
    // same reason. Only this thread is raised; Windows threads don't inherit priority.
    unsafe { _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };

    // Started on a file, it plays; the welcome waits for a launch without one, or one that failed.
    if first_run && app.tab().is_empty() {
        let folder = videos_folder(&app.library);
        UI.with_borrow_mut(|ui| ui.open_onboarding(settings.clone(), folder));
    }

    let thumbnailer = thumbs::Thumbnailer::new(2, THUMB_SIZE.0, THUMB_SIZE.1);
    // The seek bar's preview: the time last asked for, and the file the still on hand is from.
    let previewer = thumbs::SeekPreviewer::new(SEEK_STILL_WIDTH);
    let mut preview_asked: Option<(PathBuf, f64)> = None;
    let mut still_for: Option<PathBuf> = None;
    // Tags for Songs, Albums, Artists and Genres come from probing every music file once; the
    // index on disk covers the files that haven't changed since.
    let prober = thumbs::Prober::new();
    let mut tracks: HashMap<PathBuf, (tags::Stamp, Track)> = HashMap::new();
    let mut music_scan = (!play_and_exit).then(|| scan_music(app.library.roots(Section::Music)));
    update::clean_up();
    let mut update_check = (!play_and_exit && prefs().check_updates).then(update::check);
    let mut update_offer: Option<update::Release> = None;
    let mut tracks_changed = false;
    let mut tags_unsaved = false;
    let mut tracks_set = Instant::now();
    let mut saved = Instant::now();

    let (mut shown, mut dropped) = (0u64, 0u64);
    let mut last_position = 0.0;
    let mut shown_held_seek: Option<f64> = None;
    let mut shown_buffered: Option<f64> = None;
    let mut loading_since: Option<Instant> = None;
    let mut was_spinning = false;
    // Whether Windows is asked to keep the screen on.
    let mut awake = false;
    // One pass of the render loop; false ends playback (--play-and-exit). See `run_frames`.
    let mut frame = || -> Result<bool, Box<dyn Error>> {
        for (then, paths) in PICKED.take() {
            use_picked(&mut app, then, paths);
        }
        for opened in std::mem::take(&mut *OPEN_PLAY.lock().unwrap()) {
            if app.play_opened(opened) {
                show_player();
            }
        }
        // Nothing to show in the mini player once playback ends: the full window comes back,
        // on the player page while other tabs have something open.
        if app.session().is_none() && is_mini() && !matches!(MINI_REQUEST.get(), Some(Some(_))) {
            let page = match app.others_open() {
                true => Page::Player,
                false => Page::Library,
            };
            MINI_REQUEST.set(Some(Some(page)));
        }
        match MINI_REQUEST.take() {
            Some(None) if app.session().is_some() => enter_mini(hwnd),
            Some(Some(page)) => exit_mini(hwnd, page),
            _ => {}
        }
        if is_mini() {
            fit_mini(hwnd, UI.with_borrow(|ui| ui.queue.open));
        }
        if let Some(path) = OPEN.lock().unwrap().take() {
            let playlist = UI.with_borrow(|ui| match &ui.browse.place {
                Place::Playlist(name) if ui.page == Page::Library => Some(name.clone()),
                _ => None,
            });
            if app.open_dropped(path, playlist) {
                show_player();
            }
        }
        for action in PANEL_ACTIONS.with_borrow_mut(std::mem::take) {
            app.apply(hwnd, action);
            app.sync_prefs();
            // Video adjustments change the picture without a new frame.
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        for action in PREFS_ACTIONS.with_borrow_mut(std::mem::take) {
            match action {
                PrefsAction::Changed(p) => app.apply_prefs(hwnd, *p),
                PrefsAction::ClearHistory => {
                    app.library.clear_history();
                    app.library_changed = true;
                    UI.with_borrow_mut(|ui| ui.browse.stale = true);
                }
                PrefsAction::ShowShortcuts => {
                    UI.with_borrow_mut(|ui| ui.open_dialog(Dialog::Shortcuts))
                }
            }
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        if app
            .prefs_changed
            .is_some_and(|t| t.elapsed() > Duration::from_secs(1))
        {
            app.prefs_changed = None;
            if let Err(e) = prefs().save(&Library::default_dir()) {
                eprintln!("settings: cannot save ({e})");
            }
        }
        if std::mem::take(&mut app.enter_fullscreen) && !is_fullscreen() {
            toggle_fullscreen(hwnd);
        }
        for action in ONBOARDING_ACTIONS.with_borrow_mut(std::mem::take) {
            match action {
                ui::onboarding::OnboardingAction::PickFolder => {
                    pick_folder(Picked::OnboardingFolder)
                }
            }
        }
        for action in DIALOG_ACTIONS.with_borrow_mut(std::mem::take) {
            apply_dialog(&mut app, hwnd, action);
        }
        if WANT_PROPERTIES.take() {
            show_properties(&app);
        }
        if WANT_SNAPSHOT.take() {
            take_snapshot(&app, &mut renderer);
        }
        fetch_network(&mut app);
        poll_cloud(&mut app, &mut renderer);
        app.take_recordings();
        app.watch_conversion();
        if let Some(opened) = app.finish_opening(app.active) {
            UI.with_borrow_mut(|ui| ui.dirty = true);
            // The queue ran out of files that open: its end, which may quit, per Settings.
            if opened == Opened::Ended && app.quit_at_end() {
                unsafe {
                    _ = DestroyWindow(hwnd);
                };
            }
        }
        // While a dropped stream opens again, the notice says so; it fades once it plays.
        if app.tab().shared.reconnecting.load(Relaxed) {
            let fresh = app.notice.as_ref().is_none_or(|(t, _)| t != RECONNECTING);
            app.notice = Some((RECONNECTING.to_owned(), Instant::now()));
            if fresh {
                UI.with_borrow_mut(|ui| ui.dirty = true);
            }
        }
        if let Some(text) = app.notices.1.try_iter().last() {
            app.notice = Some((text, Instant::now()));
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        // "Connecting..." stays until the stream answers.
        if app.tab().opening.is_none()
            && app
                .notice
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() > NOTICE_FOR)
        {
            app.notice = None;
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        for action in QUEUE_ACTIONS.with_borrow_mut(std::mem::take) {
            app.apply_queue(action);
            app.sync_prefs();
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        for (path, info) in app.queue_prober.take_ready() {
            let duration = info.map_or(0.0, |i| i.duration);
            app.durations.insert(path, duration);
        }
        if app.sleep_at.is_some_and(|at| Instant::now() >= at) {
            app.sleep_at = None;
            app.sleep = 0;
            app.pause_all();
        }
        for hit in PENDING.with_borrow_mut(std::mem::take) {
            // A click queued behind a navigation must see the new page's entries.
            UI.with_borrow_mut(|ui| {
                if ui.browse.stale {
                    ui.browse.refresh(&app.library);
                    ui.relayout = true;
                }
            });
            handle(&mut app, hwnd, hit);
        }
        for (hit, x, y) in MENU_REQUESTS.with_borrow_mut(std::mem::take) {
            open_menu(&mut app, hit, (x, y));
        }
        for action in MENU_ACTIONS.with_borrow_mut(std::mem::take) {
            menu_action(&mut app, hwnd, action);
            app.sync_prefs();
        }
        DURATION.store(app.session().map_or(0.0, |s| s.duration).to_bits(), Relaxed);

        // A still for the seek bar's preview at the pointer, for a video file on disk. It moves
        // in steps of a 400th of the file, at least half a second, so a sweep asks only so often.
        let hover = UI.with_borrow(Ui::seek_hover);
        if let (Some(fraction), Some(s)) = (hover, app.session())
            && s.video_size.is_some()
            && s.duration > 0.0
            && !net::is_address(&s.path)
        {
            let at = fraction * s.duration;
            let step = (s.duration / 400.0).max(0.5);
            let ask = preview_asked
                .as_ref()
                .is_none_or(|(path, asked)| *path != s.path || (asked - at).abs() >= step);
            if ask {
                previewer.request(&s.path, at);
                preview_asked = Some((s.path.clone(), at));
            }
        }
        if let Some((path, still)) = previewer.take_ready()
            && app.session().is_some_and(|s| s.path == path)
        {
            renderer.set_seek_still(still.as_ref().map(|t| (t.width, t.height, &t.bgra[..])));
            still_for = Some(path);
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        // The next file starts without the last one's still.
        if still_for.is_some() && still_for.as_deref() != app.session().map(|s| s.path.as_path()) {
            renderer.set_seek_still(None);
            still_for = None;
        }
        for (path, thumb) in thumbnailer.take_ready() {
            // The painter's cache keeps it now; once that drops it, it can be asked for again.
            thumbnailer.forget(&path);
            let picture = thumb.as_ref().map(|t| t.as_ref());
            renderer.add_thumbnail(
                path,
                picture.flatten().map(|t| (t.width, t.height, &t.bgra[..])),
                picture.is_some(),
            );
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        if let Some(scan) = &music_scan
            && let Ok((known, changed)) = scan.try_recv()
        {
            music_scan = None;
            tracks.extend(known);
            // Files still to probe show by name until their tags come; the empty stamp has
            // them probed again next run if this one ends first.
            for path in &changed {
                let track = Track {
                    path: path.clone(),
                    ..Default::default()
                };
                tracks.insert(path.clone(), (tags::Stamp::default(), track));
            }
            prober.request_all(changed);
            app.library
                .set_tracks(tracks.values().map(|(_, t)| t.clone()).collect());
            tracks_set = Instant::now();
            UI.with_borrow_mut(|ui| {
                if ui.browse.place.section() == Section::Music || ui.browse.place == Place::Home {
                    ui.browse.stale = true;
                }
            });
        }
        // A newer release waits for a quiet moment: no dialog, no welcome, nothing playing.
        if let Some(check) = &update_check
            && let Ok(release) = check.try_recv()
        {
            update_check = None;
            update_offer = Some(release);
        }
        let playing = app.tabs.iter().any(Tab::playing);
        if !playing
            && UI.with_borrow(|ui| ui.dialog.is_none() && ui.onboarding.is_none())
            && let Some(release) = update_offer.take()
        {
            open_dialog(&app, Dialog::Update(release));
        }
        if let Some(downloading) = &app.downloading
            && let Ok(result) = downloading.try_recv()
        {
            app.downloading = None;
            match result {
                // Quit as usual, saving everything, and let msiexec update and start wushang.
                // With the dialog closed meanwhile, nothing happens until the next offer.
                Ok(update::Saved::Installer(msi)) => {
                    if UI.with_borrow(|ui| {
                        ui.dialog
                            .as_ref()
                            .is_some_and(|d| matches!(d.dialog, Dialog::Update(_)))
                    }) {
                        update::install_on_exit(msi);
                        unsafe { _ = DestroyWindow(hwnd) };
                    }
                }
                // The zip selected in Downloads, and wushang's folder beside it to copy into.
                Ok(update::Saved::Zip(zip)) => {
                    if let Some(dir) = std::env::current_exe()
                        .ok()
                        .and_then(|e| e.parent().map(Path::to_owned))
                    {
                        _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
                    }
                    menu_action(&mut app, hwnd, MenuAction::ShowInExplorer(zip.clone()));
                    open_dialog(&app, Dialog::Downloaded(zip));
                }
                Err(e) => UI.with_borrow_mut(|ui| ui.dialog_error(e)),
            }
        }
        for (path, info) in prober.take_ready() {
            let info = info.unwrap_or_default();
            // A file that can't be read gets no stamp, so it is probed again next time.
            let stamp = tags::stamp(&path).unwrap_or_default();
            let track = Track {
                path: path.clone(),
                title: info.title,
                artist: info.artist,
                album: info.album,
                genre: info.genre,
                duration: info.duration,
            };
            tracks.insert(path, (stamp, track));
            (tracks_changed, tags_unsaved) = (true, true);
        }
        if tracks_changed && tracks_set.elapsed() > Duration::from_secs(1) {
            app.library
                .set_tracks(tracks.values().map(|(_, t)| t.clone()).collect());
            (tracks_changed, tracks_set) = (false, Instant::now());
            UI.with_borrow_mut(|ui| {
                if ui.browse.place.section() == Section::Music || ui.browse.place == Place::Home {
                    ui.browse.stale = true;
                }
            });
        }
        for i in 0..app.tabs.len() {
            let tab = &app.tabs[i];
            if tab.session.is_some() && tab.recorded.elapsed() > RECORD_EVERY {
                app.record(i);
            }
        }
        if saved.elapsed() > SAVE_EVERY {
            app.save();
            if std::mem::take(&mut tags_unsaved) {
                save_tags(&tracks);
            }
            saved = Instant::now();
        }

        let resized = RESIZED.swap(false, Relaxed);
        if resized {
            let (w, h) = client_size(hwnd);
            renderer.resize(w, h)?;
        }
        let hdr = PREFS.with_borrow(|p| p.hdr);
        renderer.update_display(hwnd, hdr, DISPLAY_CHANGED.swap(false, Relaxed));

        // Tabs out of sight play on, and the last of them all to end may quit, per Settings.
        if app.play_out_of_sight() && app.quit_at_end() {
            unsafe {
                _ = DestroyWindow(hwnd);
            };
        }
        app.tab_mut().step_reverse();
        app.tab_mut().scrub(UI.with_borrow(Ui::scrubbing));
        let shared = app.tab().shared.clone();
        let serial = shared.serial.load(Relaxed);
        let current = app.tab().current.as_ref();
        let fresh = current.is_none_or(|c| c.serial != serial);
        let paused = shared.paused.load(Relaxed);
        // "Stop the screensaver during playback": only while a video plays.
        let want_awake = PREFS.with_borrow(|p| p.keep_awake)
            && !paused
            && app.session().is_some_and(|s| s.video_size.is_some());
        if want_awake != awake {
            awake = want_awake;
            let flags = if awake {
                ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
            } else {
                ES_CONTINUOUS
            };
            unsafe { SetThreadExecutionState(flags) };
        }
        clock_from_video(&shared, current);
        let now = shared.clock.get();
        let next = app.session().and_then(|s| {
            s.frames
                .with(|q| due_frame(q, serial, fresh, (paused, now), &mut dropped))
        });

        // Lay out for the current size, page and bar visibility; a change means a repaint.
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
        let (w, h) = client_size(hwnd);
        let (w, h) = (w as f32 * 96.0 / dpi, h as f32 * 96.0 / dpi);
        let fullscreen = WINDOWED.lock().unwrap().is_some();
        let has_video = app.session().is_some_and(|s| s.video_size.is_some());
        let card = app.has_card();
        let panel_data = app.panel_data();
        let queue_data = UI.with_borrow(|ui| ui.queue.open).then(|| app.queue_data());
        // The title bar's tabs; a change repaints it, a new count lays it out again.
        let tabs: Vec<TabInfo> = app.tabs.iter().map(Tab::info).collect();
        if tabs != shown_tabs {
            shown_tabs.clone_from(&tabs);
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        // The HWND menu, Mission Control and the Dock name the file playing.
        let title = window_title(app.session());
        if title != shown_title {
            unsafe { _ = SetWindowTextW(hwnd, &HSTRING::from(&title)) };
            shown_title = title;
        }
        let needs_paint = UI.with_borrow_mut(|ui| {
            // Nothing to show on the player page once playback ends or fails, unless its bars
            // are being customized. A stream connecting, the notice saying why it couldn't, or
            // another tab with something open keeps it up.
            if app.nothing_to_show() && ui.customize.is_none() {
                ui.show(Page::Library);
            }
            ui.menu_tick();
            // An open context menu would close with the refresh; it waits for that.
            if ui.browse.context.is_none() && app.library.media_folders_changed() {
                ui.browse.stale = true;
            }
            if ui.browse.stale {
                ui.browse.refresh(&app.library);
                ui.relayout = true;
            }
            let old = &ui.layout;
            let layout = match ui.page {
                Page::Player => {
                    let bars = !has_video || ui.bars_visible(paused, fullscreen);
                    let changed = ui.relayout
                        || old.page != Page::Player
                        || bars != old.bars
                        || ui.overlay != old.has_overlay()
                        || ui.panel_stale(&panel_data)
                        || ui.queue_stale(queue_data.as_ref())
                        || (w, h) != (old.width, old.height)
                        || old.tab_count() != tabs.len();
                    changed.then(|| {
                        let toolbar = ui.customize.as_ref().map_or(&ui.toolbar, |c| &c.draft);
                        let mut layout = Layout::player(w, h, bars, fullscreen, toolbar);
                        layout.add_tabs(tabs.len());
                        if let Some(c) = &ui.customize {
                            layout.add_customize(c);
                        }
                        if ui.overlay {
                            renderer.add_overlay(&mut layout, &ui.browse);
                        }
                        layout.add_panel(&ui.panels, &panel_data);
                        if let Some(q) = &queue_data {
                            layout.add_queue(&ui.queue, q);
                        }
                        layout
                    })
                }
                Page::Library => {
                    let changed = ui.relayout
                        || old.page != Page::Library
                        || (w, h) != (old.width, old.height)
                        || card != (old.video.w() > 0.0)
                        || (card && ui.queue_stale(queue_data.as_ref()));
                    changed.then(|| {
                        let queue = card.then_some(ui.queue.open);
                        let mut layout = renderer.library_layout(w, h, &ui.browse, queue);
                        if let Some(q) = &queue_data {
                            layout.add_mini_queue(&ui.queue, q);
                        }
                        layout
                    })
                }
                Page::Mini => {
                    let changed = ui.relayout
                        || old.page != Page::Mini
                        || (w, h) != (old.width, old.height)
                        || ui.queue_stale(queue_data.as_ref());
                    changed.then(|| {
                        let card = MINI_CARD.get().1;
                        let mut layout = Layout::mini(w, h, card, ui.queue.open);
                        if let Some(q) = &queue_data {
                            layout.add_mini_queue(&ui.queue, q);
                        }
                        layout
                    })
                }
            };
            if let Some(mut layout) = layout {
                if let Some(p) = &ui.preferences {
                    layout.add_preferences(p);
                }
                if let Some(o) = &ui.onboarding {
                    layout.add_onboarding(o);
                }
                if let Some(d) = &ui.dialog {
                    renderer.add_dialog(&mut layout, d);
                }
                ui.layout = layout;
                ui.settle_library_scroll();
                ui.relayout = false;
                ui.dirty = true;
                ui.sync_menu();
            }
            if ui.settle_seek_preview() || ui.dialog_tick() || ui.preferences_tick() {
                ui.dirty = true;
            }
            std::mem::take(&mut ui.dirty)
        });

        let tab = app.tab_mut();
        tab.adjust.zoom = match tab.zoom {
            1 => Zoom::Fill,
            2 => Zoom::Scale(2.0),
            _ => Zoom::Original,
        };

        if let Some(f) = &next {
            shared.seek_arrived(f.serial);
        }
        let duration = app.session().map_or(0.0, |s| s.duration);
        let buffered = app.session().and_then(|s| cloud::buffered_fraction(&s.path));
        let buffer_moved = match (buffered, shown_buffered) {
            (Some(a), Some(b)) => (a - b).abs() >= 0.002,
            (a, b) => a != b,
        };
        if buffer_moved {
            shown_buffered = buffered;
        }
        let held_seek = shared.held_seek();
        let seek_moved = held_seek != shown_held_seek;
        if seek_moved {
            shown_held_seek = held_seek;
        }
        if let Some(target) = held_seek {
            last_position = if duration > 0.0 {
                target.min(duration)
            } else {
                target
            };
        } else if let Some(f) = &next {
            last_position = f.pts;
        } else if let Some(t) = now {
            last_position = t;
        } else if app.session().is_none() {
            // A tab left empty, or one whose stream is connecting, is at the start.
            last_position = 0.0;
        }
        let is_loading = UI.with_borrow(|ui| ui.page == Page::Player)
            && (app.tab().opening.is_some()
                || shared.is_seek_buffering(has_video, paused)
                || shared.reconnecting.load(Relaxed));
        let loading = if is_loading {
            let since = *loading_since.get_or_insert_with(Instant::now);
            let secs = since.elapsed().as_secs_f32();
            // Skip the spinner on instant (<150 ms) local or in-buffer seeks to avoid flicker.
            (secs >= 0.15).then_some((secs - 0.15) * std::f32::consts::TAU * 1.25)
        } else {
            loading_since = None;
            None
        };
        let spinner_repaint = loading.is_some() || was_spinning;
        was_spinning = loading.is_some();
        // The mini player's progress bar moves while the library shows.
        let tick = card && now.is_some() && !paused && last_position.fract() < 0.02;
        // The audio visualizer draws in place of the cover, every pass while sound plays.
        let visualizer = PREFS.with_borrow(|p| p.visualizer);
        let visual_on = visualizer > 0
            && UI.with_borrow(|ui| ui.page == Page::Player)
            && app.session().is_some_and(|s| s.video_size.is_none());
        if next.is_some()
            || needs_paint
            || resized
            || tick
            || seek_moved
            || buffer_moved
            || spinner_repaint
            || (visual_on && !paused)
        {
            let new_frame = next.is_some();
            if let Some(f) = next {
                app.tab_mut().current = Some(f);
            }
            let tab = app.tab();
            let session = tab.session.as_ref();
            let cues = tab.cues_at(session.and_then(Session::position).unwrap_or(last_position));
            let marks = if PREFS.with_borrow(|p| p.sub_timeline) {
                tab.subtitle_spans()
            } else {
                Vec::new()
            };
            let visual = visual_on.then(|| {
                let (rate, samples) = shared.scope.lock().unwrap().clone();
                match visualizer {
                    1 => dsp::spectrum(&samples, rate, VISUAL_BANDS),
                    _ => samples,
                }
            });
            let stats = app.statistics(shown, dropped);
            let file = match session {
                Some(s) => (s.path.file_name().unwrap_or_default())
                    .to_string_lossy()
                    .into_owned(),
                // The library's card for an empty tab names it as the tab strip does.
                None if card => tab.info().title,
                None => String::new(),
            };
            let caption = app.caption();
            UI.with_borrow(|ui| {
                let duration = session.map_or(0.0, |s| s.duration);
                let scene = Scene {
                    layout: &ui.layout,
                    hover: ui.hover,
                    position: ui.scrubbing().map_or(last_position, |f| f * duration),
                    duration,
                    buffered,
                    loading,
                    live: duration <= 0.0 && session.is_some_and(|s| net::is_address(&s.path)),
                    time_left: PREFS.with_borrow(|p| p.time_left),
                    // Reverse playback pauses underneath, but it is playing; an empty tab isn't.
                    paused: (paused && tab.reverse.is_none()) || tab.session.is_none(),
                    volume: shared.volume(),
                    muted: shared.muted.load(Relaxed),
                    title: session.map_or("", |s| &s.title),
                    folder: session.map_or("", |s| &s.folder),
                    file: &file,
                    art: session
                        .filter(|s| s.video_size.is_none())
                        .map(|s| s.path.as_path()),
                    media: session
                        .filter(|s| !net::is_address(&s.path))
                        .map(|s| s.path.as_path()),
                    artist: session
                        .and_then(|s| app.library.track(&s.path))
                        .and_then(|t| t.artist.as_deref())
                        .unwrap_or_default(),
                    playlist: tab.playing_playlist.as_deref().unwrap_or_default(),
                    fullscreen,
                    has_frame: tab.current.is_some(),
                    browse: &ui.browse,
                    panel: Some(&panel_data),
                    queue: queue_data.as_ref(),
                    dialog: ui.dialog.as_ref(),
                    preferences: ui.preferences.as_ref(),
                    onboarding: ui.onboarding.as_ref(),
                    customize: ui.customize.as_ref(),
                    repeat: tab.queue.repeat(),
                    shuffle: tab.queue.shuffle(),
                    favorite: session.is_some_and(|s| app.library.is_favorite(&s.path)),
                    recording: session.is_some_and(Session::recording),
                    cues: &cues,
                    sub_marks: &marks,
                    visual: visual.as_deref().map(|v| (visualizer, v)),
                    caption_style: &caption,
                    stats: stats.as_deref(),
                    notice: app.notice.as_ref().map(|(text, _)| text.as_str()),
                    seek_hover: ui.seek_hover().map(|f| f * duration),
                    tabs: &tabs,
                    active_tab: app.active,
                };
                renderer.present(
                    tab.current.as_ref().map(|c| &c.frame),
                    &scene,
                    dpi,
                    &tab.adjust,
                )
            })?;
            for path in renderer.take_wanted() {
                if cloud::is_cloud_path(&path) {
                    app.cloud
                        .request_thumbnail(&path, THUMB_SIZE.0, THUMB_SIZE.1);
                } else {
                    thumbnailer.request(&path);
                }
            }
            // Count video frames, not repaints the interface asked for.
            if new_frame {
                if shown == 0 {
                    eprintln!(
                        "first frame on screen {} ms after launch",
                        started.elapsed().as_millis()
                    );
                }
                shown += 1;
            }
        } else {
            thread::sleep(Duration::from_millis(2));
        }
        // Checked on painting passes too: the visualizer paints every one.
        if !paused && app.session().is_some_and(Session::finished) {
            if play_and_exit {
                return Ok(false);
            }
            // Like VLC's playlist: carry on with the next file, or stop at the end (or where
            // the sleep timer says, which stops the tabs out of sight too).
            let sleep = app.sleep == SLEEP_END_OF_FILE;
            if sleep || !app.advance(app.active) {
                if sleep {
                    app.pause_all();
                }
                app.sleep = 0;
                app.stop(app.active);
                // The end of the queue may quit, per Settings, unless other tabs play on.
                if !sleep && app.quit_at_end() {
                    unsafe {
                        _ = DestroyWindow(hwnd);
                    };
                }
            }
            last_position = 0.0;
            UI.with_borrow_mut(|ui| {
                ui.browse.stale = true;
                ui.dirty = true;
            });
        }
        Ok(true)
    };
    // Saved below even when rendering failed for good.
    let rendered = run_frames(&mut frame, &QUIT);

    for tab in &app.tabs {
        tab.shared.quit.store(true, Relaxed);
    }
    if !play_and_exit {
        for i in 0..app.tabs.len() {
            app.stop(i);
        }
        app.save();
        if tags_unsaved {
            save_tags(&tracks);
        }
        PREFS.with_borrow_mut(|p| p.volume = app.tab().shared.volume());
        if let Err(e) = prefs().save(&Library::default_dir()) {
            eprintln!("settings: cannot save ({e})");
        }
    }
    unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    drop(app);
    eprintln!("shown {shown} frames, dropped {dropped}");
    rendered
}

/// The shortest gap between reverse playback's steps back.
const REVERSE_STEP: Duration = Duration::from_millis(33);

/// The spectrum visualizer's bars.
const VISUAL_BANDS: usize = 32;

/// Without audio (or once its device failed), video starts the system clock from the frame on
/// screen, after opening and after every seek.
fn clock_from_video(shared: &Shared, current: Option<&VideoFrame>) {
    let serial = shared.serial.load(Relaxed);
    if !shared.audio_master.load(Relaxed)
        && shared.clock.get().is_none()
        && let Some(c) = current.filter(|c| c.serial == serial)
    {
        shared.clock.set(c.pts);
    }
}

/// The frame to show next from `q`, dropping those from before the seek `serial`: the first
/// one after opening or seeking (`fresh`) at once instead of waiting for the clock, else the
/// newest one already due by the clock (paused, and its time), counting the late ones it skips
/// in `dropped`, as VLC drops late pictures.
fn due_frame(
    q: &mut VecDeque<VideoFrame>,
    serial: u64,
    fresh: bool,
    (paused, now): (bool, Option<f64>),
    dropped: &mut u64,
) -> Option<VideoFrame> {
    q.retain(|f| f.serial == serial);
    let front = q.front()?;
    if fresh {
        return q.pop_front();
    }
    let now = now?;
    if paused || front.pts > now {
        return None;
    }
    let mut frame = q.pop_front();
    while q.front().is_some_and(|f| f.pts <= now) {
        *dropped += 1;
        frame = q.pop_front();
    }
    frame
}

/// A pass of the render loop.
type Frame<'a> = dyn FnMut() -> Result<bool, Box<dyn Error>> + 'a;

thread_local! {
    /// The pass `run_frames` is running, for the window procedure.
    static FRAME: std::cell::Cell<Option<*mut Frame<'static>>> = const { std::cell::Cell::new(None) };
    /// A pass is under way, so another can't start inside it.
    static IN_FRAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The timer that runs passes while Windows' own move and size loop has the thread.
const MODAL_TIMER: usize = 1;
/// Passes in a row that may fail, about two seconds' worth, before wushang gives up. One failed
/// pass only costs a frame.
const MAX_FAILED_PASSES: u32 = 120;

/// Runs `frame` until the window closes, `quit` is set or the pass returns false.
///
/// Dragging the window or its edge makes Windows run a message loop of its own until the mouse
/// lets go, so this loop stops and the video froze. While that loop runs, a timer has the window
/// procedure run passes instead (`modal_frame`).
fn run_frames(frame: &mut Frame<'_>, quit: &AtomicBool) -> Result<(), Box<dyn Error>> {
    // The lifetime is erased for the thread-local; the pointer is gone before `frame` is, and
    // every pass goes through it, one at a time.
    let ptr: *mut Frame<'static> = unsafe { std::mem::transmute(frame as *mut Frame<'_>) };
    FRAME.set(Some(ptr));
    let mut failed = 0;
    let result = loop {
        if !pump_messages() || quit.load(Relaxed) {
            break Ok(());
        }
        match call_frame(ptr) {
            Ok(true) => failed = 0,
            Ok(false) => break Ok(()),
            Err(e) => {
                failed += 1;
                if failed == 1 {
                    eprintln!("render: {e}");
                }
                if failed == MAX_FAILED_PASSES {
                    break Err(e);
                }
            }
        }
        run_picker();
    };
    FRAME.set(None);
    result
}

fn call_frame(ptr: *mut Frame<'static>) -> Result<bool, Box<dyn Error>> {
    if IN_FRAME.replace(true) {
        return Ok(true);
    }
    let result = unsafe { (*ptr)() };
    IN_FRAME.set(false);
    result
}

/// A pass from the window procedure's timer during a window drag.
fn modal_frame() {
    if let Some(ptr) = FRAME.get()
        && let Err(e) = call_frame(ptr)
    {
        eprintln!("render: {e}");
    }
}

/// Walks the Music folders `roots` on a thread, since a big library or a slow drive would hold
/// up the window. Sends the files whose saved tags still match (by size and time) with those
/// tags, and the files to probe.
fn scan_music(roots: Vec<PathBuf>) -> mpsc::Receiver<MusicScan> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut saved = tags::load(&Library::default_dir());
        let (mut known, mut changed) = (HashMap::new(), Vec::new());
        for path in library::music_files(&roots) {
            match saved.remove(&path) {
                Some((stamp, track)) if tags::stamp(&path) == Some(stamp) => {
                    known.insert(path, (stamp, track));
                }
                _ => changed.push(path),
            }
        }
        _ = tx.send((known, changed));
    });
    rx
}

type MusicScan = (HashMap<PathBuf, (tags::Stamp, Track)>, Vec<PathBuf>);

fn save_tags(tracks: &HashMap<PathBuf, (tags::Stamp, Track)>) {
    if let Err(e) = tags::save(&Library::default_dir(), tracks) {
        eprintln!("tags: cannot save ({e})");
    }
}

/// A click that needs the library or opens files.
fn handle(app: &mut App, hwnd: HWND, hit: Hit) {
    let go = |place: Place| UI.with_borrow_mut(|ui| ui.browse.go(place));
    match hit {
        Hit::Nav(section) => go(section.place()),
        Hit::AddItem => {
            let section = UI.with_borrow(|ui| ui.browse.place.section());
            if section == Section::Cloud {
                open_connect_google_drive(app);
            } else {
                add_folder(section);
            }
        }
        Hit::AddHere => match UI.with_borrow(|ui| ui.browse.place.clone()) {
            Place::Playlists => create_playlist(app),
            Place::Playlist(name) => add_files_to_playlist(app, hwnd, &name),
            Place::Cloud | Place::CloudAccount(_) => open_connect_google_drive(app),
            place => add_folder(place.section()),
        },
        Hit::Back => UI.with_borrow_mut(|ui| ui.browse.back()),
        Hit::Forward => UI.with_borrow_mut(|ui| ui.browse.forward()),
        Hit::Crumb(i) => {
            if let Some(c) = UI.with_borrow(|ui| ui.browse.crumbs.get(i).cloned()) {
                go(c.place);
            }
        }
        Hit::Entry(i) => {
            let Some((entry, place)) = UI.with_borrow(|ui| {
                Some((ui.browse.entries.get(i)?.clone(), ui.browse.place.clone()))
            }) else {
                return;
            };
            match entry {
                Entry::Header { more: Some(p), .. } => go(p),
                Entry::Header { more: None, .. } => {}
                Entry::Folder { place, .. } => {
                    // Visits are history too, kept only when Settings says to.
                    if let Place::Folder(_, dir) = &place
                        && PREFS.with_borrow(|p| p.save_recent)
                    {
                        app.library.visit_folder(dir);
                        app.library_changed = true;
                    }
                    go(place);
                }
                Entry::Media { path, .. } => {
                    if play_entry(app, &path, &place) {
                        show_player();
                    }
                }
                Entry::Action { action, .. } => match action {
                    library::Action::AddFolder(section) => add_folder(section),
                    library::Action::CreatePlaylist => create_playlist(app),
                    library::Action::AddNetworkStream => {
                        open_dialog(app, Dialog::Address(NetKind::Stream));
                    }
                    library::Action::AddPodcast => {
                        open_dialog(app, Dialog::Address(NetKind::Podcast))
                    }
                    library::Action::ConnectGoogleDrive => open_connect_google_drive(app),
                },
            }
        }
        Hit::Card => UI.with_borrow_mut(|ui| ui.show(Page::Player)),
        Hit::Tool(item) => use_tool(app, hwnd, item),
        Hit::MiniExpand if is_mini() => MINI_REQUEST.set(Some(Some(Page::Player))),
        Hit::MiniExpand => UI.with_borrow_mut(|ui| ui.show(Page::Player)),
        Hit::MiniClose => {
            app.stop(app.active);
            if is_mini() {
                MINI_REQUEST.set(Some(Some(Page::Library)));
            }
        }
        Hit::Folder => {
            let file = app.session().filter(|s| !net::is_address(&s.path));
            if let Some(s) = file
                && let Some(dir) = s.path.parent()
            {
                let place = Place::Folder(section_of(&s.path), dir.to_owned());
                UI.with_borrow_mut(|ui| {
                    ui.browse.go(place);
                    ui.show(Page::Library);
                });
            }
        }
        Hit::Next => _ = app.step(1),
        Hit::Previous => {
            // Like VLC: back to the start, or to the previous file when already near it.
            let near_start = app.session().map(Session::place).is_none_or(|t| t < 3.0);
            if !(near_start && app.step(-1)) {
                app.tab().shared.seek_to(0.0);
            }
        }
        Hit::Tab(i) => app.show_tab(i),
        Hit::CloseTab(i) => app.close_tab(i),
        Hit::NewTab => app.new_tab(),
        _ => {}
    }
    UI.with_borrow_mut(|ui| ui.dirty = true);
}

/// Plays `path`, an entry on library page `place`, as a click on it does: the page is the queue,
/// a playlist counts a play, and streams take the page's names, a station's or an episode's.
fn play_entry(app: &mut App, path: &Path, place: &Place) -> bool {
    let mut queue = app.library.media_in(place);
    if !queue.iter().any(|p| p == path) {
        queue = vec![path.to_owned()];
    }
    if let Place::Playlist(name) = place {
        app.mark_playlist(name);
    }
    // Streams and cloud items take the page's names for the whole queue.
    if net::is_url_path(path) || cloud::is_cloud_path(path) {
        for entry in app.library.entries(place) {
            if let Entry::Media { path, label, .. } = entry {
                let title = if cloud::is_cloud_path(&path) {
                    session::file_title(Path::new(&label))
                } else {
                    label
                };
                app.stream_titles.insert(path, title);
            }
        }
    }
    app.play(path, queue)
}

/// Makes `path`, an entry on the library page shown, the file open in the tab on screen, as a
/// click on it does, unless it already is. Returns whether it is open.
fn open_entry(app: &mut App, path: &Path) -> bool {
    if app.session().is_some_and(|s| s.path == path) {
        return true;
    }
    let place = UI.with_borrow(|ui| ui.browse.place.clone());
    if !play_entry(app, path, &place) {
        return false;
    }
    show_player();
    true
}

/// Shows the player page; from the mini player, the full window comes back for it.
fn show_player() {
    if is_mini() {
        MINI_REQUEST.set(Some(Some(Page::Player)));
    } else {
        UI.with_borrow_mut(|ui| ui.show(Page::Player));
    }
}

/// Files in `place` when it is a playlist, for its context menu.
fn place_items(app: &App, place: &Place) -> Vec<PathBuf> {
    match place {
        Place::Playlist(name) => app.library.playlist_items(name),
        _ => Vec::new(),
    }
}

/// Saved track preferences for `place`, when it is a folder or playlist.
fn place_tracks(app: &App, place: &Place) -> Option<(String, library::TrackPrefs)> {
    let scope = match place {
        Place::Folder(_, dir) => library::folder_scope(dir),
        Place::Playlist(name) => library::playlist_scope(name),
        _ => return None,
    };
    let prefs = app.library.track_prefs(&scope);
    Some((scope, prefs))
}

/// Builds and opens the menu for a click on `hit`.
fn open_menu(app: &mut App, hit: Hit, at: (f32, f32)) {
    use ui::menu::{self, Kind};
    let (kind, items) = match hit {
        Hit::More => {
            let recent: Vec<PathBuf> = app
                .library
                .entries(&Place::Recent)
                .into_iter()
                .filter_map(|e| match e {
                    Entry::Media { path, .. } => Some(path),
                    _ => None,
                })
                .collect();
            let p = &app.profiles;
            let devices = app.capture_devices.lock().unwrap().clone();
            // Look again for next time, in case a camera was plugged in.
            refresh_devices(&app.capture_devices);
            let converting = match app.session() {
                _ if app.converting.is_some() => menu::Converting::Running,
                Some(s) if !net::is_address(&s.path) => menu::Converting::File(&s.path),
                _ => menu::Converting::Nothing,
            };
            let items = menu::main_menu(&recent, p.names(), p.current(), &devices, converting);
            (Kind::Main, items)
        }
        Hit::HeaderMore => {
            let place = UI.with_borrow(|ui| ui.browse.place.clone());
            let (items, tracks) = (place_items(app, &place), place_tracks(app, &place));
            let Some(menu) = menu::place_menu(&place, &items, tracks) else {
                return;
            };
            menu
        }
        Hit::Sort => UI.with_borrow(|ui| {
            let b = &ui.browse;
            (
                Kind::Sort,
                menu::sort_menu(b.sort, b.has_artists(), b.has_albums()),
            )
        }),
        Hit::Video => {
            let paused = app.tab().shared.paused.load(Relaxed);
            (Kind::Player, menu::player_menu(&app.panel_data(), paused))
        }
        Hit::Queue(ui::queue::Target::More(i)) => {
            let queue = &app.tab().queue;
            let Some(path) = queue.items().get(i).cloned() else {
                return;
            };
            let playlists = app.library.playlists();
            let items = menu::queue_menu(i, &path, queue.current(), &playlists);
            (Kind::File, items)
        }
        Hit::Entry(i) => {
            let Some(entry) = UI.with_borrow(|ui| ui.browse.entries.get(i).cloned()) else {
                return;
            };
            let (items, tracks) = match &entry {
                Entry::Folder { place, .. } => (place_items(app, place), place_tracks(app, place)),
                _ => (Vec::new(), None),
            };
            let place = UI.with_borrow(|ui| ui.browse.place.clone());
            let playlists = app.library.playlists();
            let Some((kind, mut menu)) =
                menu::entry_menu(&entry, &playlists, &items, &place, tracks)
            else {
                return;
            };
            // A file or stream can also play in a tab of its own, under Play.
            if let Entry::Media { path, .. } = &entry
                && menu
                    .first()
                    .is_some_and(|i| matches!(i.action, Some(MenuAction::Play(_))))
                && !menu
                    .iter()
                    .any(|i| matches!(i.action, Some(MenuAction::PlayInNewTab(_))))
            {
                let action = MenuAction::PlayInNewTab(path.clone());
                let item = menu::Item::new("Play in New Tab", action).icon(menu::Icon::Add);
                menu.insert(1, item);
            }
            (kind, menu)
        }
        _ => return,
    };
    UI.with_borrow_mut(|ui| ui.open_menu(kind, items, at, hit));
}

/// Carries out a menu choice.
fn menu_action(app: &mut App, hwnd: HWND, action: MenuAction) {
    let place = || UI.with_borrow(|ui| ui.browse.place.clone());
    match action {
        MenuAction::NewTab => app.new_tab(),
        // As Play, in a tab of its own.
        MenuAction::PlayInNewTab(path) => {
            if app.in_new_tab(|app| play_entry(app, &path, &place())) {
                show_player();
            }
        }
        MenuAction::CloseTab => app.close_tab(app.active),
        MenuAction::NextTab => app.show_tab(tab_step(app.active, app.tabs.len(), 1)),
        MenuAction::PreviousTab => app.show_tab(tab_step(app.active, app.tabs.len(), -1)),
        MenuAction::SelectTab(LAST_TAB) => app.show_tab(app.tabs.len() - 1),
        MenuAction::SelectTab(i) => app.show_tab(i),
        MenuAction::OpenFiles => pick_media_files(Picked::OpenFiles),
        MenuAction::OpenFolder => pick_folder(Picked::OpenFolder),
        MenuAction::PlayRecent(path) => {
            if app.play_file(&path) {
                show_player();
            }
        }
        MenuAction::Play(path) => {
            if play_entry(app, &path, &place()) {
                show_player();
            }
        }
        MenuAction::Settings(tab) => {
            if app.session().is_some() {
                UI.with_borrow_mut(|ui| {
                    ui.show(Page::Player);
                    ui.show_settings_popup(Panel::Settings(tab));
                });
            }
        }
        MenuAction::Preferences(category) => open_preferences(app, category),
        MenuAction::Quit => unsafe {
            _ = DestroyWindow(hwnd);
        },
        MenuAction::TogglePause => app.tab().shared.toggle_pause(),
        MenuAction::Stop => app.stop(app.active),
        MenuAction::Previous => handle(app, hwnd, Hit::Previous),
        MenuAction::Next => handle(app, hwnd, Hit::Next),
        MenuAction::HideUi => UI.with_borrow_mut(Ui::hide_bars),
        MenuAction::MiniPlayer if is_mini() => MINI_REQUEST.set(Some(Some(Page::Player))),
        MenuAction::MiniPlayer => MINI_REQUEST.set(Some(None)),
        MenuAction::CustomizePlayer => {
            if is_mini() {
                MINI_REQUEST.set(Some(Some(Page::Player)));
            }
            UI.with_borrow_mut(|ui| {
                ui.show(Page::Player);
                ui.open_customize();
            });
        }
        MenuAction::Profile(name) => {
            if let Err(e) = app.switch_profile(hwnd, &name, false) {
                eprintln!("profiles: cannot switch to {name} ({e})");
            }
        }
        MenuAction::NewProfile => open_dialog(app, Dialog::NewProfile),
        MenuAction::OpenNetwork => open_dialog(app, Dialog::Address(NetKind::Stream)),
        MenuAction::Snapshot => WANT_SNAPSHOT.set(true),
        MenuAction::Record => app.toggle_record(),
        MenuAction::SetTracks(scope, audio, value) => {
            app.library.set_track_pref(&scope, audio, value);
            app.library_changed = true;
        }
        MenuAction::Stream => app.toggle_stream(),
        MenuAction::StreamFile(path) => {
            if !open_entry(app, &path) {
                return;
            }
            if !app.session().is_some_and(Session::streaming) {
                app.toggle_stream();
            }
        }
        MenuAction::Convert(path, target) => app.convert(&path, target),
        MenuAction::ConvertOpen => {
            if let Some(path) = app.session().map(|s| s.path.clone())
                && !net::is_address(&path)
            {
                app.convert(&path, convert::Target::Mp4);
            }
        }
        MenuAction::CancelConvert => {
            if let Some(job) = &app.converting {
                job.cancel();
            }
        }
        MenuAction::OpenDisc(folder) => match folder {
            Some(folder) => open_disc(app, &folder),
            None => pick_folder(Picked::Disc),
        },
        MenuAction::OpenDiscImage => {
            let images = [("Blu-ray images", "*.iso".to_owned())];
            pick(Picker::Files(images.to_vec(), false), Picked::Disc);
        }
        MenuAction::OpenCapture(address, name) => {
            let path = PathBuf::from(address);
            app.stream_titles.insert(path.clone(), name);
            if app.play(&path, vec![path.clone()]) {
                show_player();
            }
        }
        MenuAction::Panel(a) => app.apply(hwnd, a),
        MenuAction::Queue(a) => {
            app.apply_queue(a);
            UI.with_borrow_mut(|ui| ui.dirty = true);
        }
        // Files join the queue, or play when nothing is open.
        MenuAction::AddToQueue(paths) => {
            // A stream still connecting has a queue to add to as much as one playing.
            if !app.tab().is_empty() {
                app.add_to_queue(paths);
            } else if let Some(first) = paths.first().cloned()
                && app.play(&first, paths)
            {
                show_player();
            }
        }
        MenuAction::AddToPlaylist(name, paths) => {
            for path in paths {
                if let Err(e) = app.library.add_to_playlist(&name, &path) {
                    eprintln!("library: cannot add to {name}: {e}");
                }
            }
            UI.with_borrow_mut(|ui| ui.browse.stale = true);
        }
        MenuAction::ShowInExplorer(path) => {
            use std::os::windows::process::CommandExt;
            // explorer.exe wants the quotes inside its one argument, so it goes in raw. No real
            // file name holds a quote, and one from a feed's address could end the argument and
            // add others, so such a path never gets here.
            let select = format!("/select,\"{}\"", path.display());
            if path.to_string_lossy().contains('"') {
                eprintln!("explorer: not a file");
            } else if let Err(e) = std::process::Command::new("explorer.exe")
                .raw_arg(select)
                .spawn()
            {
                eprintln!("explorer: {e}");
            }
        }
        MenuAction::GoToSource(path) => {
            if let Some(dir) = path.parent() {
                let place = Place::Folder(section_of(&path), dir.to_owned());
                UI.with_borrow_mut(|ui| ui.browse.go(place));
            }
        }
        MenuAction::AddSubtitleTo(path) => pick_subtitle_file(Picked::SubtitleFor(path)),
        MenuAction::AddAudioTo(path) => {
            if open_entry(app, &path) {
                pick_audio_file();
            }
        }
        MenuAction::ForgetAddress(kind, url) => {
            app.library.remove_address(kind, &url);
            app.library_changed = true;
            UI.with_borrow_mut(|ui| {
                if ui.browse.place == Place::Podcast(url) {
                    ui.browse.go(Place::Podcasts);
                }
                ui.browse.stale = true;
            });
        }
        MenuAction::ConnectGoogleDrive => open_connect_google_drive(app),
        MenuAction::DisconnectCloud(id) => {
            app.cloud.disconnect(&id);
            app.library.set_cloud_accounts(app.cloud.accounts());
            app.library.forget_cloud_folders();
            app.notice = Some(("Disconnected Google Drive".into(), Instant::now()));
            UI.with_borrow_mut(|ui| {
                let viewing = match &ui.browse.place {
                    Place::CloudAccount(a) | Place::CloudDrive { account: a, .. } => a == &id,
                    _ => false,
                };
                if viewing {
                    ui.browse.go(Place::Cloud);
                }
                ui.browse.stale = true;
            });
        }
        MenuAction::OpenInBrowser(url) => cloud::open_url_in_browser(&url),
        MenuAction::AddFolder(section) => add_folder(section),
        MenuAction::Resync => {
            app.library.forget_media_folders();
            app.library.forget_cloud_folders();
            UI.with_borrow_mut(|ui| ui.browse.stale = true);
        }
        MenuAction::PlayPlaylist(name) => play_playlist(app, &name, false),
        MenuAction::ShufflePlaylist(name) => play_playlist(app, &name, true),
        MenuAction::ExportPlaylist(name) => pick(
            Picker::Save(format!("{name}.m3u")),
            Picked::ExportPlaylist(name),
        ),
        MenuAction::Sort(mode) => UI.with_borrow_mut(|ui| {
            ui.browse.set_sort(mode);
            ui.browse.scroll = 0.0;
            ui.relayout = true;
        }),
        MenuAction::ShowQueue => UI.with_borrow_mut(|ui| {
            if !ui.queue.open {
                ui.toggle_queue();
            }
        }),
        MenuAction::ShowShortcuts => open_dialog(app, Dialog::Shortcuts),
        MenuAction::ShowAbout => open_dialog(app, Dialog::About),
        MenuAction::NewPlaylist(files) => open_dialog(app, Dialog::NewPlaylist { files }),
        MenuAction::Properties(path) => open_dialog(app, Dialog::Properties(path)),
        MenuAction::RenamePlaylist(name) => open_dialog(app, Dialog::RenamePlaylist(name)),
        // Both toggle: a watched file becomes unwatched, a favourite stops being one.
        MenuAction::MarkWatched(path) => {
            let watched =
                app.library.entries(&Place::Recent).iter().any(
                    |e| matches!(e, Entry::Media { path: p, finished: true, .. } if *p == path),
                );
            app.library.mark_watched(&path, !watched);
            app.library_changed = true;
            UI.with_borrow_mut(|ui| ui.browse.stale = true);
        }
        MenuAction::Favorite(path) => toggle_favorite(app, &path),
        // Deleting asks first; the dialog's Delete comes back as DialogAction::DeletePlaylist.
        MenuAction::DeletePlaylist(name) => open_dialog(app, Dialog::DeletePlaylist(name)),
        MenuAction::RemoveFromPlaylist(name, path) => {
            let index = app
                .library
                .playlist_items(&name)
                .iter()
                .position(|p| *p == path);
            if let Some(i) = index
                && let Err(e) = app.library.remove_from_playlist(&name, i)
            {
                eprintln!("library: cannot remove from {name}: {e}");
            }
            UI.with_borrow_mut(|ui| ui.browse.stale = true);
        }
        MenuAction::FavoritePlaylist(name) => {
            if let Some(path) = app.library.playlist_path(&name) {
                toggle_favorite(app, &path);
            }
        }
    }
    UI.with_borrow_mut(|ui| ui.dirty = true);
}

fn toggle_favorite(app: &mut App, path: &Path) {
    let favorite = app.library.is_favorite(path);
    app.library.set_favorite(path, !favorite);
    app.library_changed = true;
    UI.with_borrow_mut(|ui| ui.browse.stale = true);
}

/// Picks an audio file and plays its sound with the open file, as a track of its own.
fn pick_audio_file() {
    let filters = [
        ("Audio files", file_spec(library::AUDIO_EXTS)),
        ("Video files", file_spec(library::VIDEO_EXTS)),
        ("All files", "*.*".to_owned()),
    ];
    pick(Picker::Files(filters.to_vec(), false), Picked::AudioFile);
}

/// Plays the sound of the audio file at `path` with the open file, as a track of its own.
fn add_audio_track(app: &mut App, path: &Path) {
    let tab = app.tab_mut();
    let Some(session) = tab.session.as_mut() else {
        return;
    };
    match session.add_audio_file(path) {
        Ok(stream) => {
            let audio = session.tracks(TrackKind::Audio);
            let i = audio.iter().position(|t| t.stream == stream);
            tab.select_track(TrackTab::Audio, i);
        }
        Err(e) => eprintln!("audio: {e}"),
    }
}

/// Shows the subtitle file `subs` picked for `path`: on the open file, or on `path` once it
/// plays.
fn add_subtitle_to(app: &mut App, path: &Path, subs: PathBuf) {
    if open_entry(app, path) {
        app.tab_mut().show_subtitle_file(subs);
    }
}

/// Plays a playlist from its first file, or in a shuffled order.
fn play_playlist(app: &mut App, name: &str, shuffle: bool) {
    let mut items = app.library.playlist_items(name);
    if shuffle {
        queue::shuffle(&mut items);
    }
    let Some(first) = items.first().cloned() else {
        return;
    };
    app.mark_playlist(name);
    if app.play(&first, items) {
        show_player();
    }
}

/// Writes a playlist to an M3U file the user picks, with absolute paths so it works anywhere.
fn export_playlist(app: &App, name: &str, file: &Path) {
    let mut text = String::from("#EXTM3U\n");
    for item in app.library.playlist_items(name) {
        text.push_str(&item.to_string_lossy());
        text.push('\n');
    }
    if let Err(e) = std::fs::write(file, text) {
        eprintln!("playlist: cannot export to {}: {e}", file.display());
    }
}

fn add_folder(section: Section) {
    let section = if section == Section::Music {
        Section::Music
    } else {
        Section::Videos
    };
    pick_folder(Picked::Folder(section));
}

/// Opens the New Playlist dialog.
fn create_playlist(app: &mut App) {
    open_dialog(app, Dialog::NewPlaylist { files: Vec::new() });
}

/// Opens a dialog, filling in what it needs from the library: Rename Playlist shows the
/// playlist's current thumbnail.
fn open_dialog(app: &App, dialog: Dialog) {
    let thumbnail = match &dialog {
        Dialog::RenamePlaylist(name) => app.library.playlist_thumbnail(name).map(Path::to_owned),
        _ => None,
    };
    UI.with_borrow_mut(|ui| {
        ui.open_dialog(dialog);
        ui.dialog_show_thumbnail(thumbnail);
    });
}

/// Does what the open dialog asked for.
fn apply_dialog(app: &mut App, hwnd: HWND, action: DialogAction) {
    // Library errors in words for the dialog's error line.
    let explain = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::AlreadyExists => "A playlist with this name already exists.".to_owned(),
        _ => format!("Can't save the playlist: {e}"),
    };
    match action {
        DialogAction::OpenAddress(kind, typed) => match net::normalize_url(&typed) {
            Err(e) => UI.with_borrow_mut(|ui| ui.dialog_error(e)),
            Ok(url) => {
                UI.with_borrow_mut(Ui::close_dialog);
                let name = app.library.address_name(kind, &url);
                app.library.add_address(kind, &url, &name);
                app.library_changed = true;
                UI.with_borrow_mut(|ui| ui.browse.stale = true);
                if kind == NetKind::Podcast {
                    UI.with_borrow_mut(|ui| {
                        ui.browse.go(Place::Podcast(url));
                        ui.show(Page::Library);
                    });
                } else {
                    let path = PathBuf::from(url);
                    if app.play(&path, vec![path.clone()]) {
                        show_player();
                    }
                }
            }
        },
        DialogAction::DownloadUpdate(release) => app.downloading = Some(update::download(&release)),
        DialogAction::ConnectGoogleDrive(typed) => {
            let client = if typed.is_empty() {
                app.cloud.configured_client().ok_or_else(|| {
                    "Paste your Google Cloud Desktop credentials.json or Client ID first.".to_owned()
                })
            } else {
                cloud::OAuthClient::parse_input(&typed)
            };
            match client.and_then(|c| app.cloud.start_auth(c)) {
                Ok(()) => {}
                Err(e) => UI.with_borrow_mut(|ui| ui.dialog_error(e)),
            }
        }
        DialogAction::CancelGoogleDriveAuth => app.cloud.cancel_auth(),
        DialogAction::DeletePlaylist(name) => {
            if let Err(e) = app.library.delete_playlist(&name) {
                eprintln!("library: cannot delete {name}: {e}");
            }
            // Leave the deleted playlist's page.
            UI.with_borrow_mut(|ui| {
                if ui.browse.place == Place::Playlist(name) {
                    ui.browse.go(Place::Playlists);
                }
                ui.browse.stale = true;
            });
        }
        DialogAction::CreateProfile(name) => match app.switch_profile(hwnd, &name, true) {
            Ok(()) => UI.with_borrow_mut(Ui::close_dialog),
            Err(e) => {
                let message = match e.kind() {
                    std::io::ErrorKind::AlreadyExists => e.to_string(),
                    _ => format!("Can't save the profile: {e}"),
                };
                UI.with_borrow_mut(|ui| ui.dialog_error(message));
            }
        },
        DialogAction::PickFiles => {
            pick_media_files(Picked::DialogFiles);
        }
        DialogAction::PickThumbnail => {
            let images = [(
                "Images",
                "*.png;*.jpg;*.jpeg;*.bmp;*.gif;*.webp;*.tif;*.tiff".to_owned(),
            )];
            pick(Picker::Files(images.to_vec(), false), Picked::Thumbnail);
        }
        DialogAction::CreatePlaylist {
            name,
            thumbnail,
            files,
        } => {
            if let Err(e) = app.library.create_playlist(&name) {
                UI.with_borrow_mut(|ui| ui.dialog_error(explain(e)));
                return;
            }
            for file in &files {
                if let Err(e) = app.library.add_to_playlist(&name, file) {
                    eprintln!("library: cannot add {file:?} to {name}: {e}");
                }
            }
            app.library
                .set_playlist_thumbnail(&name, thumbnail.as_deref());
            app.library_changed = true;
            app.save();
            UI.with_borrow_mut(|ui| {
                ui.close_dialog();
                ui.browse.stale = true;
            });
        }
        DialogAction::RenamePlaylist {
            from,
            to,
            thumbnail,
        } => {
            if let Err(e) = app.library.rename_playlist(&from, &to) {
                UI.with_borrow_mut(|ui| ui.dialog_error(explain(e)));
                return;
            }
            // The thumbnail moved with the playlist; only a new pick replaces it.
            if let Some(image) = thumbnail {
                app.library.set_playlist_thumbnail(&to, Some(&image));
            }
            app.library_changed = true;
            app.save();
            UI.with_borrow_mut(|ui| {
                ui.close_dialog();
                // The open playlist page follows its new name.
                if ui.browse.place == Place::Playlist(from) {
                    ui.browse.place = Place::Playlist(to);
                }
                ui.browse.stale = true;
            });
        }
        DialogAction::OpenLink(url) => {
            use windows::Win32::UI::Shell::ShellExecuteW;
            unsafe {
                ShellExecuteW(
                    Some(hwnd),
                    w!("open"),
                    &HSTRING::from(url),
                    None,
                    None,
                    SW_SHOWNORMAL,
                )
            };
        }
    }
    UI.with_borrow_mut(|ui| ui.dirty = true);
}

/// Properties of the file playing, else of the library file under the pointer.
fn show_properties(app: &App) {
    let path = app.session().map(|s| s.path.clone()).or_else(|| {
        UI.with_borrow(|ui| match ui.hover {
            Some(Hit::Entry(i)) => match ui.browse.entries.get(i) {
                Some(Entry::Media { path, .. }) => Some(path.clone()),
                _ => None,
            },
            _ => None,
        })
    });
    if let Some(path) = path {
        open_dialog(app, Dialog::Properties(path));
    }
}

/// The header's "+" on a playlist page: picks files and appends them.
fn add_files_to_playlist(_app: &mut App, _hwnd: HWND, name: &str) {
    pick_media_files(Picked::PlaylistFiles(name.to_owned()));
}

fn file_spec(exts: &[&str]) -> String {
    exts.iter()
        .map(|e| format!("*.{e}"))
        .collect::<Vec<_>>()
        .join(";")
}

/// The system file picker for video and audio files, several at once.
fn pick_media_files(then: Picked) {
    let (video, audio) = (
        file_spec(library::VIDEO_EXTS),
        file_spec(library::AUDIO_EXTS),
    );
    let filters = vec![
        ("Media files", format!("{video};{audio}")),
        ("Video files", video),
        ("Audio files", audio),
        ("All files", "*.*".to_owned()),
    ];
    pick(Picker::Files(filters, true), then);
}

/// "16:9" or "2.39:1" as a whole-number ratio; None for "Default".
fn ratio(label: Option<&str>) -> Option<(u32, u32)> {
    let (w, h) = label?.split_once(':')?;
    let (w, h): (f64, f64) = (w.parse().ok()?, h.parse().ok()?);
    Some(((w * 100.0).round() as u32, (h * 100.0).round() as u32))
}

/// The system file picker, for loading a subtitle file by hand.
fn pick_subtitle_file(then: Picked) {
    let filters = vec![
        (
            "Subtitles",
            "*.srt;*.ass;*.ssa;*.vtt;*.sub;*.idx;*.smi;*.sami;*.sup".to_owned(),
        ),
        ("All files", "*.*".to_owned()),
    ];
    pick(Picker::Files(filters, false), then);
}

/// The system folder picker.
fn pick_folder(then: Picked) {
    pick(Picker::Folder, then);
}

/// A system file picker to show: files with (name, "*.a;*.b") filters, one or several, a
/// folder, or the Save dialog for an M3U file named so at first.
enum Picker {
    Files(Vec<(&'static str, String)>, bool),
    Folder,
    Save(String),
}

/// What the files picked are for. Pickers are modal, and one run inside a pass would hold the
/// render loop up until it closed, so a pass only asks for one (`pick`); `run_frames` shows it
/// between passes, while `modal_frame` keeps the video and the interface going, and the next
/// pass does this with the answer (`use_picked`).
enum Picked {
    /// Shown on the open file.
    SubtitleFile,
    /// Played as the open file's audio track.
    AudioFile,
    /// Shown on this file, played first if it isn't open.
    SubtitleFor(PathBuf),
    QueueFiles,
    OpenFiles,
    /// Played in a new tab.
    NewTab,
    OpenFolder,
    /// A DVD or Blu-ray folder or image.
    Disc,
    /// The welcome's media folder.
    OnboardingFolder,
    /// For the New Playlist dialog's list.
    DialogFiles,
    /// The playlist dialog's picture.
    Thumbnail,
    /// A library folder for the section.
    Folder(Section),
    /// Appended to the playlist.
    PlaylistFiles(String),
    /// Where the playlist is exported to.
    ExportPlaylist(String),
}

thread_local! {
    /// The picker a pass asked for; the first one asked wins.
    static PICK: RefCell<Option<(Picker, Picked)>> = const { RefCell::new(None) };
    /// Pickers' answers, for the next pass. Cancelled ones leave nothing.
    static PICKED: RefCell<Vec<(Picked, Vec<PathBuf>)>> = const { RefCell::new(Vec::new()) };
}

/// Asks for `picker`, to do `then` with its answer.
fn pick(picker: Picker, then: Picked) {
    PICK.with_borrow_mut(|p| {
        if p.is_none() {
            *p = Some((picker, then));
        }
    });
}

/// Shows the picker the last pass asked for, if any. Modal: AppKit runs its own loop until it
/// closes, and the modal timer runs passes meanwhile.
fn run_picker() {
    let Some((picker, then)) = PICK.take() else {
        return;
    };
    let hwnd = PICKER_OWNER.get();
    unsafe {
        _ = SetTimer(Some(hwnd), MODAL_TIMER, 16, None);
    }
    let paths = match picker {
        Picker::Files(filters, multiple) => {
            native_pick_files(PICKER_OWNER.get(), &filters, multiple)
        }
        Picker::Folder => native_pick_folder(PICKER_OWNER.get()).into_iter().collect(),
        Picker::Save(name) => native_pick_save_file(PICKER_OWNER.get(), &name)
            .into_iter()
            .collect(),
    };
    unsafe {
        _ = KillTimer(Some(hwnd), MODAL_TIMER);
    }
    if !paths.is_empty() {
        PICKED.with_borrow_mut(|p| p.push((then, paths)));
    }
}

/// Does what the files were picked for; `paths` holds at least one.
fn use_picked(app: &mut App, then: Picked, mut paths: Vec<PathBuf>) {
    let first = paths[0].clone();
    match then {
        Picked::SubtitleFile => app.tab_mut().show_subtitle_file(first),
        Picked::AudioFile => add_audio_track(app, &first),
        Picked::SubtitleFor(media) => add_subtitle_to(app, &media, first),
        Picked::QueueFiles => app.add_to_queue(paths),
        Picked::OpenFiles => {
            if app.play(&first, paths) {
                show_player();
            }
        }
        Picked::NewTab => {
            if app.in_new_tab(|app| app.play(&first, paths)) {
                show_player();
            }
        }
        Picked::OpenFolder => {
            let queue = app.library.media_in(&Place::Folder(Section::Videos, first));
            if let Some(first) = queue.first().cloned()
                && app.play(&first, queue)
            {
                show_player();
            }
        }
        Picked::Disc => open_disc(app, &first),
        Picked::OnboardingFolder => {
            app.library.add_root(Section::Videos, first);
            app.library_changed = true;
            app.save();
            let folder = videos_folder(&app.library);
            UI.with_borrow_mut(|ui| {
                ui.browse.stale = true;
                ui.onboarding_folder(folder);
            });
        }
        Picked::DialogFiles => UI.with_borrow_mut(|ui| ui.dialog_add_files(paths)),
        Picked::Thumbnail => {
            let image = paths.pop();
            UI.with_borrow_mut(|ui| ui.dialog_set_thumbnail(image));
        }
        Picked::Folder(section) => {
            app.library.add_root(section, first);
            app.library_changed = true;
            app.save();
            UI.with_borrow_mut(|ui| ui.browse.stale = true);
        }
        Picked::PlaylistFiles(name) => {
            for file in paths {
                if let Err(e) = app.library.add_to_playlist(&name, &file) {
                    eprintln!("library: cannot add {file:?} to {name}: {e}");
                }
            }
            UI.with_borrow_mut(|ui| ui.browse.stale = true);
        }
        Picked::ExportPlaylist(name) => export_playlist(app, &name, &first),
    }
    UI.with_borrow_mut(|ui| ui.dirty = true);
}

fn native_pick_files(hwnd: HWND, filters: &[(&str, String)], multiple: bool) -> Vec<PathBuf> {
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::FOS_ALLOWMULTISELECT;
    // The filter strings must outlive the dialog.
    let strings: Vec<(HSTRING, HSTRING)> = filters
        .iter()
        .map(|(name, spec)| (HSTRING::from(*name), HSTRING::from(spec.as_str())))
        .collect();
    let specs: Vec<COMDLG_FILTERSPEC> = strings
        .iter()
        .map(|(name, spec)| COMDLG_FILTERSPEC {
            pszName: windows::core::PCWSTR(name.as_ptr()),
            pszSpec: windows::core::PCWSTR(spec.as_ptr()),
        })
        .collect();
    let picked = || -> Option<Vec<PathBuf>> {
        unsafe {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            dialog.SetFileTypes(&specs).ok()?;
            let mut options = dialog.GetOptions().ok()? | FOS_FORCEFILESYSTEM;
            if multiple {
                options |= FOS_ALLOWMULTISELECT;
            }
            dialog.SetOptions(options).ok()?;
            dialog.Show(Some(hwnd)).ok()?; // fails when cancelled
            let items = dialog.GetResults().ok()?;
            let mut paths = Vec::new();
            for i in 0..items.GetCount().ok()? {
                let Ok(name) = items
                    .GetItemAt(i)
                    .and_then(|item| item.GetDisplayName(SIGDN_FILESYSPATH))
                else {
                    continue;
                };
                if let Ok(path) = name.to_string() {
                    paths.push(PathBuf::from(path));
                }
                CoTaskMemFree(Some(name.0 as _));
            }
            Some(paths)
        }
    };
    picked().unwrap_or_default()
}

fn native_pick_save_file(hwnd: HWND, name: &str) -> Option<PathBuf> {
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    let filters = [COMDLG_FILTERSPEC {
        pszName: w!("M3U playlist"),
        pszSpec: w!("*.m3u"),
    }];
    unsafe {
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dialog.SetFileTypes(&filters).ok()?;
        dialog.SetDefaultExtension(w!("m3u")).ok()?;
        dialog.SetFileName(&HSTRING::from(name)).ok()?;
        dialog
            .SetOptions(dialog.GetOptions().ok()? | FOS_OVERWRITEPROMPT | FOS_FORCEFILESYSTEM)
            .ok()?;
        dialog.Show(Some(hwnd)).ok()?; // fails when cancelled
        let name = dialog
            .GetResult()
            .ok()?
            .GetDisplayName(SIGDN_FILESYSPATH)
            .ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as _));
        path
    }
}

fn native_pick_folder(hwnd: HWND) -> Option<PathBuf> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dialog
            .SetOptions(dialog.GetOptions().ok()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        dialog.Show(Some(hwnd)).ok()?; // fails when cancelled
        let name = dialog
            .GetResult()
            .ok()?
            .GetDisplayName(SIGDN_FILESYSPATH)
            .ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as _));
        path
    }
}

/// Creates the window hidden; `run` shows it once the renderer is ready. The window draws its own
/// title bar, so the system frame is removed in WM_NCCALCSIZE while DWM keeps the shadow,
/// rounded corners, snapping and minimize/maximize animations.
/// The window's own title, for the taskbar and Alt+Tab: the file playing, then the app.
fn window_title(session: Option<&Session>) -> String {
    match session {
        // A stream's own name: its address could carry a user name and password.
        Some(s) if net::is_address(&s.path) => format!("{} - wushang", s.title),
        Some(s) => match s.path.file_name() {
            Some(name) => format!("{} - wushang", name.to_string_lossy()),
            None => "wushang".to_owned(),
        },
        None => "wushang".to_owned(),
    }
}

/// `WM_COPYDATA` tag identifying a batch of files forwarded from another wushang launch.
const COPYDATA_OPEN: usize = 0x5755_5348;
/// Upper bound on a forwarded path batch (in bytes), keeping a malformed message bounded.
const MAX_COPYDATA_BYTES: usize = 1 << 20;

/// The Win32 window class for this instance's data directory. Normal runs use `"wushang"`;
/// runs with a custom `WUSHANG_HOME` get a distinct class so tests and separate profiles never
/// forward files into another instance's window.
fn window_class() -> String {
    window_class_for(std::env::var_os("WUSHANG_HOME").as_deref())
}

fn window_class_for(home: Option<&std::ffi::OsStr>) -> String {
    let Some(home) = home.filter(|s| !s.is_empty()) else {
        return "wushang".to_owned();
    };
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in home.as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("wushang-{hash:016x}")
}

/// Resolves relative file paths against the caller's working directory before forwarding them to
/// a running window, which may have started elsewhere; stream/disc/capture addresses stay as is.
fn resolve_cli_paths(paths: &[PathBuf], cwd: Option<&Path>) -> Vec<PathBuf> {
    paths
        .iter()
        .map(|p| {
            if net::is_address(p) || p.is_absolute() {
                p.clone()
            } else if let Some(cwd) = cwd {
                cwd.join(p)
            } else {
                p.clone()
            }
        })
        .collect()
}

/// Encodes paths as UTF-16 code units separated by NUL for `WM_COPYDATA`.
fn encode_open_paths(paths: &[PathBuf]) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut out = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        if i > 0 {
            out.push(0);
        }
        out.extend(path.as_os_str().encode_wide());
    }
    out
}

/// Decodes NUL-separated UTF-16 paths from `WM_COPYDATA`.
fn decode_open_paths(words: &[u16]) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    words
        .split(|&w| w == 0)
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(std::ffi::OsString::from_wide(s)))
        .collect()
}

/// Reads a validated `COPYDATA_OPEN` payload from `data`.
fn decode_copydata(data: &COPYDATASTRUCT) -> Vec<PathBuf> {
    let bytes = data.cbData as usize;
    if data.dwData != COPYDATA_OPEN
        || bytes == 0
        || bytes > MAX_COPYDATA_BYTES
        || !bytes.is_multiple_of(size_of::<u16>())
        || data.lpData.is_null()
    {
        return Vec::new();
    }
    let count = bytes / size_of::<u16>();
    let mut words = vec![0u16; count];
    unsafe {
        std::ptr::copy_nonoverlapping(
            data.lpData as *const u8,
            words.as_mut_ptr() as *mut u8,
            bytes,
        );
    }
    decode_open_paths(&words)
}

/// Hands `paths` to an already-running wushang window for the same `WUSHANG_HOME`, returning true
/// when that window accepted them so this process can exit.
fn forward_to_running(paths: &[PathBuf]) -> bool {
    let class = HSTRING::from(window_class());
    let Ok(hwnd) = (unsafe { FindWindowW(&class, None) }) else {
        return false;
    };
    let cwd = std::env::current_dir().ok();
    let resolved = resolve_cli_paths(paths, cwd.as_deref());
    let words = encode_open_paths(&resolved);
    let bytes = words.len() * size_of::<u16>();
    if bytes == 0 || bytes > MAX_COPYDATA_BYTES {
        return false;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != 0 {
        unsafe { _ = AllowSetForegroundWindow(pid) };
    }
    let data = COPYDATASTRUCT {
        dwData: COPYDATA_OPEN,
        cbData: bytes as u32,
        lpData: words.as_ptr() as *mut _,
    };
    let mut result = 0usize;
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&data as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG,
            5_000,
            Some(&mut result),
        )
    };
    sent.0 != 0 && result != 0
}

fn create_window(title: &str, (video_w, video_h): (u32, u32)) -> windows::core::Result<HWND> {
    unsafe {
        // Without this Windows bitmap-scales the window on high-DPI screens and blurs everything.
        _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        let class_name = HSTRING::from(window_class());
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            // The taskbar and Alt+Tab icon: group 1 from build.rs, at the screen's size.
            hIcon: LoadIconW(Some(instance.into()), PCWSTR(1 as _)).unwrap_or_default(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&class);

        // Open with the video at its own size, shrunk to fit 80% of the screen, plus the bars.
        let scale = GetDpiForSystem() as f64 / 96.0;
        let screen_w = f64::from(GetSystemMetrics(SM_CXSCREEN)) * 0.8;
        let screen_h = f64::from(GetSystemMetrics(SM_CYSCREEN)) * 0.8;
        let (chrome_w, chrome_h) = (20.0 * scale, 95.0 * scale);
        let fit = ((screen_w - chrome_w) / f64::from(video_w))
            .min((screen_h - chrome_h) / f64::from(video_h))
            .min(1.0);
        let width =
            ((f64::from(video_w) * fit + chrome_w) as i32).max((MIN_SIZE.0 * scale as f32) as i32);
        let height =
            ((f64::from(video_h) * fit + chrome_h) as i32).max((MIN_SIZE.1 * scale as f32) as i32);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            &class_name,
            &HSTRING::from(title),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            width,
            height,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let margins = MARGINS {
            cxLeftWidth: 0,
            cxRightWidth: 0,
            cyTopHeight: 1,
            cyBottomHeight: 0,
        };
        _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        set_corners(hwnd, DWMWCP_ROUND);
        // Re-run WM_NCCALCSIZE now that the window procedure removes the frame.
        _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            // NOACTIVATE: activating here would steal focus from a minimized, unfocused launch.
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        Ok(hwnd)
    }
}

/// Puts the window where it was when wushang last closed, if Settings remember it and that spot
/// is still on a screen. Returns whether it was maximized.
fn restore_placement(hwnd: HWND, p: &Prefs) -> bool {
    let Some(([x, y, w, h], maximized)) = p.window.filter(|_| p.remember_window) else {
        return false;
    };
    let rect = RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    if unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) }.is_invalid() {
        return false;
    }
    let placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        showCmd: SW_HIDE.0 as u32,
        rcNormalPosition: rect,
        ..Default::default()
    };
    unsafe { _ = SetWindowPlacement(hwnd, &placement) };
    maximized
}

/// Keeps the window's restored rect and maximized state for next time, as it closes.
fn remember_placement(hwnd: HWND) {
    // In fullscreen or the mini player, the placement to come back to is the one saved on the
    // way in.
    let saved = WINDOWED.lock().unwrap().as_ref().map(|(_, p)| *p);
    let saved = saved.or(*MINI.lock().unwrap());
    let placement = saved.or_else(|| {
        let mut p = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        unsafe { GetWindowPlacement(hwnd, &mut p) }.ok().map(|()| p)
    });
    if let Some(p) = placement {
        let r = p.rcNormalPosition;
        let maximized = p.showCmd == SW_SHOWMAXIMIZED.0 as u32
            || (p.showCmd == SW_SHOWMINIMIZED.0 as u32 && p.flags.contains(WPF_RESTORETOMAXIMIZED));
        let rect = [r.left, r.top, r.right - r.left, r.bottom - r.top];
        PREFS.with_borrow_mut(|prefs| prefs.window = Some((rect, maximized)));
    }
}

/// Whether the launcher asked for a minimized window (a "Run: Minimized" shortcut, or a script
/// that starts us without focus).
fn launched_minimized() -> bool {
    let mut info = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    unsafe { GetStartupInfoW(&mut info) };
    let minimized = [SW_MINIMIZE, SW_SHOWMINIMIZED, SW_SHOWMINNOACTIVE];
    info.dwFlags.contains(STARTF_USESHOWWINDOW)
        && minimized.iter().any(|s| s.0 as u16 == info.wShowWindow)
}

/// Handles pending window messages. Returns false once the window is gone.
fn pump_messages() -> bool {
    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                return false;
            }
            _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    true
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT::default();
    unsafe { _ = GetClientRect(hwnd, &mut r) };
    ((r.right - r.left) as u32, (r.bottom - r.top) as u32)
}

/// Client-area pixels to the layout's DIPs.
fn to_dips(hwnd: HWND, x: i32, y: i32) -> (f32, f32) {
    let scale = 96.0 / unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
    (x as f32 * scale, y as f32 * scale)
}

fn mouse_position(lparam: LPARAM) -> (i32, i32) {
    (
        i32::from(lparam.0 as u16 as i16),
        i32::from((lparam.0 >> 16) as u16 as i16),
    )
}

fn is_fullscreen() -> bool {
    WINDOWED.lock().unwrap().is_some()
}

/// Thickness of the frame Windows hangs off-screen around a maximized window.
fn frame_thickness(hwnd: HWND) -> i32 {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        GetSystemMetricsForDpi(SM_CXFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

fn track_leave(hwnd: HWND, nonclient: bool) {
    let flags = if nonclient {
        TME_LEAVE | TME_NONCLIENT
    } else {
        TME_LEAVE
    };
    let mut track = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: flags,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe { _ = TrackMouseEvent(&mut track) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(shared) = SHARED.lock().unwrap().clone() else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    let shared = &*shared;
    match msg {
        WM_NCCALCSIZE if wparam.0 != 0 => {
            // The client area covers the whole window. Maximized windows hang their frame off the
            // monitor, so pull the client back in by that much.
            if unsafe { IsZoomed(hwnd) }.as_bool() && !is_fullscreen() {
                let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
                let inset = frame_thickness(hwnd);
                let r = &mut params.rgrc[0];
                (r.left, r.top, r.right, r.bottom) = (
                    r.left + inset,
                    r.top + inset,
                    r.right - inset,
                    r.bottom - inset,
                );
            }
            return LRESULT(0);
        }
        WM_NCHITTEST => return LRESULT(nc_hit_test(hwnd, lparam) as isize),
        // Double-clicking the mini player's body would maximize it.
        WM_NCLBUTTONDBLCLK if is_mini() => return LRESULT(0),
        WM_GETMINMAXINFO => {
            let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
            // Narrower than this and the control bar's seek bar has no room left.
            let min = if is_mini() {
                let queue = if MINI_QUEUE.get() {
                    ui::mini::QUEUE_H
                } else {
                    0.0
                };
                (ui::mini::W, ui::mini::H + queue)
            } else {
                MIN_SIZE
            };
            info.ptMinTrackSize.x = (min.0 * scale) as i32;
            info.ptMinTrackSize.y = (min.1 * scale) as i32;
        }
        WM_DPICHANGED => {
            let r = unsafe { &*(lparam.0 as *const RECT) };
            unsafe {
                _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
        }
        WM_SIZE => {
            RESIZED.store(true, Relaxed);
            // The mini player keeps the size it is dragged to, queue apart.
            if is_mini() {
                let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
                let (w, h) = client_size(hwnd);
                let queue = if MINI_QUEUE.get() {
                    ui::mini::QUEUE_H
                } else {
                    0.0
                };
                MINI_CARD.set((
                    (w as f32 / scale).max(ui::mini::W),
                    (h as f32 / scale - queue).max(ui::mini::H),
                ));
            }
        }
        // The render loop can't run while Windows moves or sizes the window; a timer stands in.
        WM_ENTERSIZEMOVE => unsafe { _ = SetTimer(Some(hwnd), MODAL_TIMER, 1, None) },
        WM_EXITSIZEMOVE => {
            unsafe { _ = KillTimer(Some(hwnd), MODAL_TIMER) };
            DISPLAY_CHANGED.store(true, Relaxed);
        }
        WM_DISPLAYCHANGE => DISPLAY_CHANGED.store(true, Relaxed),
        WM_TIMER if wparam.0 == MODAL_TIMER => modal_frame(),
        // Windows switched between light and dark apps.
        WM_SETTINGCHANGE => {
            DISPLAY_CHANGED.store(true, Relaxed);
            if prefs().theme == 2 {
                ui::theme::set(theme_of(&prefs()));
                UI.with_borrow_mut(|ui| ui.dirty = true);
            }
        }
        WM_MOUSEMOVE | WM_NCMOUSEMOVE => {
            let (mut x, mut y) = mouse_position(lparam);
            if msg == WM_NCMOUSEMOVE {
                // Non-client messages carry screen coordinates.
                let mut p = windows::Win32::Foundation::POINT { x, y };
                unsafe { _ = ScreenToClient(hwnd, &mut p) };
                (x, y) = (p.x, p.y);
            }
            track_leave(hwnd, msg == WM_NCMOUSEMOVE);
            let (x, y) = to_dips(hwnd, x, y);
            let action = UI.with_borrow_mut(|ui| ui.on_move(x, y));
            act(hwnd, shared, action);
        }
        WM_MOUSELEAVE | WM_NCMOUSELEAVE => UI.with_borrow_mut(Ui::on_leave),
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let (x, y) = mouse_position(lparam);
            let (x, y) = to_dips(hwnd, x, y);
            let on_video = UI.with_borrow(|ui| ui.layout.hit(x, y)) == Some(Hit::Video);
            let (click, double) = PREFS.with_borrow(|p| (p.click, p.double_click));
            if msg == WM_LBUTTONDBLCLK && on_video && double == 0 {
                // The first click of the two paused or played; put that back.
                if click == 1 {
                    shared.toggle_pause();
                }
                toggle_fullscreen(hwnd);
            } else {
                unsafe { SetCapture(hwnd) };
                let action = UI.with_borrow_mut(|ui| ui.on_down(x, y));
                act(hwnd, shared, action);
            }
        }
        WM_LBUTTONUP => {
            unsafe { _ = ReleaseCapture() };
            let (x, y) = mouse_position(lparam);
            let (x, y) = to_dips(hwnd, x, y);
            let action = UI.with_borrow_mut(|ui| ui.on_up(x, y));
            act(hwnd, shared, action);
        }
        WM_RBUTTONUP => {
            let (x, y) = mouse_position(lparam);
            let (x, y) = to_dips(hwnd, x, y);
            let action = UI.with_borrow_mut(|ui| ui.on_right(x, y));
            act(hwnd, shared, action);
        }
        WM_MOUSEWHEEL => {
            let notches = f32::from((wparam.0 >> 16) as u16 as i16) / WHEEL_DELTA as f32;
            // The wheel scrolls the popups, the library and the sidebar panel, and sets the volume.
            // Its position comes in screen coordinates.
            let (sx, sy) = mouse_position(lparam);
            let mut p = windows::Win32::Foundation::POINT { x: sx, y: sy };
            unsafe { _ = ScreenToClient(hwnd, &mut p) };
            let (x, y) = to_dips(hwnd, p.x, p.y);
            if UI.with_borrow(|ui| ui.dialog.is_some()) {
                UI.with_borrow_mut(|ui| ui.scroll_dialog(notches));
            } else if UI.with_borrow(|ui| ui.preferences.is_some()) {
                UI.with_borrow_mut(|ui| ui.scroll_preferences(x, y, notches));
            } else if UI.with_borrow(|ui| ui.menu.is_open()) {
                // An open menu takes the wheel, so nothing scrolls away under it.
                if UI.with_borrow(|ui| ui.over_menu(x, y)) {
                    UI.with_borrow_mut(|ui| ui.scroll_menu(x, y, -60.0 * notches));
                }
            } else if UI.with_borrow(|ui| ui.over_panel(x, y)) {
                UI.with_borrow_mut(|ui| ui.scroll_panel(x, y, -60.0 * notches));
            } else if UI.with_borrow(|ui| ui.page == Page::Library || ui.over_overlay()) {
                UI.with_borrow_mut(|ui| ui.scroll(-120.0 * notches));
            } else {
                // Over the video: volume, seeking or nothing, per Settings.
                let (wheel, reverse, skip) =
                    PREFS.with_borrow(|p| (p.wheel, p.reverse_wheel, p.skip[1]));
                let notches = if reverse { -notches } else { notches };
                match wheel {
                    0 => act(
                        hwnd,
                        shared,
                        Some(Action::SetVolume(shared.volume() + 0.05 * notches)),
                    ),
                    1 => shared.seek_by(f64::from(notches) * f64::from(skip)),
                    _ => {}
                }
            }
        }
        WM_COPYDATA => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
            let paths = decode_copydata(data);
            if paths.is_empty() {
                return LRESULT(0);
            }
            OPEN_PLAY.lock().unwrap().push(paths);
            unsafe {
                if IsIconic(hwnd).as_bool() {
                    _ = ShowWindow(hwnd, SW_RESTORE);
                }
                _ = SetForegroundWindow(hwnd);
            }
            return LRESULT(1);
        }
        WM_DROPFILES => {
            let drop = HDROP(wparam.0 as _);
            let mut name = [0u16; 32_768];
            // The New Playlist dialog takes every dropped file into its list.
            if UI.with_borrow(Ui::dialog_takes_files) {
                let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
                let files = (0..count)
                    .filter_map(|i| {
                        let len = unsafe { DragQueryFileW(drop, i, Some(&mut name)) } as usize;
                        (len > 0).then(|| PathBuf::from(String::from_utf16_lossy(&name[..len])))
                    })
                    .collect();
                unsafe { DragFinish(drop) };
                UI.with_borrow_mut(|ui| {
                    ui.dialog_add_files(files);
                    ui.dirty = true;
                });
                return LRESULT(0);
            }
            let len = unsafe { DragQueryFileW(drop, 0, Some(&mut name)) } as usize;
            unsafe { DragFinish(drop) };
            if len > 0 {
                *OPEN.lock().unwrap() = Some(PathBuf::from(String::from_utf16_lossy(&name[..len])));
            }
        }
        WM_SETCURSOR => {
            // Hide the pointer over the video while the bars are hidden, like VLC.
            let over_client = (lparam.0 & 0xFFFF) as u32 == HTCLIENT;
            let hidden = UI.with_borrow(|ui| {
                ui.page == Page::Player && !ui.layout.bars && ui.hover == Some(Hit::Video)
            });
            if over_client && hidden {
                unsafe { SetCursor(None) };
                return LRESULT(1);
            }
            if over_client && let Some(cursor) = UI.with_borrow(Ui::dialog_cursor) {
                unsafe { SetCursor(LoadCursorW(None, cursor).ok()) };
                return LRESULT(1);
            }
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        WM_CHAR => {
            // Typing goes to the library's search box while it has focus.
            let c = wparam.0 as u32;
            // An open dialog takes typing before the search box, then the Settings window.
            if UI.with_borrow_mut(|ui| ui.dialog_char(c) || ui.preferences_char(c)) {
                return LRESULT(0);
            }
            UI.with_borrow_mut(|ui| {
                if ui.search_focused() && ui.browse.search_char(c) {
                    ui.relayout = true;
                }
            });
        }
        WM_KEYDOWN => {
            on_key(hwnd, shared, VIRTUAL_KEY(wparam.0 as u16));
            UI.with_borrow_mut(|ui| {
                ui.wake();
                ui.dirty = true;
            });
        }
        // Alt + Left/Right is the very short skip; other Alt keys (Alt+F4, the window menu)
        // stay Windows'.
        WM_SYSKEYDOWN
            if matches!(VIRTUAL_KEY(wparam.0 as u16), VK_LEFT | VK_RIGHT)
                && UI.with_borrow(|ui| {
                    ui.dialog.is_none() && ui.preferences.is_none() && !ui.menu.is_open()
                }) =>
        {
            let skip = f64::from(PREFS.with_borrow(|p| p.skip[0]));
            let back = VIRTUAL_KEY(wparam.0 as u16) == VK_LEFT;
            shared.seek_by(if back { -skip } else { skip });
            UI.with_borrow_mut(|ui| {
                ui.wake();
                ui.dirty = true;
            });
        }
        // The swap chain covers the whole client area; erasing first only causes flicker.
        WM_ERASEBKGND => return LRESULT(1),
        WM_DESTROY => {
            remember_placement(hwnd);
            shared.quit.store(true, Relaxed);
            unsafe { PostQuitMessage(0) };
        }
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}

/// Resize edges, the draggable title bar, and everything else as client area.
fn nc_hit_test(hwnd: HWND, lparam: LPARAM) -> u32 {
    let (sx, sy) = mouse_position(lparam);
    let mut p = windows::Win32::Foundation::POINT { x: sx, y: sy };
    unsafe { _ = ScreenToClient(hwnd, &mut p) };
    let (w, h) = client_size(hwnd);
    let (w, h) = (w as i32, h as i32);
    let resizable = !is_fullscreen() && !unsafe { IsZoomed(hwnd) }.as_bool();
    if resizable {
        let edge = (6.0 * unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0) as i32;
        let (left, right, top, bottom) = (p.x < edge, p.x >= w - edge, p.y < edge, p.y >= h - edge);
        match (left, right, top, bottom) {
            (true, _, true, _) => return HTTOPLEFT,
            (_, true, true, _) => return HTTOPRIGHT,
            (true, _, _, true) => return HTBOTTOMLEFT,
            (_, true, _, true) => return HTBOTTOMRIGHT,
            (true, ..) => return HTLEFT,
            (_, true, ..) => return HTRIGHT,
            (_, _, true, _) => return HTTOP,
            (.., true) => return HTBOTTOM,
            _ => {}
        }
    }
    let (x, y) = to_dips(hwnd, p.x, p.y);
    let hit = UI.with_borrow(|ui| ui.layout.hit(x, y));
    if hit == Some(Hit::Caption) && !is_fullscreen() {
        HTCAPTION
    } else {
        HTCLIENT
    }
}

/// Whether menu action `a` changes which tab is on screen.
fn switches_tab(a: &MenuAction) -> bool {
    matches!(
        a,
        MenuAction::CloseTab
            | MenuAction::NextTab
            | MenuAction::PreviousTab
            | MenuAction::SelectTab(_)
            | MenuAction::PlayInNewTab(_)
    )
}

fn act(hwnd: HWND, shared: &Shared, action: Option<Action>) {
    let Some(action) = action else { return };
    UI.with_borrow_mut(|ui| {
        ui.dirty = true;
        // A click anywhere else takes focus from an empty search box.
        if ui.browse.searching
            && ui.browse.search.text.is_empty()
            && !matches!(action, Action::Click(Hit::Search))
        {
            ui.browse.searching = false;
        }
    });
    match action {
        Action::Click(Hit::Play) => shared.toggle_pause(),
        Action::Click(Hit::Speaker) => shared.toggle_mute(),
        Action::Click(Hit::Duration) => PREFS.with_borrow_mut(|p| p.time_left = !p.time_left),
        Action::Click(Hit::Minimize) => unsafe { _ = ShowWindow(hwnd, SW_MINIMIZE) },
        Action::Click(Hit::Maximize) => {
            let zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
            unsafe { _ = ShowWindow(hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE }) };
        }
        Action::Click(Hit::Fullscreen) => toggle_fullscreen(hwnd),
        Action::Click(Hit::Close) => unsafe { _ = DestroyWindow(hwnd) },
        Action::Click(Hit::Search) => UI.with_borrow_mut(|ui| {
            // The panel has no search field; its magnifier opens the library's.
            ui.overlay = false;
            ui.show(Page::Library);
            ui.browse.searching = true;
        }),
        Action::Click(Hit::OpenLibrary) => UI.with_borrow_mut(|ui| {
            ui.overlay = false;
            ui.show(Page::Library);
        }),
        // A click on the video closes the panel, or else plays or pauses if Settings say so.
        Action::Click(Hit::Video) => {
            let closed = UI.with_borrow_mut(|ui| {
                let open = ui.overlay;
                if open {
                    ui.overlay = false;
                    ui.browse.scroll = 0.0;
                }
                open
            });
            if !closed && PREFS.with_borrow(|p| p.click == 1) {
                shared.toggle_pause();
            }
        }
        // The panel is always a list.
        Action::Click(Hit::ViewMode) if UI.with_borrow(|ui| ui.page == Page::Player) => {}
        Action::Click(Hit::ViewMode) => UI.with_borrow_mut(|ui| {
            ui.browse.grid = !ui.browse.grid;
            ui.browse.scroll = 0.0;
            ui.relayout = true;
        }),
        // The menus, audio, subtitle, settings and playlist panels arrive in later stages.
        Action::Click(Hit::Sidebar) => UI.with_borrow_mut(|ui| {
            ui.overlay = !ui.overlay;
            ui.browse.scroll = 0.0;
        }),
        Action::Click(
            hit @ (Hit::Nav(_)
            | Hit::AddItem
            | Hit::AddHere
            | Hit::Back
            | Hit::Forward
            | Hit::Crumb(_)
            | Hit::Entry(_)
            | Hit::Card
            | Hit::MiniClose
            | Hit::MiniExpand
            | Hit::Tool(_)
            | Hit::Folder
            | Hit::Next
            | Hit::Previous
            | Hit::Tab(_)
            | Hit::CloseTab(_)
            | Hit::NewTab),
        ) => {
            PENDING.with_borrow_mut(|p| p.push(hit));
            // The events queued behind a switch wait for it, so keys go to the tab now shown.
            if matches!(hit, Hit::Tab(_) | Hit::CloseTab(_)) {
                unsafe {
                    _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
                };
            }
        }
        Action::Click(_) => {}
        Action::SeekTo(fraction) => {
            shared.seek_to(fraction * f64::from_bits(DURATION.load(Relaxed)))
        }
        Action::SetVolume(volume) => shared.set_volume(volume),
        Action::Panel(a) => PANEL_ACTIONS.with_borrow_mut(|p| p.push(a)),
        Action::Queue(a) => QUEUE_ACTIONS.with_borrow_mut(|q| q.push(a)),
        Action::Menu(a) => {
            let switch = switches_tab(&a);
            MENU_ACTIONS.with_borrow_mut(|m| m.push(a));
            if switch {
                unsafe {
                    _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
                };
            }
        }
        Action::OpenMenu(hit, x, y) => MENU_REQUESTS.with_borrow_mut(|m| m.push((hit, x, y))),
        Action::Dialog(a) => DIALOG_ACTIONS.with_borrow_mut(|p| p.push(a)),
        Action::Preferences(a) => PREFS_ACTIONS.with_borrow_mut(|p| p.push(a)),
        Action::Onboarding(a) => ONBOARDING_ACTIONS.with_borrow_mut(|o| o.push(a)),
        Action::SaveToolbar(t) => {
            if let Err(e) = t.save(&Library::default_dir()) {
                eprintln!("toolbar: cannot save ({e})");
            }
            UI.with_borrow_mut(|ui| {
                ui.toolbar = t;
                ui.relayout = true;
            });
        }
    }
}

/// A click on one of the bar items Customize Player adds.
fn use_tool(app: &mut App, hwnd: HWND, item: ui::ToolItem) {
    use ui::ToolItem as T;
    let queue = |a| QUEUE_ACTIONS.with_borrow_mut(|q| q.push(a));
    let queue_tab = |tab| {
        UI.with_borrow_mut(|ui| {
            ui.queue.tab = tab;
            ui.queue.scroll = 0.0;
            if !ui.queue.open {
                ui.toggle_queue();
            }
            ui.relayout = true;
        })
    };
    match item {
        T::Forward10 => app.tab().shared.seek_by(10.0),
        T::Back10 => app.tab().shared.seek_by(-10.0),
        T::Forward15 => app.tab().shared.seek_by(15.0),
        T::Back15 => app.tab().shared.seek_by(-15.0),
        T::Replay => app.tab().shared.seek_to(0.0),
        T::Stop => app.stop(app.active),
        T::Repeat => queue(QueueAction::CycleRepeat),
        T::Shuffle => queue(QueueAction::ToggleShuffle),
        T::Bookmark => queue(QueueAction::AddBookmark),
        T::Chapters => queue_tab(ui::queue::Tab::Chapters),
        T::Bookmarks => queue_tab(ui::queue::Tab::Bookmarks),
        T::MiniPlayer => MINI_REQUEST.set(Some(None)),
        T::Zoom => {
            let zoom = (app.tab().zoom + 1) % 3;
            PANEL_ACTIONS.with_borrow_mut(|p| p.push(PanelAction::SetZoom(zoom)))
        }
        T::Hdr => {
            let on = PREFS.with_borrow(|p| p.hdr);
            PANEL_ACTIONS.with_borrow_mut(|p| p.push(PanelAction::SetHdr(!on)))
        }
        // The speed slider is on the settings popup's Playback tab.
        T::Speed => UI.with_borrow_mut(|ui| {
            ui.show_settings_popup(Panel::Settings(ui::panels::SettingsTab::Playback));
        }),
        T::Quit => unsafe { _ = DestroyWindow(hwnd) },
        T::Preferences => open_preferences(app, Category::Playback),
        T::Home => UI.with_borrow_mut(|ui| ui.show(Page::Library)),
        T::Properties => WANT_PROPERTIES.set(true),
        T::Snapshot => WANT_SNAPSHOT.set(true),
        T::Record => app.toggle_record(),
        T::RightSidebar => UI.with_borrow_mut(Ui::toggle_queue),
        T::ArtistName => {
            let artist = app
                .session()
                .and_then(|s| app.library.track(&s.path))
                .and_then(|t| t.artist.clone());
            if let Some(artist) = artist {
                UI.with_borrow_mut(|ui| {
                    ui.browse.go(Place::Artist(artist));
                    ui.show(Page::Library);
                });
            }
        }
        T::PlaylistName => {
            if let Some(name) = app.tab().playing_playlist.clone() {
                UI.with_borrow_mut(|ui| {
                    ui.browse.go(Place::Playlist(name));
                    ui.show(Page::Library);
                });
            }
        }
        T::Favorite => {
            if let Some(path) = app.session().map(|s| s.path.clone()) {
                toggle_favorite(app, &path);
            }
        }
        T::Playlists => UI.with_borrow_mut(|ui| {
            ui.browse.go(Place::Playlists);
            ui.show(Page::Library);
        }),
        _ => {}
    }
}

/// Plays the DVD or Blu-ray in `path` (a drive, a folder, or a Blu-ray image).
fn open_disc(app: &mut App, path: &Path) {
    match disc::address(path) {
        Some(address) => {
            if app.play(&address, vec![address.clone()]) {
                show_player();
            }
        }
        None => {
            let line = format!("No DVD or Blu-ray video in {}", path.display());
            app.notice = Some((line, Instant::now()));
            show_player();
        }
    }
}

/// Lists the capture devices into `devices` in the background; DirectShow takes a moment.
fn refresh_devices(devices: &Arc<Mutex<Vec<capture::Device>>>) {
    let devices = devices.clone();
    thread::spawn(move || {
        unsafe {
            _ = windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            )
        };
        *devices.lock().unwrap() = capture::devices();
    });
}

/// Fetches the podcast feed or radio directory the library page shows, and takes in what
/// finished. Entering one of those pages again retries a fetch that failed.
fn fetch_network(app: &mut App) {
    let place = UI.with_borrow(|ui| ui.browse.place.clone());
    if app.shown_place.as_ref() != Some(&place) {
        app.library.retry_failed(&place);
        app.shown_place = Some(place.clone());
    }
    if app.library.wants_fetch(&place) {
        app.library.fetching(&place);
        let timeout = Duration::from_secs(prefs().net_timeout.into());
        match &place {
            Place::Podcast(url) => app.fetcher.feed(url, timeout),
            Place::CloudDrive {
                account, target, ..
            } => app.cloud.request_list(account, target.clone()),
            _ => app.fetcher.stations(timeout),
        }
    }
    let ready = app.fetcher.take_ready();
    for fetched in &ready {
        match fetched {
            net::Fetched::Feed { feed, result } => {
                app.library.feed_fetched(feed, result.clone());
                // The feed's own title replaces the address as its name.
                app.library_changed = true;
            }
            net::Fetched::Stations(result) => app.library.stations_fetched(result.clone()),
        }
    }
    if !ready.is_empty() {
        UI.with_borrow_mut(|ui| ui.browse.stale = true);
    }
}

fn open_connect_google_drive(app: &App) {
    let configured = app.cloud.configured_client().is_some();
    open_dialog(app, Dialog::ConnectGoogleDrive { configured });
}

/// Processes finished Google Drive auth, folder listing, thumbnail, and sibling subtitle events.
fn poll_cloud(app: &mut App, renderer: &mut render::Renderer) {
    let ready = app.cloud.take_ready();
    if ready.is_empty() {
        return;
    }
    let mut browse_stale = false;
    let mut ui_dirty = false;
    for event in ready {
        match event {
            cloud::CloudEvent::AuthFinished(Ok(info)) => {
                app.library.set_cloud_accounts(app.cloud.accounts());
                app.notice = Some((
                    format!("Connected Google Drive ({})", info.email),
                    Instant::now(),
                ));
                UI.with_borrow_mut(|ui| {
                    ui.close_dialog();
                    ui.browse.go(Place::CloudAccount(info.id));
                    ui.browse.stale = true;
                    ui.dirty = true;
                });
            }
            cloud::CloudEvent::AuthFinished(Err(msg)) => {
                let had_dialog = UI.with_borrow_mut(|ui| {
                    let open = ui
                        .dialog
                        .as_ref()
                        .is_some_and(|d| matches!(d.dialog, Dialog::ConnectGoogleDrive { .. }));
                    if open {
                        ui.dialog_error(msg.clone());
                    }
                    open
                });
                if !had_dialog {
                    app.notice = Some((msg, Instant::now()));
                }
                ui_dirty = true;
            }
            cloud::CloudEvent::Listed {
                account,
                target,
                result,
            } => {
                app.library.cloud_fetched(&account, &target, result);
                browse_stale = true;
            }
            cloud::CloudEvent::ThumbnailReady { path, thumb } => {
                let picture = thumb.as_ref().map(|t| t.as_ref());
                renderer.add_thumbnail(
                    path,
                    picture.flatten().map(|t| (t.width, t.height, &t.bgra[..])),
                    picture.is_some(),
                );
                ui_dirty = true;
            }
            cloud::CloudEvent::SubtitlesReady { media, files } => {
                let p = prefs();
                for tab in &mut app.tabs {
                    if tab.session.as_ref().is_some_and(|s| s.path == media) {
                        let first_added = tab.external.len();
                        for f in &files {
                            if !tab.external.iter().any(|(existing, _)| existing == f) {
                                tab.external.push((f.clone(), None));
                            }
                        }
                        if tab.embedded.is_none()
                            && tab.external_selected.is_none()
                            && p.subtitles
                            && p.auto_subs
                            && first_added < tab.external.len()
                        {
                            tab.show_external(Some(first_added));
                        }
                        ui_dirty = true;
                    }
                }
            }
        }
    }
    if browse_stale || ui_dirty {
        UI.with_borrow_mut(|ui| {
            if browse_stale {
                ui.browse.stale = true;
            }
            ui.dirty = true;
        });
    }
}

const RECONNECTING: &str = "Reconnecting...";

/// How long a notice stays over the video.
const NOTICE_FOR: Duration = Duration::from_secs(3);

/// Saves the frame on screen as a PNG; the notice says where once it's written.
fn take_snapshot(app: &App, renderer: &mut render::Renderer) {
    let tab = app.tab();
    let (Some(current), Some(session)) = (&tab.current, &tab.session) else {
        return;
    };
    let seconds = session.position().unwrap_or(current.pts);
    match renderer.snapshot(&current.frame, &tab.adjust) {
        Ok(picture) => {
            let stem = snapshot::stem(&session.path, &session.title);
            let (dir, jpeg) = PREFS.with_borrow(|p| {
                let key = prefs::SNAP_DIR.get(p.snap_dir).map_or("", |c| c.0);
                let own = &windows::Win32::UI::Shell::FOLDERID_Pictures;
                (
                    snapshot::output_dir(key, own, &session.path),
                    p.snap_format == 1,
                )
            });
            match dir {
                Ok(dir) => {
                    snapshot::save(picture, dir, &stem, seconds, jpeg, app.notices.0.clone())
                }
                Err(e) => {
                    _ = app
                        .notices
                        .0
                        .send(format!("Can't save the snapshot ({})", e.message()))
                }
            }
        }
        Err(e) => _ = app.notices.0.send(format!("Can't take a snapshot ({e})")),
    }
}

/// The welcome's media folder: the library's newest Videos folder, the one Browse just added.
fn videos_folder(library: &Library) -> String {
    library
        .roots(Section::Videos)
        .last()
        .map_or_else(|| "No folder yet".to_owned(), |p| p.display().to_string())
}

fn on_key(hwnd: HWND, shared: &Shared, key: VIRTUAL_KEY) {
    let shift = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
    let ctrl = unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0;
    let (skip, volume_step) = PREFS.with_borrow(|p| (p.skip, p.volume_step));
    let step = f64::from(match (ctrl, shift) {
        (true, _) => skip[3],
        (false, true) => skip[2],
        (false, false) => skip[1],
    });
    let volume_step = volume_step as f32 / 100.0;
    let page = UI.with_borrow(|ui| ui.page);
    // An open dialog takes every key, then the Settings window.
    if UI.with_borrow(|ui| ui.dialog.is_some()) {
        let action = UI.with_borrow_mut(|ui| ui.dialog_key(key, shift, ctrl));
        act(hwnd, shared, action);
        return;
    }
    if UI.with_borrow(|ui| ui.customize.is_some()) {
        let action = UI.with_borrow_mut(|ui| ui.customize_key(key));
        act(hwnd, shared, action);
        return;
    }
    if UI.with_borrow(|ui| ui.onboarding.is_some()) {
        let action = UI.with_borrow_mut(|ui| ui.onboarding_key(key));
        act(hwnd, shared, action);
        return;
    }
    if UI.with_borrow(|ui| ui.preferences.is_some()) {
        UI.with_borrow_mut(|ui| ui.preferences_key(key, shift, ctrl));
        return;
    }
    // An open menu takes the keyboard.
    if UI.with_borrow(|ui| ui.menu.is_open()) {
        use ui::menu::Key;
        let key = match key {
            VK_UP => Some(Key::Up),
            VK_DOWN => Some(Key::Down),
            VK_LEFT => Some(Key::Left),
            VK_RIGHT => Some(Key::Right),
            VK_RETURN | VK_SPACE => Some(Key::Enter),
            VK_ESCAPE => Some(Key::Escape),
            _ => None,
        };
        if let Some(key) = key {
            let action = UI.with_borrow_mut(|ui| ui.menu_key(key));
            act(hwnd, shared, action);
        }
        return;
    }
    // While searching, keys type; Esc clears the search and Enter keeps it.
    if UI.with_borrow(Ui::search_focused) {
        UI.with_borrow_mut(|ui| {
            if ui.browse.search_key(key, shift, ctrl) {
                ui.relayout = true;
            }
        });
        return;
    }
    // The menus' shortcuts.
    let menu = |action| act(hwnd, shared, Some(Action::Menu(action)));
    let shortcut = match key {
        VK_O if ctrl => Some(MenuAction::OpenFiles),
        VK_R if ctrl => Some(MenuAction::ConvertOpen),
        VK_D if ctrl => Some(MenuAction::OpenDisc(None)),
        VK_N if ctrl => Some(MenuAction::OpenNetwork),
        VK_F if ctrl => Some(MenuAction::OpenFolder),
        VK_P if ctrl => Some(MenuAction::Preferences(Category::Playback)),
        VK_Q if ctrl => Some(MenuAction::Quit),
        VK_OEM_5 if ctrl && page == Page::Player => Some(MenuAction::HideUi),
        VK_M if ctrl => Some(MenuAction::MiniPlayer),
        VK_T if ctrl => Some(MenuAction::NewTab),
        VK_W if ctrl => Some(MenuAction::CloseTab),
        VK_OEM_6 if ctrl && shift => Some(MenuAction::NextTab),
        VK_OEM_4 if ctrl && shift => Some(MenuAction::PreviousTab),
        VK_TAB if ctrl && shift => Some(MenuAction::PreviousTab),
        VK_TAB if ctrl => Some(MenuAction::NextTab),
        VK_9 if ctrl => Some(MenuAction::SelectTab(LAST_TAB)),
        k if ctrl && (VK_1.0..=VK_8.0).contains(&k.0) => {
            Some(MenuAction::SelectTab(usize::from(k.0 - VK_1.0)))
        }
        VK_F1 if shift => Some(MenuAction::ShowAbout),
        VK_S if shift && page == Page::Player => Some(MenuAction::Snapshot),
        VK_S if page == Page::Player => Some(MenuAction::Stop),
        VK_R if page == Page::Player => Some(MenuAction::Record),
        _ => None,
    };
    if let Some(action) = shortcut {
        menu(action);
        return;
    }
    match key {
        VK_P => PENDING.with_borrow_mut(|p| p.push(Hit::Previous)),
        VK_N => PENDING.with_borrow_mut(|p| p.push(Hit::Next)),
        VK_BACK if page == Page::Library => UI.with_borrow_mut(|ui| ui.browse.back()),
        VK_SPACE => shared.toggle_pause(),
        VK_LEFT => shared.seek_by(-step),
        VK_RIGHT => shared.seek_by(step),
        VK_UP => shared.set_volume(shared.volume() + volume_step),
        VK_DOWN => shared.set_volume(shared.volume() - volume_step),
        VK_M => shared.toggle_mute(),
        VK_F if page == Page::Mini => {}
        VK_F => toggle_fullscreen(hwnd),
        VK_ESCAPE if UI.with_borrow_mut(Ui::close_panel) => {}
        VK_ESCAPE if UI.with_borrow(|ui| ui.overlay && ui.page == Page::Player) => {
            UI.with_borrow_mut(|ui| ui.overlay = false)
        }
        VK_ESCAPE if is_fullscreen() => toggle_fullscreen(hwnd),
        VK_ESCAPE if page == Page::Mini => MINI_REQUEST.set(Some(Some(Page::Player))),
        // Esc leaves the player for the library, which keeps playing in the mini player.
        VK_ESCAPE => UI.with_borrow_mut(|ui| ui.show(Page::Library)),
        VK_Q => unsafe { _ = DestroyWindow(hwnd) },
        VK_F1 => UI.with_borrow_mut(|ui| ui.open_dialog(Dialog::Shortcuts)),
        // VLC's "Media Information": the file playing, else the file under the pointer.
        VK_I if unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0 => WANT_PROPERTIES.set(true),
        _ => {}
    }
}

fn is_mini() -> bool {
    MINI.lock().unwrap().is_some()
}

/// The mini player's size in pixels: the card as last sized, and its queue when that's open.
fn mini_size(hwnd: HWND, queue: bool) -> (i32, i32) {
    let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
    let (w, h) = MINI_CARD.get();
    let h = h + if queue { ui::mini::QUEUE_H } else { 0.0 };
    ((w * scale).round() as i32, (h * scale).round() as i32)
}

/// Shrinks the window to the mini player, above other windows: where it last was, or at the
/// bottom right of its monitor's work area.
fn enter_mini(hwnd: HWND) {
    if is_mini() {
        return;
    }
    if is_fullscreen() {
        toggle_fullscreen(hwnd);
    }
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if GetWindowPlacement(hwnd, &mut placement).is_err()
            || !GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            )
            .as_bool()
        {
            return;
        }
        *MINI.lock().unwrap() = Some(placement);
        if IsZoomed(hwnd).as_bool() {
            _ = ShowWindow(hwnd, SW_RESTORE);
        }
    }
    UI.with_borrow_mut(|ui| {
        ui.overlay = false;
        ui.show(Page::Mini);
    });
    MINI_QUEUE.set(false);
    let (w, h) = mini_size(hwnd, false);
    let work = monitor.rcWork;
    let margin = 16 * w / 391;
    let (l, b) = MINI_SPOT
        .get()
        .unwrap_or((work.right - margin - w, work.bottom - margin));
    let flags = SWP_NOOWNERZORDER | SWP_FRAMECHANGED;
    unsafe { _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), l, b - h, w, h, flags) };
}

/// Back to the full window, where it was, on `page`.
fn exit_mini(hwnd: HWND, page: Page) {
    let Some(placement) = MINI.lock().unwrap().take() else {
        return;
    };
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok() {
        MINI_SPOT.set(Some((r.left, r.bottom)));
    }
    UI.with_borrow_mut(|ui| ui.show(page));
    unsafe { _ = SetWindowPlacement(hwnd, &placement) };
    set_topmost(hwnd, prefs().on_top);
}

/// Grows the mini player up for its queue and back, keeping its bottom edge. Otherwise its
/// size is the user's.
fn fit_mini(hwnd: HWND, queue: bool) {
    if MINI_QUEUE.replace(queue) == queue {
        return;
    }
    let (w, h) = mini_size(hwnd, queue);
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() || r.bottom - r.top == h {
        return;
    }
    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
    unsafe { _ = SetWindowPos(hwnd, None, r.left, r.bottom - h, w, h, flags) };
}

fn set_corners(hwnd: HWND, corners: DWM_WINDOW_CORNER_PREFERENCE) {
    unsafe {
        _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corners).cast(),
            4,
        );
    }
}

/// Borderless fullscreen on the window's monitor, and back.
fn toggle_fullscreen(hwnd: HWND) {
    let mut windowed = WINDOWED.lock().unwrap();
    unsafe {
        match windowed.take() {
            None => {
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                let mut placement = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                let mut monitor = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let monitor_found = GetMonitorInfoW(
                    MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                    &mut monitor,
                );
                if GetWindowPlacement(hwnd, &mut placement).is_ok() && monitor_found.as_bool() {
                    // Set before resizing: WM_NCCALCSIZE checks it to skip the maximized inset.
                    *windowed = Some((style, placement));
                    drop(windowed);
                    SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as isize));
                    // Square corners, so the video reaches the screen's corners.
                    set_corners(hwnd, DWMWCP_DONOTROUND);
                    let r = monitor.rcMonitor;
                    let flags = SWP_NOOWNERZORDER | SWP_FRAMECHANGED;
                    _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        flags,
                    );
                }
            }
            Some((style, placement)) => {
                drop(windowed);
                SetWindowLongPtrW(hwnd, GWL_STYLE, style);
                set_corners(hwnd, DWMWCP_ROUND);
                _ = SetWindowPlacement(hwnd, &placement);
                let flags =
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED;
                _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, flags);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// One App test at a time: they share the window procedure's statics (`SHARED`, `DURATION`,
    /// `MINI`).
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    /// A window-less App with one empty tab, its library and settings in a folder of its own
    /// named after `test`. The guard keeps other App tests waiting.
    fn test_app(test: &str) -> (App, PathBuf, std::sync::MutexGuard<'static, ()>) {
        let one = ONE_AT_A_TIME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = std::env::temp_dir().join(format!("wushang-{test}-{}", std::process::id()));
        _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = Prefs::default();
        PREFS.set(p.clone());
        let mut app = App::new(Tab::new(&p), None, &p, &dir);
        app.sync_active();
        (app, dir, one)
    }

    /// A file in testdata. Tests play the ones without sound, or mute their tab, to stay silent.
    fn media(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name)
    }

    /// Whether the window procedure acts on the tab on screen.
    fn on_screen(app: &App) -> bool {
        Arc::ptr_eq(SHARED.lock().unwrap().as_ref().unwrap(), &app.tab().shared)
    }

    /// How far tab `i` has played, -1 before its clock starts.
    fn position(app: &App, i: usize) -> f64 {
        let s = app.tabs[i].session.as_ref();
        s.and_then(Session::position).unwrap_or(-1.0)
    }

    /// Runs render loop passes for `secs`, every tab as a tab out of sight (the frame loop's own
    /// pass for the tab on screen paints, which needs the window), until `done`.
    fn passes(app: &mut App, secs: f64, mut done: impl FnMut(&App) -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed().as_secs_f64() < secs {
            // A tab can go meanwhile.
            let mut i = 0;
            while i < app.tabs.len() {
                app.play_unseen(i);
                i += 1;
            }
            if done(app) {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// The tab engine without the window: two files in two tabs at once, then switching and
    /// closing. The tab out of sight plays on, silenced, and keeps taking its frames.
    #[test]
    fn tabs_play_side_by_side() {
        let (mut app, dir, _one) = test_app("tabs");
        let (sound, silent) = (media("test_60s.mp4"), media("test_60s_noaudio.mp4"));
        // Tests play on the real device: mute the first tab, the only one whose file has sound.
        app.tab().shared.toggle_mute();

        assert!(app.play_file(&sound));
        assert!(app.in_new_tab(|app| app.play_file(&silent)));
        assert_eq!((app.tabs.len(), app.active), (2, 1));
        let silenced = |app: &App| -> Vec<bool> {
            (app.tabs.iter())
                .map(|t| t.shared.silenced.load(Relaxed))
                .collect()
        };
        assert_eq!(silenced(&app), [true, false]);
        // Each tab has its own volume and mute: a new one starts at the volume of the tab it
        // was opened from, but unmuted.
        assert!(
            !app.tab().shared.muted.load(Relaxed),
            "the mute stays with its tab"
        );
        assert!(app.tabs[0].shared.muted.load(Relaxed));
        assert_eq!(app.tab().shared.volume(), app.tabs[0].shared.volume());
        assert!(on_screen(&app));
        let infos: Vec<TabInfo> = app.tabs.iter().map(Tab::info).collect();
        assert_eq!(infos[0].title, "test 60s");
        assert_eq!(infos[1].title, "test 60s noaudio");
        assert!(infos.iter().all(|t| t.playing));

        // Both play, and the first, out of sight, keeps moving to newer frames.
        let both = |app: &App| position(app, 0) > 0.5 && position(app, 1) > 0.5;
        assert!(passes(&mut app, 15.0, both));
        let frame = |app: &App, i: usize| app.tabs[i].current.as_ref().map_or(-1.0, |c| c.pts);
        let before = frame(&app, 0);
        assert!(passes(&mut app, 5.0, |app| frame(app, 0) > before + 0.3));
        assert!(passes(&mut app, 5.0, |app| position(app, 0) > 1.5));

        // The keys and the popups change the tab on screen alone.
        let volume = app.tabs[0].shared.volume();
        SHARED.lock().unwrap().as_ref().unwrap().set_volume(0.5);
        app.apply(HWND::default(), PanelAction::SetEqPreset(Some(2)));
        app.apply(HWND::default(), PanelAction::SetAudioDelay(0.25));
        let heard = |app: &App, i: usize| {
            let (shared, effects) = (&app.tabs[i].shared, app.tabs[i].audio.effects());
            let muted = shared.muted.load(Relaxed);
            (shared.volume(), muted, effects.eq().preset, effects.delay())
        };
        let (first, second) = ((volume, true, None, 0.0), (0.5, false, Some(2), 0.25));
        assert_eq!((heard(&app, 0), heard(&app, 1)), (first, second));

        // Switching moves the sound and the window's keys and seek bar, and each tab keeps the
        // volume, mute and sound it had.
        app.show_tab(tab_step(app.active, app.tabs.len(), 1));
        assert_eq!(app.active, 0);
        assert_eq!(silenced(&app), [false, true]);
        assert!(on_screen(&app));
        assert_eq!(f64::from_bits(DURATION.load(Relaxed)), 60.0);
        assert_eq!((heard(&app, 0), heard(&app, 1)), (first, second));
        app.show_tab(1);
        assert_eq!((heard(&app, 0), heard(&app, 1)), (first, second));
        app.show_tab(0);

        // Closing the tab on screen keeps its place and shows its neighbour, which plays on.
        app.close_tab(0);
        assert_eq!((app.tabs.len(), app.active), (1, 0));
        assert!(app.library.resume_position(&sound).is_some_and(|t| t > 1.0));
        assert_eq!(silenced(&app), [false]);
        assert!(on_screen(&app));
        let at = position(&app, 0);
        assert!(passes(&mut app, 5.0, |app| position(app, 0) > at + 0.3));

        // A new tab that can't open goes again.
        assert!(!app.in_new_tab(|app| app.play_file(&media("missing.mp4"))));
        assert_eq!((app.tabs.len(), app.active), (1, 0));
        assert!(on_screen(&app));

        // The last tab only stops.
        app.close_tab(0);
        assert_eq!(app.tabs.len(), 1);
        assert!(app.tab().is_empty());
        assert_eq!(app.tab().info().title, "New Tab");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn closing_a_tab_shows_its_neighbour() {
        // The tab on screen goes: the one to its right takes its place...
        assert_eq!(active_after_close(1, 1, 4), 1);
        assert_eq!(active_after_close(0, 0, 2), 0);
        // ...or, closing the last one, the one to its left.
        assert_eq!(active_after_close(3, 3, 4), 2);
        assert_eq!(active_after_close(1, 1, 2), 0);
        // Another tab goes: the one on screen stays, one place left if it was after it.
        assert_eq!(active_after_close(2, 0, 4), 1);
        assert_eq!(active_after_close(1, 3, 4), 1);
    }

    #[test]
    fn next_and_previous_tab_wrap_around() {
        assert_eq!(tab_step(0, 3, 1), 1);
        assert_eq!(tab_step(2, 3, 1), 0);
        assert_eq!(tab_step(0, 3, -1), 2);
        assert_eq!(tab_step(1, 3, -1), 0);
        assert_eq!(tab_step(0, 1, 1), 0);
        assert_eq!(tab_step(0, 1, -1), 0);
    }

    #[test]
    fn tabs_stop_at_the_cap_unless_one_is_empty() {
        assert!(has_room(1, false));
        assert!(has_room(MAX_TABS - 1, false));
        assert!(!has_room(MAX_TABS, false));
        // An empty tab on screen takes what would have opened in a new one.
        assert!(has_room(MAX_TABS, true));
    }

    /// Presses the seek bar of a window-less player page, which starts a drag of it.
    fn press_seek_bar() {
        UI.with_borrow_mut(|ui| {
            ui.show(Page::Player);
            ui.layout = Layout::player(1280.0, 720.0, true, false, &ui.toolbar);
            let points = (0..720).flat_map(|y| (0..1280).step_by(4).map(move |x| (x, y)));
            let (x, y) = points
                .map(|(x, y)| (x as f32, y as f32))
                .find(|&(x, y)| ui.layout.hit(x, y) == Some(Hit::Seek))
                .unwrap();
            ui.on_down(x, y);
        });
        assert!(UI.with_borrow(Ui::scrubbing).is_some());
    }

    /// Settings show the tab on screen, and change it alone, however it came on screen: a
    /// change there never takes one tab's equalizer or repeat to another.
    #[test]
    fn settings_change_the_tab_on_screen_alone() {
        let (mut app, dir, _one) = test_app("settings");
        app.tabs.push(Tab::new(&prefs()));
        let rock = EQ_PRESETS.iter().position(|e| e.name == "Rock").unwrap();
        // Tab 1 gets Rock and Repeat All from the popup and the queue, as the frame loop
        // applies them; tab 2, shown with its shortcut, keeps neither.
        app.apply(HWND::default(), PanelAction::SetEqPreset(Some(rock)));
        app.sync_prefs();
        app.apply_queue(QueueAction::CycleRepeat);
        app.sync_prefs();
        menu_action(&mut app, HWND::default(), MenuAction::SelectTab(1));
        app.sync_prefs();
        // A click on tab 1 in the title bar, then Command+, for Settings.
        handle(&mut app, HWND::default(), Hit::Tab(0));
        menu_action(
            &mut app,
            HWND::default(),
            MenuAction::Preferences(Category::Playback),
        );
        app.sync_prefs();
        let mut shown = UI.with_borrow(|ui| ui.preferences.as_ref().unwrap().prefs.clone());
        assert_eq!((shown.eq_preset.as_str(), shown.repeat), ("Rock", 1));
        let state = |app: &App, i: usize| {
            let tab = &app.tabs[i];
            (tab.audio.effects().eq().preset, tab.queue.repeat())
        };
        let second = (None, Repeat::Off);
        // Only the clock's format changes there.
        shown.time_left = !shown.time_left;
        app.apply_prefs(HWND::default(), shown.clone());
        assert_eq!(state(&app, 0), (Some(rock), Repeat::All));
        assert_eq!(state(&app, 1), second);
        // Its repeat, like its sound, is the tab on screen's.
        shown.repeat = 2;
        app.apply_prefs(HWND::default(), shown);
        assert_eq!(state(&app, 0), (Some(rock), Repeat::One));
        assert_eq!(state(&app, 1), second);

        // A drag of the seek bar ends with its tab, and survives a switch to the same one.
        press_seek_bar();
        app.show_tab(0);
        assert!(UI.with_borrow(Ui::scrubbing).is_some());
        app.show_tab(1);
        assert!(UI.with_borrow(Ui::scrubbing).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Each tab has its own subtitle size, which Settings' starts new tabs at; the font and
    /// colours are the window's.
    #[test]
    fn each_tab_has_its_own_subtitle_size() {
        let (mut app, dir, _one) = test_app("subtitle-size");
        app.tabs.push(Tab::new(&prefs()));
        let ratio = CaptionStyle::default().size_ratio;
        app.apply(HWND::default(), PanelAction::SetSubSize(1.5));
        app.sync_prefs();
        app.apply(HWND::default(), PanelAction::SetSubColor(2));
        app.sync_prefs();
        let colour = app.caption().text;
        assert_eq!(
            (app.panel_data().sub_size, app.caption().size_ratio),
            (1.5, ratio * 1.5)
        );
        app.show_tab(1);
        assert_eq!(
            (app.panel_data().sub_size, app.caption().size_ratio),
            (1.0, ratio)
        );
        assert_eq!(app.caption().text, colour);
        // Settings' size changes the tab on screen.
        app.change_prefs(HWND::default(), |p| p.sub_size = 0.75);
        assert_eq!(app.tabs[1].sub_size, 0.75);
        app.show_tab(0);
        assert_eq!(app.caption().size_ratio, ratio * 1.5);
        // A tab opened now starts at Settings' size, which is the one on screen's.
        assert_eq!(Tab::new(&prefs()).sub_size, 1.5);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A tab out of sight opens its next file on a thread, never holding up the window, and
    /// when the last file of all ends there, wushang quits if Settings say so.
    #[test]
    fn a_tab_out_of_sight_moves_on_by_itself() {
        let (mut app, dir, _one) = test_app("unseen");
        let (short, long) = (media("test_subs.mkv"), media("test_60s_noaudio.mp4"));
        PREFS.with_borrow_mut(|p| p.at_end = 1);
        assert!(app.play_file(&long));
        let queue = vec![short.clone(), long.clone()];
        assert!(app.in_new_tab(|app| app.play(&short, queue)));
        app.show_tab(0);
        UI.with_borrow_mut(|ui| ui.browse.stale = false);
        // The short file ends, and the next one opens in the background, quietly.
        assert!(passes(&mut app, 15.0, |app| app.tabs[1].opening.is_some()));
        assert!(app.notice.is_none());
        assert_eq!(app.tabs[1].info().title, "test 60s noaudio");
        assert!(UI.with_borrow(|ui| ui.browse.stale), "Recent shows it");
        let playing = |app: &App| (app.tabs[1].session.as_ref()).is_some_and(|s| s.path == long);
        assert!(passes(&mut app, 10.0, playing));

        // It plays its queue's last file while the tab on screen has stopped.
        app.stop(0);
        assert!(!app.quit_at_end());
        app.tabs[1].shared.seek_to(58.5);
        let start = Instant::now();
        let mut ended = false;
        while !ended && start.elapsed() < Duration::from_secs(10) {
            ended = app.play_out_of_sight();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ended && app.tabs[1].is_empty());
        assert!(app.quit_at_end());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A tab out of sight plays each file of its queue through at its own pace, not racing to
    /// the end: files with sound as much as those without.
    #[test]
    fn a_tab_out_of_sight_plays_each_file_through() {
        let (mut app, dir, _one) = test_app("unseen-pace");
        // Silent, though most of these files have sound; new tabs take this volume.
        app.tab().shared.set_volume(0.0);
        let queue: Vec<PathBuf> = ["test_60s_noaudio.mp4", "test_h264.mp4", "test_hevc.mkv"]
            .into_iter()
            .map(media)
            .collect();
        // The first tab plays the end of a file without sound, then goes out of sight.
        assert!(app.play(&queue[0], queue.clone()));
        let path = |app: &App| app.tabs[0].session.as_ref().map(|s| s.path.clone());
        assert!(passes(&mut app, 5.0, |app| position(app, 0) > 0.2));
        app.tab().shared.seek_to(58.5);
        assert!(app.in_new_tab(|app| app.play_file(&media("test_60s_noaudio.mp4"))));
        assert!(passes(&mut app, 20.0, |app| path(app).as_ref() == Some(&queue[1])));
        let start = Instant::now();
        // Each file is 6 s long: the next can't start before about 5 s have gone by.
        assert!(passes(&mut app, 20.0, |app| path(app).as_ref() != Some(&queue[1])));
        let first = start.elapsed().as_secs_f64();
        assert!(first > 5.0, "the file with sound ended after {first:.2} s");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The player page stays while another tab has something open, so the tab strip leads to
    /// it, and the library's card leads back; with every tab empty, the library shows.
    #[test]
    fn an_empty_tab_keeps_the_way_to_the_others() {
        let (mut app, dir, _one) = test_app("empty");
        assert!(app.nothing_to_show() && !app.has_card());
        assert!(app.play_file(&media("test_60s_noaudio.mp4")));
        assert!(app.in_new_tab(|app| app.play_file(&media("test_subs.mkv"))));
        // The tab on screen ends, and its clock with it, so its bars stand at the start.
        app.stop(1);
        assert!(app.tabs[1].shared.clock.get().is_none());
        assert!(!app.nothing_to_show());
        assert!(app.has_card());
        // Switched to it from the other tab.
        app.show_tab(0);
        app.show_tab(1);
        assert!(!app.nothing_to_show() && app.has_card());
        app.stop(0);
        assert!(app.nothing_to_show() && !app.has_card());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A stream opened in a new tab that fails to connect takes its tab with it, as a file that
    /// fails at once does, and the tab before shows again.
    #[test]
    fn a_new_tab_whose_stream_fails_goes_again() {
        let (mut app, dir, _one) = test_app("failed-stream");
        PREFS.with_borrow_mut(|p| {
            p.net_reconnect = false;
            p.net_timeout = 2;
        });
        // Nothing listens there, so the connection is refused at once.
        let refused = PathBuf::from("http://127.0.0.1:9/live.ts");
        assert!(app.play_file(&media("test_60s_noaudio.mp4")));
        assert!(app.in_new_tab(|app| app.play_file(&refused)));
        assert_eq!((app.tabs.len(), app.active), (2, 1));
        assert!(passes(&mut app, 10.0, |app| app.tabs.len() == 1));
        assert_eq!(app.active, 0);
        assert!(on_screen(&app));
        let notice = app.notice.as_ref().map(|(text, _)| text.as_str());
        assert!(notice.is_some_and(|n| n.starts_with("Can't play the stream")));

        // Switched to another tab meanwhile: the failed one goes, and that one stays.
        assert!(app.in_new_tab(|app| app.play_file(&refused)));
        app.tabs.push(Tab::new(&prefs()));
        app.show_tab(2);
        let other = app.tab().shared.clone();
        assert!(passes(&mut app, 10.0, |app| app.tabs.len() == 2));
        assert!(Arc::ptr_eq(&app.tab().shared, &other) && on_screen(&app));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Closing a tab that recorded doesn't lose the notice saying where the recording went.
    #[test]
    fn a_closed_tabs_recording_still_reports() {
        let (mut app, dir, _one) = test_app("closed-recording");
        assert!(app.play_file(&media("test_60s_noaudio.mp4")));
        assert!(app.in_new_tab(|app| app.play_file(&media("test_subs.mkv"))));
        // What the demuxer leaves once the recording's file is closed, as its session ends.
        let saved = dir.join("test subs.mkv");
        let control = record::Control::default();
        control.lock().unwrap().done.push(Ok(saved.clone()));
        app.tab_mut().record_control = Some(control);
        app.close_tab(1);
        app.take_recordings();
        let notice = app.notice.as_ref().map(|(text, _)| text.clone());
        assert_eq!(
            notice,
            Some(format!("Recording saved to {}", saved.display()))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// "Play in New Tab" plays a library entry as Play does, only in a tab of its own: on a
    /// playlist's page, the playlist is the queue and its name shows.
    #[test]
    fn play_in_new_tab_plays_as_play_does() {
        let (mut app, dir, _one) = test_app("play-in-new-tab");
        let (short, long) = (media("test_subs.mkv"), media("test_60s_noaudio.mp4"));
        app.library.create_playlist("Mix").unwrap();
        for file in [&long, &short] {
            app.library.add_to_playlist("Mix", file).unwrap();
        }
        UI.with_borrow_mut(|ui| ui.browse.go(Place::Playlist("Mix".to_owned())));
        assert!(app.play_file(&long));
        menu_action(
            &mut app,
            HWND::default(),
            MenuAction::PlayInNewTab(short.clone()),
        );
        assert_eq!((app.tabs.len(), app.active), (2, 1));
        let tab = app.tab();
        assert_eq!(tab.queue.items(), [long, short.clone()]);
        assert_eq!(tab.queue.current(), Some(1));
        assert_eq!(tab.playing_playlist.as_deref(), Some("Mix"));
        assert!(tab.session.as_ref().is_some_and(|s| s.path == short));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Files opened from the mini player bring the full window back for the player, rather
    /// than showing the player inside the mini one.
    #[test]
    fn opening_files_leaves_the_mini_player() {
        let (mut app, dir, _one) = test_app("mini");
        UI.with_borrow_mut(|ui| ui.show(Page::Mini));
        *MINI.lock().unwrap() = Some(WINDOWPLACEMENT::default());
        use_picked(
            &mut app,
            Picked::OpenFiles,
            vec![media("test_60s_noaudio.mp4")],
        );
        use_picked(&mut app, Picked::NewTab, vec![media("test_subs.mkv")]);
        *MINI.lock().unwrap() = None;
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(MINI_REQUEST.take(), Some(Some(Page::Player)));
        assert_eq!(UI.with_borrow(|ui| ui.page), Page::Mini);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A subtitle file dropped on the window joins the file playing, rather than replacing it.
    #[test]
    fn a_dropped_subtitle_file_joins_the_video() {
        let (mut app, dir, _one) = test_app("drop-subs");
        let video = media("test_60s_noaudio.mp4");
        assert!(app.play_file(&video));
        let srt = media("tracks.srt");
        app.open_dropped(srt.clone(), None);
        assert_eq!(app.session().map(|s| s.path.clone()), Some(video));
        assert!(app.tab().subtitles().is_some());
        assert_eq!(app.tab().external.last().map(|(p, _)| p), Some(&srt));

        // On a stream still connecting it is picked for it, and the stream goes on connecting.
        assert!(app.play_file(Path::new("http://10.255.255.1/live.ts")));
        app.open_dropped(srt.clone(), None);
        assert!(app.tab().opening.is_some(), "the stream still connects");
        assert_eq!(app.tab().external.last().map(|(p, _)| p), Some(&srt));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The sleep timer stops every tab, one playing backwards too: reverse playback runs paused,
    /// stepping back on its own, and pausing passed it by.
    #[test]
    fn the_sleep_timer_stops_reverse_playback() {
        let (mut app, dir, _one) = test_app("sleep-reverse");
        assert!(app.play_file(&media("test_60s_noaudio.mp4")));
        app.tab().shared.seek_to(20.0);
        app.tab_mut().set_reverse(true);
        assert!(app.tab().reverse.is_some());
        app.pause_all();
        assert!(app.tab().reverse.is_none());
        assert!(app.tab().shared.paused.load(Relaxed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A file of the queue that can't open (moved or deleted) is passed over, on screen and out
    /// of sight, as in VLC's playlist; a queue with nothing left that opens ends.
    #[test]
    fn a_missing_file_in_the_queue_is_passed_over() {
        let (mut app, dir, _one) = test_app("missing-in-queue");
        let (short, gone) = (media("test_subs.mkv"), dir.join("gone.mp4"));
        let next = media("test_h264.mp4");
        PREFS.with_borrow_mut(|p| p.at_end = 1);
        let queue = vec![short.clone(), gone.clone(), next.clone()];
        assert!(app.play(&short, queue.clone()));
        assert!(app.advance(0), "the missing file's neighbour plays");
        assert_eq!(app.session().map(|s| s.path.clone()), Some(next.clone()));
        // Every file left is gone: the queue ends.
        let all_gone = vec![short.clone(), gone.clone(), dir.join("gone 2.mp4")];
        assert!(app.play(&short, all_gone));
        assert!(!app.advance(0));

        // Out of sight, where the next file opens in the background.
        assert!(app.play(&short, queue));
        assert!(app.in_new_tab(|app| app.play_file(&media("test_60s_noaudio.mp4"))));
        assert!(app.advance(0));
        let on = |app: &App| (app.tabs[0].session.as_ref()).is_some_and(|s| s.path == next);
        assert!(passes(&mut app, 10.0, on), "{:?}", app.tabs[0].info().title);
        app.stop(1);

        // Out of sight with every file left gone, the background opens fail one by one, and
        // that is its queue's end too — under Repeat All too, where the queue wraps round.
        let gone_too = dir.join("gone 2.mp4");
        app.tabs[0].queue = Queue::new(
            vec![gone_too.clone(), gone.clone(), dir.join("gone 3.mp4")],
            Some(&gone_too),
        );
        app.tabs[0].queue.set_repeat(queue::Repeat::All);
        assert!(app.advance(0));
        let start = Instant::now();
        let mut ended = false;
        while !ended && start.elapsed() < Duration::from_secs(10) {
            ended = app.play_unseen(0);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ended && app.quit_at_end());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// "Add to Queue" while a stream connects adds to its queue, and the stream goes on
    /// connecting; if the stream then fails, playback moves on to what was added.
    #[test]
    fn add_to_queue_keeps_a_stream_that_connects() {
        let (mut app, dir, _one) = test_app("queue-while-connecting");
        let slow = PathBuf::from("http://10.255.255.1/live.ts");
        assert!(app.play_file(&slow));
        assert!(app.tab().opening.is_some());
        let file = media("test_60s_noaudio.mp4");
        menu_action(
            &mut app,
            HWND::default(),
            MenuAction::AddToQueue(vec![file.clone()]),
        );
        assert!(app.tab().opening.is_some(), "the stream still connects");
        assert!(app.tab().queue.items().contains(&file));

        // A stream that then fails moves on to what was added after it.
        PREFS.with_borrow_mut(|p| {
            p.net_reconnect = false;
            p.net_timeout = 2;
        });
        assert!(app.play_file(Path::new("http://127.0.0.1:9/live.ts")));
        menu_action(
            &mut app,
            HWND::default(),
            MenuAction::AddToQueue(vec![file.clone()]),
        );
        let on = |app: &App| app.session().is_some_and(|s| s.path == file);
        assert!(passes(&mut app, 10.0, on), "{:?}", app.notice);

        // So does one in a tab made for it, which stays for what was added.
        let refused = PathBuf::from("http://127.0.0.1:9/live.ts");
        assert!(app.in_new_tab(|app| app.play_file(&refused)));
        let (tabs, new) = (app.tabs.len(), app.active);
        menu_action(
            &mut app,
            HWND::default(),
            MenuAction::AddToQueue(vec![file.clone()]),
        );
        let on_new = |app: &App| {
            app.tabs.len() == tabs
                && (app.tabs[new].session.as_ref()).is_some_and(|s| s.path == file)
        };
        assert!(passes(&mut app, 10.0, on_new), "{:?}", app.notice);

        // And one moving on through its queue with no tries left gets more for what was added.
        assert!(app.play_file(Path::new("http://10.255.255.1/live.ts")));
        app.tab_mut().opening.as_mut().unwrap().skips = Some(0);
        menu_action(
            &mut app,
            HWND::default(),
            MenuAction::AddToQueue(vec![file.clone()]),
        );
        let n = app.tab().queue.items().len();
        assert_eq!(app.tab().opening.as_ref().unwrap().skips, Some(n));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Opening More Settings from a menu closes the queue, which shares its side.
    #[test]
    fn more_settings_closes_the_queue() {
        let (mut app, dir, _one) = test_app("more-settings-queue");
        assert!(app.play_file(&media("test_60s_noaudio.mp4")));
        UI.with_borrow_mut(|ui| {
            ui.show(Page::Player);
            ui.toggle_queue();
        });
        let tab = ui::panels::SettingsTab::Video;
        menu_action(&mut app, HWND::default(), MenuAction::Settings(tab));
        let (queue, popup) = UI.with_borrow(|ui| (ui.queue.open, ui.panels.open));
        assert_eq!((queue, popup), (false, Some(Panel::Settings(tab))));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The library header's "..." opens the menu of the page it is on, as a right-click on that
    /// page's entry would, and isn't there on pages that have none.
    #[test]
    fn library_header_more_opens_the_pages_menu() {
        let (mut app, dir, _one) = test_app("header-more");
        app.library.create_playlist("Mix").unwrap();
        let mix = Place::Playlist("Mix".to_owned());
        UI.with_borrow_mut(|ui| {
            ui.show(Page::Library);
            ui.browse.go(mix.clone());
        });
        open_menu(&mut app, Hit::HeaderMore, (0.0, 0.0));
        let shown = UI.with_borrow(|ui| ui.menu.shown().map(|(k, l)| (k, l[0].to_owned())));
        assert_eq!(shown, Some((ui::menu::Kind::Playlist, "Play".to_owned())));
        assert!(ui::menu::has_place_menu(&mix));
        assert!(ui::menu::has_place_menu(&Place::Videos));
        assert!(!ui::menu::has_place_menu(&Place::Recent));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A file opened from Explorer while another plays opens in a new tab, and the first plays
    /// on; into an empty tab on screen it goes as it is.
    #[test]
    fn files_opened_from_explorer_open_in_a_new_tab() {
        let (mut app, dir, _one) = test_app("explorer-open");
        let (first, second) = (media("test_60s_noaudio.mp4"), media("test_subs.mkv"));
        assert!(app.play_opened(vec![first.clone()]));
        assert_eq!((app.tabs.len(), app.active), (1, 0));

        assert!(app.play_opened(vec![second.clone()]));
        assert_eq!((app.tabs.len(), app.active), (2, 1));
        let path = |app: &App, i: usize| app.tabs[i].session.as_ref().map(|s| s.path.clone());
        assert_eq!(path(&app, 0), Some(first.clone()));
        assert_eq!(path(&app, 1), Some(second.clone()));

        // Several at once share one tab, queued in their order.
        assert!(app.play_opened(vec![second.clone(), first.clone()]));
        assert_eq!((app.tabs.len(), app.active), (3, 2));
        assert_eq!(app.tab().queue.items(), [second, first]);

        // One that can't open leaves the tabs as they were.
        assert!(!app.play_opened(vec![media("missing.mp4")]));
        assert_eq!((app.tabs.len(), app.active), (3, 2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Forwarded launch paths round-trip through `WM_COPYDATA`, resolve relative paths against
    /// the caller's directory while keeping stream addresses intact, and isolate custom
    /// `WUSHANG_HOME` instances into distinct window classes.
    #[test]
    fn copydata_open_paths_round_trip() {
        let paths = vec![
            PathBuf::from(r"C:\Videos\clip one.mp4"),
            PathBuf::from(r"C:\Music\日本語.flac"),
            PathBuf::from("https://example.com/live.m3u8"),
        ];
        let words = encode_open_paths(&paths);
        let data = COPYDATASTRUCT {
            dwData: COPYDATA_OPEN,
            cbData: (words.len() * size_of::<u16>()) as u32,
            lpData: words.as_ptr() as *mut _,
        };
        assert_eq!(decode_copydata(&data), paths);

        // Wrong magic, odd byte count, or empty payload is rejected.
        let bad_tag = COPYDATASTRUCT { dwData: 0, ..data };
        assert!(decode_copydata(&bad_tag).is_empty());
        let odd_bytes = COPYDATASTRUCT { cbData: 3, ..data };
        assert!(decode_copydata(&odd_bytes).is_empty());

        // Relative paths resolve against cwd; absolute paths and stream addresses stay as is.
        let cwd = Path::new(r"C:\work");
        let resolved = resolve_cli_paths(
            &[
                PathBuf::from("clip.mp4"),
                PathBuf::from(r"D:\other\film.mkv"),
                PathBuf::from("https://example.com/stream.m3u8"),
            ],
            Some(cwd),
        );
        assert_eq!(
            resolved,
            vec![
                PathBuf::from(r"C:\work\clip.mp4"),
                PathBuf::from(r"D:\other\film.mkv"),
                PathBuf::from("https://example.com/stream.m3u8"),
            ]
        );

        // Default runs share `"wushang"`; custom `WUSHANG_HOME` gets a distinct, deterministic class.
        assert_eq!(window_class_for(None), "wushang");
        assert_eq!(window_class_for(Some(std::ffi::OsStr::new(""))), "wushang");
        let a = window_class_for(Some(std::ffi::OsStr::new(r"C:\tmp\home-a")));
        let b = window_class_for(Some(std::ffi::OsStr::new(r"C:\tmp\home-b")));
        assert_ne!(a, "wushang");
        assert_ne!(a, b);
        assert_eq!(
            a,
            window_class_for(Some(std::ffi::OsStr::new(r"C:\tmp\home-a")))
        );
    }
}
