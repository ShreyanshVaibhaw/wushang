# Windows catch-up progress

Parity with all shared features and fixes on `origin/macos` (`7c375c5`) is complete, while preserving all Windows-specific integrations (Direct3D 11 / Direct2D / DirectWrite, WASAPI, WinHTTP, Windows Media Foundation encoders, MSI installer, registry file associations, and Windows shortcuts).

## Completed parity work

### Earlier 1.0.5 baseline (`fdc50dc`)
- Concurrent playback tabs (up to 8 tabs, independent queues, tracks, subtitles, picture settings, volume, mute and sound effects; Ctrl+T/W/1–9/Tab/Shift+Tab; modal-timer file pickers).
- Library background writer thread, background directory/stat reads, refreshed folder queues with page invalidation, tag-index v2 escaping, non-UTF-8 playlist preservation, and Windows case-sensitive rename safety.
- Bookmark resilience, UTF-16 BOM / validated code-page subtitle detection, normal-speed DSP zero-copy, once-per-frame visualizer windowing, +20 dB preamp, DVD IFO read caps, failed recording/snapshot cleanup, and toolbar overflow/Customize drops.

### Completed catch-up steps (`125ac3a`–HEAD)
1. **Conversion reliability (`125ac3a`)** — Timestamp origin alignment, dynamic video scaler recreation on mid-stream shape/format changes, PCM channel-layout labeling and dynamic resampler recreation with flush, and non-blocking `Job::drop` with atomic phase claiming (`READING`/`FINISHING`/`ABANDONED`) so finalizing outputs are preserved and stuck jobs never hold up quitting (preserving Windows `h264_mf`/`aac_mf`/`mp3_mf` + COM init).
2. **Network feeds, URL parsing, and update deadlines (`44f2cbd`)** — 32 MB podcast feed limit, 180 s overall fetch deadline and 30 min update download deadline via WinHTTP watchdog + `WinHttpQueryDataAvailable`, linear-time station dedup, shared `split_url`/`UrlParts`, and relative feed link resolution against the final redirected URL.
3. **Thumbnail cache, worker shutdown, and probe tags (`470e7b3`)** — Shared `thumbs::tag` in `probe.rs`, counting every packet toward `MAX_PACKETS`, distinguishing unreadable files (retried after 30 s) from no-picture files, non-blocking worker shutdown, bounded LRU `Thumbs` cache (`256`, preserving visible on-screen thumbnails), and shared BGRA bitmap creation.
4. **Subtitle handling and drag-and-drop (`2eb5ab1`)** — Picture subtitle tracks allowed past the 64 MB text limit, pixel-identity caching in `captions.rs`, `open_file` subtitle preroll reopener, preserving an external subtitle picked while a stream connects, bounds-checked `Tab::subtitles`, and dropped subtitle files joining the active video.
5. **Queue, connecting streams, and playback edge cases (`0f4f7a6`)** — Audio playback when video fails to decode, stopping reverse playback on sleep-timer expiry, skipping missing queue files (ending cleanly under Repeat All in background opens), retaining `AddToQueue`/drops on connecting streams, menu Repeat/Shuffle routed as queue actions, and shared `natural_cmp`/`queue::shuffle`.
6. **Rendering and UI helper cleanups (`57e7c4f`)** — HD BT.709 width threshold (`>= 1280 || height > 576`), single-pass `icons!` parsing, shared `recolor`, and shared `dialog::duration_text`/`dialog::centre`.
7. **UI layout, scrolling, search, menus, and drags (`7d33ec3`)** — Clamped library and Settings scrolling, `TextField`-based library search with cut/copy/paste and focus handoff back to the player, Settings search clipboard shortcuts, content-keyed queue selection and mini-queue drag fixes, Hide UI closing the queue and ending active drags, `More Settings` closing the queue, library header `...` page menu, and button-anchored menus that open above when needed without covering their button in short windows.
8. **Explorer single-instance new-tab forwarding (`846530a`)** — Files launched from File Explorer (double-click, Open With) or the command line while wushang is already running forward via `WM_COPYDATA` (scoped per `WUSHANG_HOME`) into a new tab in the running window and bring it to the foreground.
9. **FFmpeg WMV/WMA + PNG decoder rebuild and helper cleanup** — Rebuilt Windows FFmpeg 9.0.2 DLLs via WSL (`scripts/build-ffmpeg.sh`) with `png`, `wmv1`, `wmv2`, `msmpeg4v1`, `msmpeg4v2`, `vc1image`, `wmv3image`, `wmav1`, `wmav2`, `wmapro`, `wmalossless`, and `wmavoice`; deduplicated `open_entry` and `toggle_favorite` in `src/main.rs`; updated `WINDOWS.md`.

## Validation

- **Automated test suite (`cargo test`):** 275 passed, 0 failed, 1 ignored (`audio::tests::plays_through_the_device`), including `thumbs::tests::bundled_ffmpeg_has_windows_media_and_png_decoders`.
- **Formatting (`rustfmt --edition 2024 --check`):** clean on all modified Rust source files.
- **Release build (`cargo build --release`):** succeeded cleanly with freshly rebuilt FFmpeg DLLs copied by `build.rs`.
