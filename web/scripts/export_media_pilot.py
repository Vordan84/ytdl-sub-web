"""Export existing ytdl-sub downloads as a local NFO test library."""

import argparse
import json
import re
import shutil
import sqlite3
import tempfile
import xml.etree.ElementTree as ET
from contextlib import closing, contextmanager
from datetime import date
from pathlib import Path


def safe_title(title):
    cleaned = re.sub(r'[<>:"/\\|?*\[\]\x00-\x1f]', "_", title).strip(" .")
    return cleaned.encode("utf-8")[:150].decode("utf-8", errors="ignore").rstrip(" .") or "Untitled"


def read_videos(source):
    videos = []
    for sidecar in source.glob("*.info.json"):
        metadata = json.loads(sidecar.read_text(encoding="utf-8"))
        video_id = metadata["id"]
        if not re.fullmatch(r"[\w-]{11}", video_id, flags=re.ASCII):
            raise ValueError(f"Expected a YouTube video ID in {sidecar.name}")
        uploaded = date.fromisoformat(metadata["upload_date"])
        base = sidecar.name.removesuffix(".info.json")
        media = next((source / (base + ext) for ext in (".mp4", ".mkv", ".webm", ".m4v")
                      if (source / (base + ext)).is_file()), None)
        if media is not None:
            videos.append((uploaded, video_id, metadata, media))
    if not videos:
        raise ValueError("No videos with matching .info.json files found")
    if len(videos) != len({video_id for _, video_id, _, _ in videos}):
        raise ValueError("More than one input file has the same YouTube video ID")
    return sorted(videos, key=lambda video: (video[0], video[1]))


def reserve_numbers(database, series, videos):
    database.execute("""
        CREATE TABLE IF NOT EXISTS episodes (
            series TEXT NOT NULL,
            video_id TEXT NOT NULL,
            year INTEGER NOT NULL,
            number INTEGER NOT NULL CHECK(number BETWEEN 1 AND 9999),
            stem TEXT NOT NULL,
            PRIMARY KEY (series, video_id),
            UNIQUE (series, year, number)
        )
    """)
    with database:
        database.execute("BEGIN IMMEDIATE")
        for uploaded, video_id, metadata, _ in videos:
            if database.execute(
                "SELECT 1 FROM episodes WHERE series = ? AND video_id = ?", (series, video_id)
            ).fetchone():
                continue
            number, = database.execute(
                "SELECT COALESCE(MAX(number), 0) + 1 FROM episodes WHERE series = ? AND year = ?",
                (series, uploaded.year),
            ).fetchone()
            if number > 9999:
                raise ValueError(f"Season {uploaded.year} has used all 9,999 episode numbers")
            stem = f"S{uploaded.year}E{number:03d} - {safe_title(metadata['title'])} [{video_id}]"
            database.execute(
                "INSERT INTO episodes VALUES (?, ?, ?, ?, ?)",
                (series, video_id, uploaded.year, number, stem),
            )
    return {
        video_id: (year, number, stem)
        for video_id, year, number, stem in database.execute(
            "SELECT video_id, year, number, stem FROM episodes WHERE series = ?", (series,)
        )
    }


@contextmanager
def pending_file(destination):
    with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as file:
        pending = Path(file.name)
    try:
        yield pending
        pending.chmod(0o644)
        pending.replace(destination)
    finally:
        pending.unlink(missing_ok=True)


def copy_asset(source, destination):
    if source.is_file() and not destination.exists():
        with pending_file(destination) as pending:
            shutil.copyfile(source, pending)


def write_nfo(path, root_name, tags):
    root = ET.Element(root_name)
    for key, value in tags.items():
        if value is not None:
            ET.SubElement(root, key).text = str(value)
    ET.indent(root)
    with pending_file(path) as pending:
        ET.ElementTree(root).write(pending, encoding="utf-8", xml_declaration=True)


def export(source, pilot):
    videos = read_videos(source)
    metadata = videos[0][2]
    series = metadata["channel_id"]
    if not re.fullmatch(r"UC[\w-]{22}", series, flags=re.ASCII) or any(
        video[2]["channel_id"] != series for video in videos
    ):
        raise ValueError("Select a source directory containing one YouTube channel")
    title = metadata["channel"]
    with closing(sqlite3.connect(pilot / "episode-numbers.sqlite3")) as database:
        show = pilot / "library" / source.name
        export_series(show, series, title, videos, database)
    return show.parent


def export_series(show, series, title, videos, database, copy_media=True):
    channel_plot = next(
        (
            playlist["description"].strip()
            for _, _, entry, _ in reversed(videos)
            if isinstance(playlist := entry.get("playlist_metadata"), dict)
            and playlist.get("id") == series
            and isinstance(playlist.get("description"), str)
            and playlist["description"].strip()
        ),
        None,
    )
    show.mkdir(parents=True, exist_ok=True)
    numbers = reserve_numbers(database, series, videos)

    write_nfo(show / "tvshow.nfo", "tvshow", {"title": title, "studio": title, "plot": channel_plot})
    for artwork in ("poster.jpg", "fanart.jpg"):
        copy_asset(videos[0][3].parent / artwork, show / artwork)
    for year in sorted({numbers[video_id][0] for _, video_id, _, _ in videos}):
        folder = show / f"Season {year}"
        folder.mkdir(exist_ok=True)
        write_nfo(folder / "season.nfo", "season", {
            "title": f"Season {year}",
            "seasonnumber": year,
            "plot": channel_plot,
        })
    for uploaded, video_id, entry, media in videos:
        year, number, stem = numbers[video_id]
        folder = show / f"Season {year}"
        if copy_media:
            copy_asset(media, folder / (stem + media.suffix))
            copy_asset(media.with_name(media.stem + "-thumb.jpg"), folder / (stem + ".jpg"))
            for subtitle in media.parent.glob("*.srt"):
                if subtitle.name.startswith(media.stem + "."):
                    copy_asset(subtitle, folder / (stem + subtitle.name[len(media.stem):]))
        description = (entry.get("description") or "").strip()
        source_url = f"https://www.youtube.com/watch?v={video_id}"
        write_nfo(folder / (stem + ".nfo"), "episodedetails", {
            "title": entry["title"],
            "season": year,
            "episode": number,
            "aired": uploaded.isoformat(),
            "plot": f"{description}\n\n{source_url}" if description else source_url,
        })


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="One channel folder with ytdl-sub downloads")
    parser.add_argument("pilot", type=Path, help="A separate output directory for this pilot")
    args = parser.parse_args()
    source, pilot = args.source.resolve(), args.pilot.resolve()
    if source.is_relative_to(pilot) or pilot.is_relative_to(source):
        parser.error("Source and pilot directories must be separate")
    try:
        library = export(source, pilot)
    except (KeyError, OSError, ValueError, sqlite3.Error) as error:
        parser.exit(1, f"Export failed: {error}\n")
    print(library)


if __name__ == "__main__":
    main()
