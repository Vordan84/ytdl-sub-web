"""Offline integration test for season renumbering.

Run using the Python environment with ytdl-sub installed:
    python3 web/tests/renumber_season.py
"""

import json
import os
import runpy
import sqlite3
import tempfile
import unittest
from datetime import date
from pathlib import Path
from types import ModuleType
from xml.etree import ElementTree
from unittest.mock import Mock, patch


class SeasonRenumberingTest(unittest.TestCase):
    def test_data_api_paginates_and_ranks_publications(self):
        scripts = Path(__file__).resolve().parents[1] / "scripts"
        adapter = runpy.run_path(str(scripts / "validate_subscriptions.py"))
        exporter = ModuleType("media_exporter")
        exec((scripts / "export_media_pilot.py").read_text(), exporter.__dict__)
        api = Mock(side_effect=[
            {"items": [{"contentDetails": {"relatedPlaylists": {"uploads": "test-list"}}}]},
            {"nextPageToken": "next", "items": [
                {"contentDetails": {"videoId": "video000001", "videoPublishedAt": "2026-12-02T11:00:00Z"}},
            ]},
            {"items": [
                {"contentDetails": {"videoId": "video000002", "videoPublishedAt": "2026-12-02T12:00:00Z"}},
                {"contentDetails": {"videoId": "removed0001"}},
            ]},
        ])
        adapter["fetch_publication_catalog"].__globals__["youtube_api_request"] = api
        catalog, owners = adapter["fetch_publication_catalog"]("UC0123456789012345678901", None, "test-key")
        self.assertEqual(owners, {"UC0123456789012345678901"})
        self.assertEqual(api.call_args_list[1].kwargs["maxResults"], 50)
        self.assertEqual(api.call_args_list[2].kwargs["pageToken"], "next")
        self.assertNotIn("removed0001", catalog)
        late = [(date(2026, 12, 2), "video000002", {"title": "Late subscription"}, None)]
        with sqlite3.connect(":memory:") as database:
            adapter["prepare_export_database"](database)
            adapter["save_publication_catalog"](database, "channel-id", catalog, {"removed0001"})
            cached, shorts = adapter["publication_catalog"](database, None, "channel-id", None, "test-key", late)
            self.assertEqual(shorts, {"removed0001"})
            self.assertEqual(api.call_count, 3)
            numbers = adapter["reserve_publication_numbers"](database, exporter, "channel-id", late, cached)
            self.assertEqual(numbers["video000002"][:2], (2026, 2))

    @patch.dict(os.environ, {"YTDL_WEB_YOUTUBE_API_KEY": ""})
    def test_preview_and_apply_rank_filtered_uploads_without_changing_other_seasons(self):
        scripts = Path(__file__).resolve().parents[1] / "scripts"
        adapter = runpy.run_path(str(scripts / "validate_subscriptions.py"))
        exporter = ModuleType("media_exporter")
        exec((scripts / "export_media_pilot.py").read_text(), exporter.__dict__)
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            media = root / "channels"
            show = media / "Our show"
            show.mkdir(parents=True)
            history = root / "history"
            history.mkdir()
            archive = media / ".ytdl-sub-Our show-download-archive.json"
            original, earlier = "video000003", "video000004"
            descriptions = [
                (original, "Current title", "20260203"),
                (earlier, "Previous season", "20250101"),
            ]
            entries = {}
            for video_id, title, uploaded in descriptions:
                meta = {
                    "id": video_id,
                    "title": title,
                    "upload_date": uploaded,
                    "channel_id": "UC0123456789012345678901",
                    "channel": "Our show",
                }
                sidecar = show / f"{video_id}.info.json"
                sidecar.write_text(json.dumps(meta))
                video = show / f"{video_id}.mp4"
                video.write_bytes(video_id.encode())
                entries[video_id] = {
                    # Retention can use a different date than the real upload date.
                    "upload_date": "20251231" if video_id == original else uploaded,
                    "extractor": "youtube",
                    "file_names": [str(path.relative_to(media)) for path in (sidecar, video)],
                }
            archive.write_text(json.dumps(entries))
            yaml = root / "subscriptions.yaml"
            yaml.write_text(f"""__preset__:
  overrides:
    tv_show_directory: "{media}"
    web_youtube_tv_library: "."
  output_options:
    output_directory: "{media}"
Jellyfin TV Show by Date:
  "Our show": "https://www.youtube.com/@example"
""")
            update = adapter["media_update"]
            # Start with both episodes numbered 1 using the normal local archive update.
            initial = update(yaml, None, history, None, exporter)
            update(yaml, None, history, initial["approval"], exporter)
            old_archive = archive.read_bytes()
            old_paths = json.loads(old_archive)
            old_video = show / "Season 2026" / f"S2026E001 - Current title [{original}].mp4"
            self.assertTrue(old_video.is_file())

            with self.assertRaisesRegex(ValueError, "Set a YouTube Data API key"):
                update(yaml, None, history, None, exporter, year=2026)

            uploads = {
                original: ("2026-02-03T00:00:00+00:00", "Current title"),
                earlier: ("2025-01-01T00:00:00+00:00", "Previous season"),
                "video000001": ("2026-01-01T00:00:00+00:00", "Not downloaded"),
                "video000002": ("2026-01-01T12:00:00+00:00", "Also not downloaded"),
            }
            update.__globals__["fetch_publication_catalog"] = lambda *_: (dict(uploads), {"UC0123456789012345678901"})
            update.__globals__["channel_short_ids"] = lambda *_: {"video000009"}
            uploads["video000009"] = ("2026-01-15T12:00:00+00:00", "Short")
            with patch.dict(os.environ, {"YTDL_WEB_YOUTUBE_API_KEY": "test-key"}):
                plan = update(yaml, None, history, None, exporter, year=2026)
                self.assertEqual(plan["renumbering"], [
                    {"title": "Current title", "before": "S2026E001", "after": 3, "season": 2026}
                ])
                self.assertTrue(old_video.is_file())
                self.assertEqual(archive.read_bytes(), old_archive)
                uploads["video000000"] = ("2026-01-01T00:00:00+00:00", "Another upload")
                with self.assertRaisesRegex(ValueError, "Preview the update again"):
                    update(yaml, None, history, plan["approval"], exporter, year=2026)
                del uploads["video000000"]
                update(yaml, None, history, plan["approval"], exporter, year=2026)
            self.assertFalse(old_video.exists())
            new_archive = json.loads(archive.read_bytes())
            self.assertEqual(new_archive[earlier], old_paths[earlier])
            for path in new_archive[original]["file_names"]:
                self.assertTrue((media / path).is_file())
                self.assertIn("S2026E003", path)
            with sqlite3.connect(history / "episode-numbers.sqlite3") as database:
                rows = database.execute("SELECT year, number FROM episodes ORDER BY year, number").fetchall()
            self.assertEqual(rows, [(2025, 1), (2026, 1), (2026, 2), (2026, 3)])

            # An upload made public in the next year gets a cross-season preview.
            catalog = {
                original: ("2026-02-03T00:00:00+00:00", "Current title"),
                earlier: ("2026-01-01T00:00:00+00:00", "Previous season"),
                "video000001": ("2026-01-02T00:00:00+00:00", "Not downloaded"),
                "video000002": ("2026-01-03T00:00:00+00:00", "Also not downloaded"),
            }
            update.__globals__["fetch_publication_catalog"] = lambda *_: (dict(catalog), set())
            with patch.dict(os.environ, {"YTDL_WEB_YOUTUBE_API_KEY": "test-key"}):
                plan = update(yaml, None, history, None, exporter, year=2025)
                self.assertTrue(plan["publication_order"])
                self.assertIn(
                    {"title": "Previous season", "before": "S2025E001", "after": 1, "season": 2026},
                    plan["renumbering"],
                )
                update(yaml, None, history, plan["approval"], exporter, year=2025)
                no_changes = update(yaml, None, history, None, exporter, year=2026)
                self.assertEqual(no_changes["renumbering"], [])
                self.assertEqual(no_changes["approval"], "")

            archive_after = json.loads(archive.read_bytes())
            for path in archive_after[earlier]["file_names"]:
                self.assertTrue((media / path).is_file())
                self.assertIn("S2026E001", path)
                if path.endswith(".nfo"):
                    self.assertEqual(ElementTree.parse(media / path).findtext("aired"), "2026-01-01")



if __name__ == "__main__":
    unittest.main()
