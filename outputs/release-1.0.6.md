# wushang 1.0.6 for Windows

Download the MSI to install or update wushang for your Windows account.
Use the ZIP to run it without installing.

- **Explorer single-instance tab forwarding:** Opening a file from File Explorer (double-click, Open With, or launching `wushang.exe <file>`) while wushang is already running opens it in a new tab in the existing window and brings it to the front instead of replacing what is playing. Passing multiple files together opens them in one new tab queued in order.
- **Expanded bundled codec coverage:** Rebuilt Windows FFmpeg 9.0.2 DLLs now include WMV 7/8 (`wmv1`, `wmv2`), MS-MPEG-4 v1/v2, `vc1image`, `wmv3image`, WMA 1/2/Pro/Lossless/Voice (`wmav1`, `wmav2`, `wmapro`, `wmalossless`, `wmavoice`), and PNG album cover art decoding (`png`).
- **Conversion reliability:** Keeps converted audio and video timestamps aligned, recreates scalers and resamplers when video shape or PCM format changes mid-stream, flushes resampled tails, preserves outputs already finalizing on quit, and prevents stuck conversions from blocking shutdown.
- **Network feeds & updates:** Raises podcast feed limits to 32 MB, adds overall WinHTTP deadlines (180 s for feeds, 30 min for update downloads), deduplicates Radio Browser stations in linear time, and resolves relative feed links against the final redirected URL.
- **Thumbnails & subtitles:** Bounds the on-screen thumbnail LRU cache while preserving visible items, retries unreadable files after 30 s, shuts down worker threads without blocking quit, allows picture subtitle tracks past the 64 MB text cap, caches bitmap captions by pixel identity, and loads dropped subtitle files onto the active video or connecting stream.
- **Playback & queue fixes:** Continues playing audio when a file's video stream cannot decode, stops reverse playback when the sleep timer expires, skips missing queue entries cleanly (including background Repeat All), and retains items added or dropped onto a connecting stream.
- **UI & menu polish:** Clamps library and Settings scrolling to content bounds, upgrades library search to a full `TextField` with cut/copy/paste and focus handoff back to the player, adds clipboard shortcuts to Settings search, closes the queue with Hide UI and More Settings, anchors button menus cleanly above or below their trigger without covering it, adds the library header `...` page menu, and fixes content-keyed queue selection and mini-queue drags.

Validation passed **275 automated tests** (0 failed, 1 ignored audible-device test), end-to-end **ExtraCursor** runtime checks across all core workflows, and WiX MSI validation.

### SHA-256 Checksums
- `wushang-1.0.6-windows-x64.msi`: `f698ca745d1495c6e091d5d107d0fb5c5930eb8563f86179e5165637d0dc778c`
- `wushang-1.0.6-windows-x64.zip`: `9028a911fa5deafd1eeb8e45de340feb5d6114c5487bb2aa7471fa4f8d07ddca`
