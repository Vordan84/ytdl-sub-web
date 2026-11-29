# ytdl-sub Web

A self-hosted Axum frontend for reading an existing subscriptions file, checking it with ytdl-sub, and starting a manual run. The subscriptions page shows the raw YAML and the first diagnostic from the installed ytdl-sub version. Each run uses the existing CLI and can download, update, or delete media according to the configured subscriptions.

[Architecture diagram](architecture-current.svg) · [Data storage reference](STORAGE.md)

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

In **Settings → Schedules**, create a schedule by choosing a time and days of the week. Choose an initial schedule in **Add**, or select any number of schedules in the subscription’s **Edit → Schedules** section. Leaving all schedules unchecked makes the subscription manual-only. Each assigned schedule runs independently. Deleting a schedule removes only its own assignments. The app stores schedules and assignments in `profiles.sqlite3` and labels scheduled downloads in run history.

Choose a time zone at the top of **Settings → Schedules**. The dropdown groups representative cities by standard UTC offset and shows their current local times. The saved choice applies to all schedules immediately and follows daylight saving rules. **Server default** uses the container's time zone, which Compose sets to UTC unless you provide `WEB_TIMEZONE`. Changing the selection does not start a run for the current minute or catch up on missed runs. When a schedule becomes due during another run, it waits in memory. Missed times during downtime are skipped and the queue is cleared on restart. **Run history → Scheduled downloads** shows the last seven days of successful and failed runs and warns when a schedule comes due while its previous run is active or already waiting.

Run history lives in its own directory. Each run stores UTC timestamps, the exit code or terminating signal, and separate stdout and stderr files. The console updates every two seconds while a run is active and shows up to the final 128 KiB of each stream. Completed runs persist across restarts. A run that was still active at shutdown is marked interrupted when the server starts again. The server accepts one active run per history directory. History files accumulate until the operator removes them.

On a fresh install, open the frontend and create the first admin with a username and password. Complete setup on your trusted network before making the instance reachable from elsewhere. The first account closes setup. The app stores the password as an Argon2id hash and keeps active browser sessions in `auth.sqlite3` under the history directory. Sessions expire after 12 hours or on sign-out.

For a NAS deployment, serve the frontend through an HTTPS reverse proxy and leave the cookie defaults enabled. The loopback-only development Compose file enables HTTP cookies. You can also set `YTDL_WEB_INSECURE_HTTP=1` explicitly for a loopback smoke test.

### Password recovery

Open **Forgot password?** on the sign-in page. From the deployment checkout, run the following with the same Compose configuration as the running container.

```sh
docker compose -f web/compose.yaml exec -T web ytdl-sub-web create-recovery-code
```

For the local preview, run `web/dev recovery-code`. Paste the code printed to your terminal and choose a new password. The code expires after 15 minutes, and generating another code replaces it. The app stores a hash of the code and consumes it when the reset succeeds. All existing sessions are revoked when the password changes.

You can also reset the password directly from the terminal.

```bash
read -r -s -p 'New admin password: ' new_password
printf '\n'
printf '%s\n' "$new_password" | docker compose -f web/compose.yaml exec -T web ytdl-sub-web reset-admin-password
unset new_password
```

## Encrypted secret store

The app encrypts saved secrets in `secrets.sqlite3` under the web history directory. The Docker development launcher generates a separate master key for each preview mode outside the history directory. The API key form remains under **Settings → General → YouTube episode numbering**.

For a NAS deployment, the standard Compose file creates a random master key on the first start and stores it in the project’s `secret-key` Docker volume. The initializer writes it with mode `0600`, and the web service mounts the volume read-only. Use the same Compose project name on subsequent starts to reuse its volume.

```sh
docker compose -f web/compose.yaml up --build -d
```

Keep a protected backup of the key volume separate from the web history backup. Restoring `secrets.sqlite3` requires the corresponding master key. If the encrypted database exists and its master key is missing, startup stops and asks for the original key. Ordinary container recreation keeps the volume. Removing the volume, including with `docker compose down -v`, removes its master key.

To supply an existing master key instead, set `WEB_SECRETS_KEY_FILE` to its path on the host and use the override. Keep the file outside the history directory and make it readable by `WEB_UID`.

```sh
export WEB_SECRETS_KEY_FILE=/path/to/private/ytdl-master-key
docker compose -f web/compose.yaml -f web/compose.secrets.yaml up --build -d
```

For a native service or a custom container configuration, set `YTDL_WEB_SECRETS_KEY_FILE` to the readable key file inside that environment. The file contains 32 random bytes encoded as 64 hexadecimal characters, as produced by `openssl rand -hex 32`.

On startup with a master key, the app imports an existing `.youtube-api-key` file, verifies the encrypted copy, and removes the plaintext file. If the keys differ, it keeps both and reports the conflict. Existing backups may still contain the old plaintext file. An operator-supplied `YTDL_WEB_YOUTUBE_API_KEY` remains a fallback. To move that key into the store, save it in Settings and remove it from the deployment environment.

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
YTDL_WEB_INSECURE_HTTP=1 \
YTDL_WEB_WORK_DIR="$PWD/web/smoke/local" \
YTDL_WEB_PYTHON="$PWD/web/.venv/bin/python" \
YTDL_WEB_EXECUTABLE="$PWD/web/.venv/bin/ytdl-sub" \
  cargo run --locked --manifest-path web/Cargo.toml
```

Open <http://127.0.0.1:8080> and create the admin if this is the first start. The subscriptions page should show a YAML error and let you expand the raw file. Keep **Dry run** and **All** selected, then click the download icon. The run page should show a nonzero exit code and captured output. Stop and restart the server with the same command, then check **Run history** for the saved result.

| Variable | Default |
| --- | --- |
| `YTDL_WEB_BIND` | `127.0.0.1:8080` |
| `YTDL_WEB_INSECURE_HTTP` | Unset. Set to `1` for loopback HTTP testing. |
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
smoke="$(mktemp -d)"
export WEB_WORK_DIR="$smoke/work"
export WEB_HISTORY_DIR="$smoke/history"
export WEB_MEDIA_DIR="$smoke/media"
export WEB_SUBSCRIPTIONS="$smoke/subscriptions.yaml"
export WEB_CONFIG="$smoke/config.yaml"
export YTDL_WEB_INSECURE_HTTP=1
cookies="$smoke/cookies"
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

curl -fsS --retry 20 --retry-all-errors --retry-delay 1 "$base/healthz"
setup="$(curl -fsS -c "$cookies" "$base/setup")"
token="$(printf '%s\n' "$setup" | sed -n 's/.*name="token" value="\([^"]*\)".*/\1/p')"
test -n "$token"
curl -fsS -b "$cookies" -c "$cookies" -o /dev/null --data-urlencode "token=$token" \
  --data-urlencode 'username=smoke-admin' --data-urlencode 'password=smoke-test-password' \
  --data-urlencode 'confirmation=smoke-test-password' "$base/setup"
page="$(curl -fsS -b "$cookies" "$base/")"
printf '%s\n' "$page" | grep -F 'YAML parse or document error'
token="$(printf '%s\n' "$page" | sed -n 's/.*name="token" value="\([^"]*\)".*/\1/p')"
test -n "$token"
location="$(curl -fsS -b "$cookies" -o /dev/null -w '%{redirect_url}' --data-urlencode "token=$token" --data-urlencode "mode=dry_run" "$base/runs")"
test -n "$location"
for attempt in $(seq 1 20); do
  detail="$(curl -fsS -b "$cookies" "$location")"
  case "$detail" in
    *'Exited unsuccessfully'*) break ;;
  esac
  sleep 1
done
printf '%s\n' "$detail" | grep -F '<dt>Exit code</dt><dd>1</dd>'
compose exec -T web sh -c 'test ! -w /work/subscriptions.yaml'
test "$before" = "$(cksum < "$WEB_SUBSCRIPTIONS")"

compose restart web
curl -fsS --retry 20 --retry-all-errors --retry-delay 1 "$base/healthz"
curl -fsS -b "$cookies" "$location" |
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

Enable **YouTube Data API v3** on a Google Cloud project, then save the key under **Settings → General → YouTube episode numbering**. The key is encrypted in the web history database and takes effect without restarting. A key set in `YTDL_WEB_YOUTUBE_API_KEY` still works when there is no key saved in Settings. With the key, the tool uses UTC publication dates for seasons and NFO air dates, and ranks new episodes among the visible videos in the channel's uploads playlist or the subscribed playlist. It uses the Shorts tab to exclude Shorts from publication ranks. It caches publication metadata in SQLite and refreshes when a newly downloaded ID is missing or an explicit renumbering is requested. Existing episode assignments stay stable until confirmed renumbering. Without a key, normal updates and downloads assign numbers from the local archive as before. An API error is reported rather than switching date rules mid-season.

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
