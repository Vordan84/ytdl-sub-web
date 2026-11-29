# Architecture and data storage

[Open the current architecture diagram](architecture-current.svg). It shows the production Compose layout. The browser talks to the Rust/Axum process. Rust owns authentication, scheduling, run history, secret storage, and media updates. It invokes Python for ytdl-sub configuration resolution and validation, and to check Shorts through yt-dlp. Downloads go through the ytdl-sub CLI. Plex and Jellyfin read the resulting media library.

## Production mounts

| Data | Host or Docker location | Container location | Format |
| --- | --- | --- | --- |
| Subscription definitions | File selected by `WEB_SUBSCRIPTIONS` | `/work/subscriptions.yaml` | YAML. It includes source URLs, categories or group labels, preset choices, and file-wide `__preset__` overrides. |
| ytdl-sub configuration | File selected by `WEB_CONFIG` | `/work/config.yaml` | YAML. Named presets, downloader options, output paths, and references to files such as cookies depend on the deployment. |
| Working files | Directory selected by `WEB_WORK_DIR` | `/work` | The process working directory. Relative config and output paths are resolved from here. ytdl-sub may create temporary files here or under its configured working directory. |
| Frontend state | Directory selected by `WEB_HISTORY_DIR` | `/history` | Four SQLite databases, one subdirectory per run, and a lock file. See the inventories below. |
| Media library | Directory selected by `WEB_MEDIA_DIR` | `/media` | Videos, artwork, subtitles, metadata sidecars, and ytdl-sub archive files. The effective options in YAML decide the actual output directory and filenames. |
| Encryption master key | Compose project’s `secret-key` volume | `/vault-key/master-key` | 32 random bytes stored as 64 hexadecimal characters in a file with mode `0600`. The web service mounts the volume read-only. |
| Optional supplied master key | Host file selected by `WEB_SECRETS_KEY_FILE` when using `compose.secrets.yaml` | `/run/secrets/ytdl-master-key` | Same hex format. The override supplies a read-only file and skips automatic generation. Native or custom deployments can point `YTDL_WEB_SECRETS_KEY_FILE` at a key file directly. |

The base Compose file exposes the two YAML inputs read-only. The optional editing override mounts a writable subscription directory at `/subscriptions`, so the web app can validate proposed edits and replace the YAML atomically. The config stays read-only in that layout. Profiles and schedule assignments are applied by the web app, with scoped run snapshots as needed.

## Databases under `/history`

| File | Contents and representation |
| --- | --- |
| `auth.sqlite3` | `admin` has one username and an Argon2id password hash with its salt and parameters. `sessions` holds SHA-256 digests of session tokens, per-session CSRF UUIDs, and expiry times as Unix seconds. The browser holds the opaque session token in an HTTP-only cookie. `password_recovery` holds the digest and expiry of the current one-time terminal recovery code. Session records survive a restart until expiry or revocation. A successful password reset revokes every session. |
| `secrets.sqlite3` | The `secrets` table holds names as text and nonces and ciphertext as binary blobs. The YouTube API key is saved under `youtube-data-api-key`. AES-256-GCM authenticates each value and binds it to its name. A separate encrypted check record verifies that the supplied master key matches the database. The key itself lives in the separate mount. |
| `profiles.sqlite3` | `input_profiles` and `output_profiles` hold names and settings as YAML text. `assignments` links subscriptions to named profiles. `schedules` stores UUIDs, names, local times and a weekday bitmask. `schedule_assignments` stores one row per subscription and schedule UUID pair. `scheduler_settings` holds the optional IANA time-zone name. `schedule_events` holds timestamps as Unix seconds, messages, warning flags and optional run UUIDs. `imported_shared_profiles` records settings already considered for automatic import. |
| `episode-numbers.sqlite3` | `episodes` stores a series ID, video ID, year, number, and assigned filename stem. `export_baseline` stores each archive path and its initial video IDs as JSON text. `export_folders` maps a library and series to a chosen folder. `youtube_publications` caches publication timestamps, titles, and Shorts IDs as JSON text. |

The seven-day schedule report combines stored schedule events and per-run history. Captured logs stay in files, and delayed schedule occurrences stay in memory.

## Run files and transient state

| Path or state | Format and purpose |
| --- | --- |
| `/history/<run UUID>/run.json` | JSON with run mode, selected names or name filter, optional schedule name, UTC start and end timestamps, process exit code or terminating signal, error, and interruption status. |
| `/history/<run UUID>/stdout.log`, `stderr.log` | Separate captured process streams. The console displays up to the last 128 KiB of each stream. |
| `/history/<run UUID>/selected.yaml` | Temporary, validated YAML snapshot for a scoped run or a run with profile overrides. The app removes it after normal completion. |
| `/history/.media-update-<UUID>.yaml` | Temporary single-subscription snapshot used by a metadata preview or update. Preview calculations also use a temporary SQLite copy of the episode database. |
| `/history/.lock` | OS file lock that prevents two web instances from opening the same history directory concurrently. |
| Process memory | Parsed subscription catalog, artwork lookup, one active run, pending schedule occurrences, the current renumbering job and result, and the login rate limiter. Pending scheduled work and previews disappear on restart. The catalog is rebuilt at startup. |

Temporary files can remain after an abrupt process exit. Run records and logs persist until removed. A run recorded as active at startup is marked interrupted.

## Files beside the media

| File | Format and purpose |
| --- | --- |
| Videos, subtitles, and artwork | Configured download formats and sidecars. Typical examples are MP4, MKV, SRT, JPEG, and WebP. |
| `*.info.json` | yt-dlp metadata, including the video ID, title, uploader or channel data, description, and upload date. The frontend uses these sidecars when generating metadata for existing downloads. |
| `.ytdl-sub-<subscription name>-download-archive.json` | Default name for the per-subscription archive, configurable in output options. JSON keyed by video ID with an archive date, extractor, file paths relative to the output directory, and an optional playlist index. ytdl-sub uses it to track downloads. |
| `<archive filename>.web-move.json` | Recovery journal for an interrupted media update. It carries the original archive hash, updated archive JSON, paths to move, affected video IDs, and optional episode assignments and NFO data. It is deleted after the archive and metadata writes finish. |
| `tvshow.nfo`, `Season <year>/season.nfo`, episode `*.nfo` | XML consumed by Plex and Jellyfin. Show and season NFOs can include the channel or playlist description. Episode NFOs carry the title, season and episode numbers, air date, description, and source URL. |

Episode numbers and stored file paths serve different purposes. Keep the media archive JSON with the media, and keep the episode database with the frontend history to preserve assignments. Keep any pending move journal beside its archive.

## Development preview and older data

- `web/dev up real` uses `examples/test_subscriptions.yaml` by default and mounts it under `/subscriptions`. The copied config is at `web/smoke/dev/real/config.yaml` on the host and `/inputs/config.yaml` inside the container.
- The preview’s work directory, history, media, and optional exported cookie files are under `web/smoke/dev/<mode>/`. Inside the container, its media directories are `/channels`, `/music`, and `/music_videos`. Its cookie directory is `/config/cookies`. The real and synthetic modes use separate histories and separate `web/smoke/dev/master-keys/<mode>` key files. The master key mounts at `/run/secrets/ytdl-master-key`.
- Early trial builds stored a recovery address and email verification tables in `auth.sqlite3`. The current schema migration removes those fields and tables when it enables terminal-code recovery.
- Older histories may still contain `profiles.json`. The app imports it when it creates the SQLite profile database and leaves the old JSON as a backup.
- On startup with a master key, the app migrates a legacy `/history/.youtube-api-key` plaintext file to the encrypted SQLite record. It verifies the encrypted copy before removing the file. Older backups made before migration can still contain that plaintext key.
- An operator-provided `YTDL_WEB_YOUTUBE_API_KEY` is an environment fallback when there is no saved key. It is deployment configuration, outside the encrypted database.

For a restore, keep the YAML inputs, the history directory, and the media library with its archives. Keep a protected backup of the matching master key or `secret-key` volume separately. A history backup by itself contains encrypted secret values. Restore media and archive files from a consistent point in time, especially if a move was interrupted.
