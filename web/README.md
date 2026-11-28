# ytdl-sub Web

A self-hosted Axum frontend for reading an existing subscriptions file, checking it with ytdl-sub, and starting a manual run. The subscriptions page shows the raw YAML and the first diagnostic from the installed ytdl-sub version. Each run uses the existing CLI and can download, update, or delete media according to the configured subscriptions.

The subscriptions page shows sources, inherited input and output settings, and the number of entries in each download archive. YouTube subscriptions show the channel artwork saved by ytdl-sub, with an initial when artwork is unavailable. Use the **Selection** toggle to choose **All**, **Selected**, or **Filtered**, then click the download icon. The run form defaults to **Dry run**. It can contact sources and use cookies to fetch metadata, while skipping media downloads. Run history records the selected mode and names.

Use the filter control above the list to narrow the loaded subscriptions by category or by a saved input or output profile. Categories come from the first ytdl-sub group label. Profile filters use an explicit assignment when present and also match inherited settings that produced an imported profile. **Select all visible** checks the current list, and a category checkbox checks its visible subscriptions. Under **Get**, **Run selected** uses checked rows, **Run filtered** uses the active filter, and **Run all** uses the full file. Open **Settings** to inspect the subscription file's read-only `__preset__` block.

When subscription editing is enabled, use the **Add** section to save a YouTube channel or playlist to the configured YAML. Enter a custom name or leave it blank to use the channel handle, channel ID, or playlist ID. The writer looks for a group in the chosen category that already supplies the selected settings and adds a single URL line when it finds one. If the closest group needs per-subscription overrides, it writes those under that group. The writer can use a top-level entry for categories without an editable group. A profile that needs to replace an inherited YAML list can be rejected because ytdl-sub merges lists additively.

With subscription editing enabled, open **Raw YAML → Preview normalized YAML** to convert a mixed file to a consistent format. Each subscription becomes a top-level entry with explicit presets and a category override. The preview preserves global settings, effective subscription definitions, and run order. It replaces existing YAML comments and grouping with brief generated comments only after you select **Replace subscription YAML**. Editing the source or configuration after preview requires a fresh preview.

The list shows categories and their subscriptions in A–Z order. Each row can start an exact single-subscription run with the current run mode. With editing enabled, its delete button removes the subscription definition from the YAML after confirmation. Its media and download archive stay on disk.

Use **Rename** in the subscription editor to carry its profile assignments forward and retain the existing archive filename. The frontend checks the resolved source and output paths before saving. If a preset uses the name in an output path, the rename is blocked.

If you delete and re-add a subscription for the same source, ytdl-sub may look for a new archive because its default filename contains the subscription name. To keep the existing history, retain the output directory and set `output_options.download_archive_name` on that subscription to the exact existing archive filename before running it. For example, a subscription renamed from `ExampleChannel` can keep `download_archive_name: ".ytdl-sub-ExampleChannel-download-archive.json"`. Check the archived count before starting a download. Reuse an archive only for the same subscription and source.

The **Settings** page lets you define named input and output profiles using YAML. Copy the relevant settings from a subscription to use its inherited values as a starting point. Input profiles support format preferences, date and match filters, and subtitles. Output profiles support destinations, naming, retention, and selected post-processing options. Use the edit icon on a subscription to open its settings and assign either kind independently. Subscriptions inherit the YAML settings for fields a profile leaves unspecified.

At startup the app saves settings shared by two or more subscriptions as named profiles. The extractor looks for shared format, date and subtitle settings as well as output paths, naming, retention, chapters, thumbnail embedding, and audio extraction. Archive identity, custom metadata tags, and source-specific presets stay with their subscriptions. Imported profiles become available for selection. Startup preserves existing assignments and remembers previous imports so removing an imported profile does not bring it back on restart.

The frontend stores definitions and assignments in `profiles.sqlite3` in the web history directory. On first startup it imports any existing `profiles.json` and keeps that file as a backup. Profile names are unique within each category. Renaming updates existing assignments, and deleting a profile requires clearing or reassigning all subscriptions that use it.

Selected runs and runs with profile overrides use a temporary YAML file validated with the installed ytdl-sub loader. Cron reads the original YAML. The CLI identifies an archive by its output directory and archive name, so test profile changes that affect paths or retention with a dry run before a regular run.

In **Settings → Schedules**, create a schedule by choosing a time and days of the week. Assign one schedule in the subscription's **Add** or **Edit** controls. **No schedule** leaves a subscription available for manual runs. Deleting a schedule clears its assignments. The app stores schedules and assignments in `profiles.sqlite3` and labels scheduled downloads in run history.

Schedules use the server's time zone. Compose defaults to UTC. For example, use `WEB_TIMEZONE=Europe/Berlin web/dev up` for the local preview, or set `WEB_TIMEZONE=Europe/Berlin` in the NAS Compose environment before recreating the container. When a schedule becomes due during another run, it waits in memory. Missed times during downtime are skipped and the queue is cleared on restart. **Run history → Scheduled downloads** shows the last seven days of successful and failed runs and warns when a schedule comes due while its previous run is active or already waiting.

Run history lives in its own directory. Each run stores UTC timestamps, the exit code or terminating signal, and separate stdout and stderr files. The console updates every two seconds while a run is active and shows up to the final 128 KiB of each stream. Completed runs persist across restarts. A run that was still active at shutdown is marked interrupted when the server starts again. The server accepts one active run per history directory. History files accumulate until the operator removes them.

The frontend has no login and displays configuration and log contents. Keep it on loopback or put it behind an authenticated reverse proxy before granting other hosts access.

## Rust and Python boundary

Rust handles HTTP, scheduling, run history, subscription edits, and SQLite. For edits, Python uses PyYAML and ytdl-sub to return source ranges and configuration-aware replacement fragments. Rust selects a candidate, applies it to the source, asks the installed ytdl-sub loader to validate the result, and saves it atomically. Normalization uses the same validation path.

Rust runs the media preview, approval, archive update, and recovery workflow. It fetches YouTube publication dates, manages the episode and publication databases, and generates NFOs. Python resolves media settings and calls yt-dlp with the subscription’s downloader settings when Rust needs to check the Shorts tab. The ytdl-sub CLI still handles downloads.

## Local development

### Persistent Docker preview

Run from the repository root on Linux with Docker Compose and curl. The server builds the subscription catalog before it reports ready. Subscriptions and Settings then reuse it. Editing the YAML or config triggers revalidation, and downloads or media updates refresh archive counts and artwork in the background. The first start builds the development image and compiles Rust. The preview mounts the checkout and reuses the Cargo cache and debug build artifacts on subsequent reloads.

```sh
web/dev up
web/dev reload
web/dev test
```

Open <http://127.0.0.1:8082>. `web/dev reload` recompiles changed code, templates, or adapter files and waits for the server to start. Use it once you're done with any active download. `web/dev logs` follows server logs and `web/dev down` stops the dev service. `web/dev test real` also runs the tests that invoke the installed ytdl-sub loader.

The default fixture writes additions to `examples/test_subscriptions.yaml`. On first start it seeds an isolated media directory from the previous local preview fixture under `web/smoke/test-preview/profile-fixture`. To use an existing ytdl-sub library as the seed on a fresh checkout, point the command to the mounted directory containing `channels/` and `config/config.yaml`.

```sh
YTDL_DEV_NAS_ROOT=/path/to/mounted/ytdl-sub web/dev up
```

The dev launcher copies the config, top-level archive JSON files, and saved `poster.jpg` artwork. It can copy a cookie export from a local file specified with `YTDL_DEV_COOKIES`. Dev downloads and archive changes stay in the isolated fixture. `YTDL_DEV_SUBSCRIPTIONS` can point to another subscription file on first start or when recreating the service with `web/dev up`. To refresh artwork for an existing fixture, run `YTDL_DEV_NAS_ROOT=/path/to/mounted/ytdl-sub web/dev artwork`.

Use `web/dev up synthetic` for a writable copy of a small offline dataset with a simulated download command, or `web/dev up real` to switch back. Both modes share the build cache and have separate fixture data and history under the Git-ignored `web/smoke/dev/` directory.

### Native commands

Run these commands from the repository root on Linux with Rust 1.90 or later, Python 3.11 or later with `venv`, and FFmpeg installed.

```sh
python3 -m venv web/.venv
web/.venv/bin/python -m pip install -e .
cargo test --locked --manifest-path web/Cargo.toml
YTDL_WEB_PYTHON="$PWD/web/.venv/bin/python" \
  cargo test --locked --manifest-path web/Cargo.toml \
  --test milestone real_validator -- --ignored
```

Start a server with a malformed test file so you can exercise the live CLI without downloading media.

```sh
mkdir -p web/smoke/local
printf 'bad: [\n' > web/smoke/local/subscriptions.yaml
YTDL_WEB_WORK_DIR="$PWD/web/smoke/local" \
YTDL_WEB_PYTHON="$PWD/web/.venv/bin/python" \
YTDL_WEB_EXECUTABLE="$PWD/web/.venv/bin/ytdl-sub" \
  cargo run --locked --manifest-path web/Cargo.toml
```

Open <http://127.0.0.1:8080>. The page should show a YAML error and let you expand the raw file. Keep **Dry run** and **All** selected, then click the download icon. The run page should show a nonzero exit code and captured output. Stop and restart the server with the same command, then check **Run history** for the saved result.

| Variable | Default |
| --- | --- |
| `YTDL_WEB_BIND` | `127.0.0.1:8080` |
| `YTDL_WEB_WORK_DIR` | Launch directory. Also the subprocess working directory. |
| `YTDL_WEB_SUBSCRIPTIONS` | `subscriptions.yaml` |
| `YTDL_WEB_CONFIG` | When unset, use `config.yaml` if present, then ytdl-sub defaults. |
| `YTDL_WEB_HISTORY_DIR` | `.history` |
| `YTDL_WEB_EXECUTABLE` | `ytdl-sub` on PATH |
| `YTDL_WEB_PYTHON` | `python3` on PATH, with the same ytdl-sub version installed |
| `YTDL_WEB_ALLOW_SUBSCRIPTION_WRITES` | Disabled. Set to `1` to enable adding subscriptions. |

Relative YAML and history paths resolve from the work directory. Relative executable paths containing a directory component resolve from the launch directory. With editing enabled, the frontend user needs write access to the subscription file's parent directory to validate and atomically replace the file.

## Docker smoke test

Run from the repository root on an amd64 or arm64 host with Docker Engine and Compose v2. The image builds the Rust frontend and uses the published headless Ubuntu ytdl-sub image for Python, FFmpeg, and the CLI. Compose starts the frontend directly.

```sh
set -eu
export WEB_WORK_DIR="$PWD/web/smoke/docker/work"
export WEB_HISTORY_DIR="$PWD/web/smoke/docker/history"
export WEB_MEDIA_DIR="$PWD/web/smoke/docker/media"
export WEB_SUBSCRIPTIONS="$PWD/web/smoke/docker/subscriptions.yaml"
export WEB_CONFIG="$PWD/web/smoke/docker/config.yaml"
export WEB_UID="$(id -u)" WEB_GID="$(id -g)"
export WEB_HOST=127.0.0.1 WEB_PORT=8081

mkdir -p "$WEB_WORK_DIR" "$WEB_HISTORY_DIR" "$WEB_MEDIA_DIR"
printf 'bad: [\n' > "$WEB_SUBSCRIPTIONS"
printf '{}\n' > "$WEB_CONFIG"
before="$(cksum < "$WEB_SUBSCRIPTIONS")"
base="http://$WEB_HOST:$WEB_PORT"
compose() { docker compose -p ytdl-web-smoke -f web/compose.yaml "$@"; }
compose up --build -d
trap 'compose down' EXIT

page="$(curl -fsS --retry 20 --retry-all-errors --retry-delay 1 "$base/")"
printf '%s\n' "$page" | grep -F 'YAML parse or document error'
token="$(printf '%s\n' "$page" | sed -n 's/.*name="token" value="\([^"]*\)".*/\1/p')"
test -n "$token"
location="$(curl -fsS -o /dev/null -w '%{redirect_url}' --data-urlencode "token=$token" --data-urlencode "mode=dry_run" "$base/runs")"
test -n "$location"
for attempt in $(seq 1 20); do
  detail="$(curl -fsS "$location")"
  case "$detail" in
    *'Exited unsuccessfully'*) break ;;
  esac
  sleep 1
done
printf '%s\n' "$detail" | grep -F '<dt>Exit code</dt><dd>1</dd>'
compose exec -T web sh -c 'test ! -w /work/subscriptions.yaml'
test "$before" = "$(cksum < "$WEB_SUBSCRIPTIONS")"

compose restart web
curl -fsS --retry 20 --retry-all-errors --retry-delay 1 "$location" |
  grep -F 'Exited unsuccessfully'
```

For a NAS deployment, set the same Compose variables to absolute NAS paths, with `WEB_UID` and `WEB_GID` set to the non-root account that can read the YAML files and write to the work, history, and media directories. Run `docker compose -f web/compose.yaml up --build -d` from the checkout. The subscription and config files appear under `/work`. Configure media outputs under `/media`, or add mounts matching absolute paths in your existing config. Relative paths resolve under `/work`. Use a dedicated history directory on the NAS. After replacing a bind-mounted YAML file by rename on the host, recreate the container to pick up the new file. Set `YTDL_SUB_IMAGE` to an upstream Ubuntu image tag or digest to pin the ytdl-sub version.

To enable adding subscriptions on the NAS, use the editing override with the same `WEB_SUBSCRIPTIONS` used for the main Compose file. The override binds the parent directory so the frontend and cron can observe atomic replacements.

```sh
export WEB_SUBSCRIPTIONS_DIRECTORY="$(dirname -- "$WEB_SUBSCRIPTIONS")"
export WEB_SUBSCRIPTIONS_FILENAME="$(basename -- "$WEB_SUBSCRIPTIONS")"
docker compose -f web/compose.yaml -f web/compose.edit.yaml up --build -d
```

## New YouTube downloads for Plex and Jellyfin

Set `__preset__.overrides.web_youtube_tv_library: "."` in your subscription YAML for year-based TV presets with one YouTube channel or playlist. This keeps the existing show folder and adds year-based seasons inside it. Keep Plex and Jellyfin pointed at the existing library root, `channels` in the dev fixture. A named subdirectory such as `youtube-tv` is also supported for an isolated library on the same filesystem.

After a successful frontend **Download** run, the tool moves newly downloaded media and sidecars, writes NFOs, and updates the relative file paths in the original ytdl-sub archive. Keep the downloader's JSON sidecars enabled. The first run records the existing archive entries so they can be migrated one subscription at a time. Dry runs skip the layout update. Keep the web history directory's `episode-numbers.sqlite3` to preserve the episode numbers. Plain `ytdl-sub sub` skips this step.

To migrate existing files, open a subscription's **Edit** panel and choose **Preview updates to existing media**. Review the moves, archive, NFO paths, and any conflicts before selecting **Apply updates**. Keep other ytdl-sub processes paused while applying. The tool moves media by linking and unlinking files on the same filesystem, so the output filesystem must support hard links. A journal beside the archive lets **Resume interrupted move** finish an interrupted operation. Earlier copy-based exports remain where they were created. Scan the existing player library and refresh metadata after migration. Check watched status and playback progress for one show before migrating the rest because the players may assign new item identities to renamed episodes.

Enable **YouTube Data API v3** on a Google Cloud project, then save the key under **Settings → General → YouTube episode numbering**. The key is stored in a private file in the web history directory and takes effect without restarting. A key set in `YTDL_WEB_YOUTUBE_API_KEY` still works when there is no key saved in Settings. With the key, the tool uses UTC publication dates for seasons and NFO air dates, and ranks new episodes among the visible videos in the channel's uploads playlist or the subscribed playlist. It uses the Shorts tab to exclude Shorts from publication ranks. It caches publication metadata in SQLite and refreshes when a newly downloaded ID is missing or an explicit renumbering is requested. Existing episode assignments stay stable until confirmed renumbering. Without a key, normal updates and downloads assign numbers from the local archive as before. An API error is reported rather than switching date rules mid-season.

The development subscription YAML also sets the ytdl-sub match filter `original_url!*=?youtube.com/shorts/ & playlist_webpage_url!~=?youtube[.]com/[^?]+/shorts(?:[/?]|$)`. This skips entries identified as Shorts by their source URL while keeping livestreams eligible. Custom playlists can expose Shorts as regular watch URLs. The publication lookup still excludes those IDs when it can find them in the uploader's Shorts tab.

Use **Preview episode renumbering** in a subscription's **Edit** panel to rank a season by YouTube publication time. Renumbering requires an API key. The publication preview also lists any moves between years. The scan runs in the background and can take several minutes for a large channel or playlist. It downloads metadata only. Numbers include visible uploads that your download filters skipped. The preview lists changes to archived episodes, along with file and NFO paths. Applying requires acknowledging the possible loss of watched status and playback progress in Plex or Jellyfin. The app rechecks the ranking before applying, and it blocks the update if an archived video in that season is absent from the listing. Regular downloads and **Apply updates** keep existing assignments.

## Local Plex and Jellyfin metadata pilot

The pilot exports a channel from existing ytdl-sub videos and their `.info.json` files. Run this from the repository root with Python 3.11 or newer:

```sh
python3 web/scripts/export_media_pilot.py \
  '/path/to/channels/Example Show' \
  web/smoke/media-pilot
```

Add `web/smoke/media-pilot/library` as a separate TV Shows library in Jellyfin. Disable online providers and the YouTube plugin for this test library to see the local NFO results. In Plex Media Server 1.43.1 or newer, add a separate TV Shows library using **Plex NFO Series**. For a NAS-hosted server, copy or mount the exported `library` folder where that server can read it.

The export copies media and artwork, writes show and episode NFOs, and keeps its numbering database alongside the library. Keep `episode-numbers.sqlite3` to reuse the assigned numbers on subsequent exports. The exporter adds new videos but leaves previously exported episodes available when the source removes them. Raw `.info.json` files and ytdl-sub archives stay with the source library. This export is a local metadata test for channel downloads. It runs separately from the downloader.
