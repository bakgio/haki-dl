# 0.4.0 (Dec 27, 2026)

## New features

- Parse extended M3U playlists, select IPTV channels by ID, and record multiple channels independently.
- Resume interrupted HTTP downloads when the server confirms the same file and byte range. Large downloads can fetch ranges in parallel and write them in order.
- Inspect and select sections with `--vod-list-parts`, `--vod-select-parts`, and `--vod-drop-parts`. Start live recordings from a lookback or timestamp with `--live-catchup`.
- Save CLI defaults in a configuration file, load arguments from `@FILE`, generate shell completions, and control cookies, HTTP versions, and network interfaces.
- Use `doctor` to check installed tools and `concat`, `merge`, or `mux` to process local files. Preview file operations with `--dry-run`.
- Use `DownloadSession::run()` to stream progress without retaining the event history. Use `start()` when you need the full ordered history.

## Fixes and improvements

- Resolve HLS playlist variables and session keys, preserve linked audio and subtitle selections across playlist refreshes, and handle initialization changes at discontinuities.
- Keep DASH tracks and timestamps consistent across periods, segment indexes, and range cuts. Respect per-track clocks and repeated chunks in Smooth Streaming.
- Recover delayed live segments while continuing to poll for new media. Preserve recording order across sequence resets and report incomplete recordings when segments expire.
- Update to `mp4forge` 0.9.0, preserve fragmented MP4 timing across joins, and keep WebVTT and TTML captions aligned with retained media.
- Reject truncated transfers and protect existing output files during cancellation, failed merges, and concurrent downloads.
- Improve async cancellation, preserve progress event order across concurrent workers, and keep JSON-RPC status consistent through pause and resume.

## Rust API migration

- Update exhaustive struct literals and patterns for new fields on `DownloadOptions`, `StreamFilter`, `Stream`, `Playlist`, `EncryptionInfo`, and `LiveStreamState`. Use constructors or `..Default::default()` where available. Existing serialized manifests can omit the new fields.
- Handle `LoadedSourceKind::Iptv` in exhaustive matches.

# 0.3.0 (Jun 11, 2026)

- Added the optional `rpc` feature with a haki-native JSON-RPC server over HTTP POST and WebSocket, including `RpcServer`, `RpcServerBuilder`, `RpcSessionManager`, token/basic/TLS configuration, CORS control, and request-size limits.
- Added RPC download/session methods for adding downloads, queue-aware pause/resume/removal, status/list queries, option changes, queued URI replacement, global stats/options, shutdown, method discovery, notification discovery, and `system.multicall`.
- Added structured RPC notifications for download start, pause, stop, completion, error, and live progress events with gid-based status fields.
- Added queue and concurrency controls so RPC callers can enqueue many downloads while limiting active non-blocking async work.
- Added CLI RPC server mode and matching options for listen address/port, auth, TLS, request size, CORS, queue mode, and max concurrent downloads while keeping the public CLI parse result semver-compatible.
- Updated the public examples to use auto-cleaned temporary workspaces with `tempfile::TempDir`.

# 0.2.0 (Jun 10, 2026)

- Added CLI missing-input handling, including the required-argument message and full help output when no input is provided.
- Reworked CLI help rendering, value placeholders, aligned descriptions, wrapped long descriptions, and expanded `--morehelp` text for mux, import, selection, and range options.
- Preserved forced ANSI console behavior for redirected output so redirected console runs can still validate colored output when explicitly requested.
- Fixed ffmpeg concat-demuxer merge planning to use absolute, normalized input paths for portable generated concat lists.
- Enabled the release workflow semver check as a non-blocking pre-1.0 gate and made release binary/release jobs wait for it.

# 0.1.0 (Jun 8, 2026)

- Initial crate release
