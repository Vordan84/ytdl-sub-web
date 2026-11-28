# ytdl-sub Web

A self-hosted Axum frontend for reading an existing subscriptions file, checking it with ytdl-sub, and starting a manual run. The subscriptions page shows the raw YAML and the first diagnostic from the installed ytdl-sub version. Each run uses the existing CLI and can download, update, or delete media according to the configured subscriptions.

The run form defaults to **Dry run**. It can contact sources and use cookies to fetch metadata, while skipping media downloads. To narrow a run, enter a case-sensitive substring of a subscription name. An empty filter runs every subscription. Run history records the selected mode and filter.

Run history lives in its own directory. Each run stores UTC timestamps, the exit code or terminating signal, and separate stdout and stderr files. The console updates every two seconds while a run is active and shows up to the final 128 KiB of each stream. Completed runs persist across restarts. A run that was still active at shutdown is marked interrupted when the server starts again. The server accepts one active run per history directory. History files accumulate until the operator removes them.

The frontend has no login and displays configuration and log contents. Keep it on loopback or put it behind an authenticated reverse proxy before granting other hosts access.

## Local development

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

Open <http://127.0.0.1:8080>. The page should show the raw file and a YAML error. Keep **Dry run** selected and choose **Start run**, refresh the detail page, and check for a nonzero exit code and captured output. Stop and restart the server with the same command, then check **Run history** for the saved result.

| Variable | Default |
| --- | --- |
| `YTDL_WEB_BIND` | `127.0.0.1:8080` |
| `YTDL_WEB_WORK_DIR` | Launch directory. Also the subprocess working directory. |
| `YTDL_WEB_SUBSCRIPTIONS` | `subscriptions.yaml` |
| `YTDL_WEB_CONFIG` | When unset, use `config.yaml` if present, then ytdl-sub defaults. |
| `YTDL_WEB_HISTORY_DIR` | `.history` |
| `YTDL_WEB_EXECUTABLE` | `ytdl-sub` on PATH |
| `YTDL_WEB_PYTHON` | `python3` on PATH, with the same ytdl-sub version installed |

Relative YAML and history paths resolve from the work directory. Relative executable paths containing a directory component resolve from the launch directory. The frontend opens the subscriptions file for reading only. The Docker configuration also enforces read-only access at the mount level.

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

page="$(curl -fsS --retry 20 --retry-connrefused --retry-delay 1 "$base/")"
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
curl -fsS --retry 20 --retry-connrefused --retry-delay 1 "$location" |
  grep -F 'Exited unsuccessfully'
```

For a NAS deployment, set the same Compose variables to absolute NAS paths, with `WEB_UID` and `WEB_GID` set to the non-root account that can read the YAML files and write to the work, history, and media directories. Run `docker compose -f web/compose.yaml up --build -d` from the checkout. The subscription and config files appear under `/work`. Configure media outputs under `/media`, or add mounts matching absolute paths in your existing config. Relative paths resolve under `/work`. Use a dedicated history directory on the NAS. After replacing a bind-mounted YAML file by rename on the host, recreate the container to pick up the new file. Set `YTDL_SUB_IMAGE` to an upstream Ubuntu image tag or digest to pin the ytdl-sub version.
