use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
pub(crate) type ArchivedEpisode = (chrono::NaiveDate, String, Value, PathBuf);

pub(crate) fn start(archive: &Path, root: &Path, journal: &Value) -> io::Result<()> {
    let root = root.canonicalize()?;
    let archive = checked_file(archive, &root)?;
    let pending = journal_path(&archive)?;
    let proof: Journal = serde_json::from_value(journal.clone())?;
    verify_original(&fs::read(&archive)?, &proof.original, &pending)?;
    write_json(&pending, journal, false)
}

pub(crate) fn inspect_archive<'a>(
    root: &Path,
    paths: impl Iterator<Item = (&'a String, &'a Vec<PathBuf>)>,
) -> (Vec<ArchivedEpisode>, Vec<String>) {
    let mut videos = Vec::new();
    let mut issues = Vec::new();
    for (id, paths) in paths {
        if id.len() != 11
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            continue;
        }
        match archived_video(root, id, paths) {
            Ok((uploaded, metadata, media)) => videos.push((uploaded, id.clone(), metadata, media)),
            Err(error) => issues.push(format!("{id}: {error}")),
        }
    }
    videos.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
    (videos, issues)
}

fn archived_video(
    root: &Path,
    id: &str,
    paths: &[PathBuf],
) -> io::Result<(chrono::NaiveDate, Value, PathBuf)> {
    let files: Vec<_> = paths
        .iter()
        .filter_map(|path| root.join(path).canonicalize().ok())
        .filter(|path| path.starts_with(root) && path.is_file())
        .collect();
    let mut sidecars = files.iter().filter(|path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(".info.json"))
    });
    let sidecar = sidecars
        .next()
        .filter(|_| sidecars.next().is_none())
        .ok_or_else(|| io::Error::other("expected one archived info JSON file"))?;
    let metadata: Value = serde_json::from_reader(fs::File::open(sidecar)?)?;
    let uploaded = metadata["upload_date"]
        .as_str()
        .and_then(|date| {
            // yt-dlp writes YYYYMMDD. Older sidecars can use ISO's YYYY-MM-DD.
            chrono::NaiveDate::parse_from_str(date, "%Y%m%d")
                .or_else(|_| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d"))
                .ok()
        })
        .ok_or_else(|| io::Error::other("invalid or missing upload date"))?;
    let mut videos = files.into_iter().filter(|path| {
        path.extension().is_some_and(|ext| {
            matches!(
                ext.to_string_lossy().to_ascii_lowercase().as_str(),
                "mp4" | "mkv" | "webm" | "m4v"
            )
        })
    });
    let media = videos
        .next()
        .filter(|_| videos.next().is_none())
        .ok_or_else(|| io::Error::other("expected one archived video"))?;
    if metadata["id"].as_str() != Some(id) || !metadata["title"].is_string() {
        return Err(io::Error::other(
            "the info JSON does not match the archive entry",
        ));
    }
    Ok((uploaded, metadata, media))
}

pub(crate) fn check_shared_archive(
    root: &Path,
    archive: &Path,
    ids: &BTreeSet<String>,
) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(".ytdl-sub-")
            || !name.ends_with("-download-archive.json")
            || entry.path() == archive
        {
            continue;
        }
        let path = checked_file(&entry.path(), root)?;
        let document: BTreeMap<String, Value> = serde_json::from_reader(fs::File::open(path)?)?;
        if document.keys().any(|id| ids.contains(id)) {
            return Err(io::Error::other(format!(
                "Another subscription archive references these uploads: {name}. Renumbering could invalidate its episode assignments."
            )));
        }
    }
    Ok(())
}

pub(crate) struct PlannedVideo<'a> {
    pub id: &'a str,
    pub media: &'a Path,
    pub year: u16,
    pub stem: &'a str,
}

pub(crate) fn plan(
    archive: &Path,
    root: &Path,
    library: &Path,
    show: &Path,
    videos: &[PlannedVideo<'_>],
) -> io::Result<(Value, Value)> {
    let original = fs::read(checked_file(archive, root)?)?;
    let mut updated: Value = serde_json::from_slice(&original)?;
    let mut moves = Vec::new();
    let mut destinations = BTreeSet::new();
    let mut sources = BTreeMap::new();
    let mut files = Vec::new();
    let mut metadata = BTreeSet::new();
    let mut issues = Vec::new();
    for video in videos {
        let folder = show.join(format!("Season {}", video.year));
        let names = updated[video.id]["file_names"]
            .as_array()
            .ok_or_else(|| io::Error::other(format!("Missing archive paths for {}", video.id)))?;
        let mut names = names
            .iter()
            .map(|name| {
                name.as_str()
                    .ok_or_else(|| io::Error::other("Expected an archive filename"))
            })
            .collect::<io::Result<Vec<_>>>()?;
        names.sort_unstable();
        let mut new_names = BTreeSet::new();
        for name in names {
            let source = root.join(name);
            let Some(suffix) = sidecar_suffix(&source, video.media) else {
                issues.push(format!(
                    "Unrecognized archive sidecar: {}",
                    source.display()
                ));
                continue;
            };
            let destination = folder.join(format!("{}{suffix}", video.stem));
            let new = relative(&destination, root)?;
            if move_path(root, Path::new(name), root).is_err()
                || move_path(root, new, library).is_err()
            {
                issues.push(format!(
                    "Unsafe media path: {} → {}",
                    source.display(),
                    destination.display()
                ));
                continue;
            }
            new_names.insert(new.to_owned());
            if source == destination && suffix == ".nfo" {
                continue;
            }
            let Some(source_metadata) = fs::metadata(&source).ok().filter(|meta| meta.is_file())
            else {
                issues.push(format!("Missing archived file: {}", source.display()));
                continue;
            };
            if source == destination {
                continue;
            }
            if destination.exists()
                || destinations.contains(new)
                || sources.get(name).is_some_and(|prior| prior != new)
            {
                issues.push(format!(
                    "Conflicting destination: {}",
                    destination.display()
                ));
                continue;
            }
            if source_metadata.dev() != existing_parent(&destination)?.dev() {
                issues.push(format!(
                    "Source and destination are on different filesystems: {}",
                    source.display()
                ));
                continue;
            }
            sources.insert(name.to_owned(), new.to_owned());
            destinations.insert(new.to_owned());
            moves.push((name.to_owned(), new.to_owned()));
            files.push(serde_json::json!({
                "source": source, "destination": destination, "action": "Move and update archive path"
            }));
        }
        let nfo = folder.join(format!("{}.nfo", video.stem));
        new_names.insert(relative(&nfo, root)?.to_owned());
        for candidate in [library, show, &folder] {
            if fs::symlink_metadata(candidate).is_ok_and(|meta| !meta.is_dir()) {
                issues.push(format!(
                    "Conflicting output directory: {}",
                    candidate.display()
                ));
            }
        }
        metadata.extend([show.join("tvshow.nfo"), folder.join("season.nfo"), nfo]);
        updated[video.id]["file_names"] = serde_json::to_value(new_names)?;
    }
    let metadata: Vec<_> = metadata
        .into_iter()
        .map(|path| {
            if !resolve_missing(&path).is_ok_and(|path| path.starts_with(library))
                || fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file())
            {
                issues.push(format!("Conflicting NFO path: {}", path.display()));
            }
            format!(
                "{} {}",
                if path.is_file() { "Update" } else { "Create" },
                path.display()
            )
        })
        .collect();
    let mut seen = BTreeSet::new();
    issues.retain(|issue| seen.insert(issue.clone()));
    let plan = serde_json::json!({
        "library": show, "archive": archive, "files": files,
        "metadata": metadata, "issues": issues, "approval": ""
    });
    let journal = serde_json::json!({
        "original": format!("{:x}", Sha256::digest(original)), "updated": updated,
        "moves": moves, "video_ids": videos.iter().map(|video| video.id).collect::<Vec<_>>()
    });
    Ok((plan, journal))
}

fn sidecar_suffix<'a>(source: &'a Path, media: &Path) -> Option<&'a str> {
    let name = source.file_name()?.to_str()?;
    if name.ends_with(".info.json") {
        return Some(".info.json");
    }
    if name.ends_with("-thumb.jpg") {
        return Some(".jpg");
    }
    if name.ends_with("-thumb.webp") {
        return Some(".webp");
    }
    let suffix = name.strip_prefix(media.file_stem()?.to_str()?)?;
    suffix.starts_with('.').then_some(suffix)
}

fn existing_parent(path: &Path) -> io::Result<fs::Metadata> {
    let directory = parent(path)?;
    match fs::metadata(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => existing_parent(directory),
        result => result,
    }
}

fn relative<'a>(path: &'a Path, root: &Path) -> io::Result<&'a Path> {
    path.strip_prefix(root).map_err(io::Error::other)
}

#[derive(Deserialize)]
struct Journal {
    original: String,
    updated: Value,
    moves: Vec<(PathBuf, PathBuf)>,
    metadata: Option<ShowMetadata>,
    episode_assignments: Option<Assignments>,
}

#[derive(Deserialize)]
struct Assignments {
    series: String,
    #[serde(flatten)]
    seasons: Seasons,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Seasons {
    Publication {
        years: Vec<u16>,
        publication_rows: Vec<(String, u16, u16, String)>,
    },
    Legacy {
        year: u16,
        rows: Vec<(String, u16, String)>,
    },
}

impl Assignments {
    fn apply(self, path: &Path) -> io::Result<()> {
        let (years, rows) = match self.seasons {
            Seasons::Publication {
                years,
                publication_rows,
            } => (years, publication_rows),
            Seasons::Legacy { year, rows } => (
                vec![year],
                rows.into_iter()
                    .map(|(id, number, stem)| (id, year, number, stem))
                    .collect(),
            ),
        };
        let mut connection = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .map_err(io::Error::other)?;
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        for year in years {
            transaction
                .execute(
                    "DELETE FROM episodes WHERE series = ? AND year = ?",
                    (&self.series, year),
                )
                .map_err(io::Error::other)?;
        }
        for (id, year, number, stem) in rows {
            transaction.execute(
                "INSERT INTO episodes (series, video_id, year, number, stem) VALUES (?, ?, ?, ?, ?)",
                (&self.series, id, year, number, stem),
            ).map_err(io::Error::other)?;
        }
        transaction.commit().map_err(io::Error::other)
    }
}

#[derive(Deserialize)]
struct ShowMetadata {
    show: PathBuf,
    series: String,
    title: String,
    episodes: Vec<Episode>,
}

#[derive(Deserialize)]
struct Episode {
    year: u16,
    number: u16,
    stem: String,
    aired: chrono::NaiveDate,
    id: String,
    details: Value,
}

pub(crate) fn journal_path(archive: &Path) -> io::Result<PathBuf> {
    let mut name = archive
        .file_name()
        .ok_or_else(|| io::Error::other("Missing archive filename"))?
        .to_os_string();
    name.push(".web-move.json");
    Ok(archive.with_file_name(name))
}

fn checked_file(path: &Path, root: &Path) -> io::Result<PathBuf> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other(format!(
            "Expected a regular file: {}",
            path.display()
        )));
    }
    let path = path.canonicalize()?;
    if !path.starts_with(root) {
        return Err(io::Error::other(format!(
            "File outside output directory: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn verify_original(bytes: &[u8], original: &str, path: &Path) -> io::Result<()> {
    if format!("{:x}", Sha256::digest(bytes)) != original {
        return Err(io::Error::other(format!(
            "Archive changed during a pending media move: {}",
            path.display()
        )));
    }
    Ok(())
}

pub(crate) fn finish(
    archive: &Path,
    root: &Path,
    library: &Path,
    database: Option<&Path>,
    clear: bool,
) -> io::Result<()> {
    let root = root.canonicalize()?;
    let archive = checked_file(archive, &root)?;
    let path = journal_path(&archive)?;
    let journal_path = match checked_file(&path, &root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let journal: Journal = serde_json::from_reader(fs::File::open(&journal_path)?)?;
    let library = resolve_missing(library)?;
    if !library.starts_with(&root) {
        return Err(io::Error::other(
            "Media library is outside the output directory",
        ));
    }
    let current = fs::read(&archive)?;
    let needs_move = serde_json::from_slice::<Value>(&current)? != journal.updated;
    if needs_move {
        verify_original(&current, &journal.original, &journal_path)?;
    }
    if let Some(assignments) = journal.episode_assignments {
        assignments.apply(database.ok_or_else(|| io::Error::other("Missing episode database"))?)?;
    }
    if needs_move {
        let paths = journal
            .moves
            .iter()
            .map(|(old, new)| {
                let source = move_path(&root, old, &root)?;
                let destination = move_path(&root, new, &library)?;
                if resolve_missing(&source)? == resolve_missing(&destination)? {
                    return Err(io::Error::other(
                        "Media move source and destination are the same",
                    ));
                }
                Ok((source, destination))
            })
            .collect::<io::Result<Vec<_>>>()?;
        for (source, destination) in paths {
            move_file(&source, &destination)?;
        }
        verify_original(&fs::read(&archive)?, &journal.original, &journal_path)?;
        write_json(&archive, &journal.updated, true)?;
    }
    if clear {
        if let Some(metadata) = journal.metadata {
            metadata.write(&library)?;
        }
        fs::remove_file(&journal_path)?;
        sync_parent(&journal_path)?;
    }
    Ok(())
}

impl ShowMetadata {
    fn write(&self, library: &Path) -> io::Result<()> {
        if !resolve_missing(&self.show)?.starts_with(library) {
            return Err(io::Error::other(
                "Show directory is outside the media library",
            ));
        }

        let plot = self.episodes.iter().rev().find_map(|episode| {
            let playlist = &episode.details["playlist_metadata"];
            if playlist["id"].as_str() != Some(self.series.as_str()) {
                return None;
            }
            let description = playlist["description"].as_str()?.trim();
            (!description.is_empty()).then_some(description)
        });
        let mut show_tags = vec![
            ("title", self.title.as_str()),
            ("studio", self.title.as_str()),
        ];
        show_tags.extend(plot.map(|plot| ("plot", plot)));
        write_nfo(&self.show.join("tvshow.nfo"), library, "tvshow", &show_tags)?;
        let mut seasons = BTreeSet::new();
        for episode in &self.episodes {
            let year = episode.year.to_string();
            let folder = self.show.join(format!("Season {year}"));
            if seasons.insert(episode.year) {
                let season_title = format!("Season {year}");
                let mut tags = vec![
                    ("title", season_title.as_str()),
                    ("seasonnumber", year.as_str()),
                ];
                tags.extend(plot.map(|plot| ("plot", plot)));
                write_nfo(&folder.join("season.nfo"), library, "season", &tags)?;
            }
            let mut stem = Path::new(&episode.stem).components();
            if !matches!(stem.next(), Some(Component::Normal(_))) || stem.next().is_some() {
                return Err(io::Error::other("Invalid episode filename"));
            }
            let title = episode.details["title"]
                .as_str()
                .ok_or_else(|| io::Error::other("Missing episode title"))?;
            let description = episode.details["description"]
                .as_str()
                .unwrap_or_default()
                .trim();
            let url = format!("https://www.youtube.com/watch?v={}", episode.id);
            let plot = if description.is_empty() {
                url
            } else {
                format!("{description}\n\n{url}")
            };
            write_nfo(
                &folder.join(format!("{}.nfo", episode.stem)),
                library,
                "episodedetails",
                &[
                    ("title", title),
                    ("season", &year),
                    ("episode", &episode.number.to_string()),
                    ("aired", &episode.aired.to_string()),
                    ("plot", &plot),
                ],
            )?;
        }
        Ok(())
    }
}

fn write_nfo(path: &Path, library: &Path, root: &str, tags: &[(&str, &str)]) -> io::Result<()> {
    if !resolve_missing(path)?.starts_with(library)
        || fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file())
    {
        return Err(io::Error::other(format!(
            "Conflicting NFO path: {}",
            path.display()
        )));
    }
    let directory = parent(path)?;
    fs::create_dir_all(directory)?;
    let mut pending = tempfile::NamedTempFile::new_in(directory)?;
    pending
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    writeln!(
        pending,
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<{root}>"
    )?;
    for (tag, value) in tags {
        write!(pending, "  <{tag}>")?;
        let value = value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        writeln!(pending, "{value}</{tag}>")?;
    }
    writeln!(pending, "</{root}>")?;
    pending.as_file().sync_all()?;
    pending.persist(path)?;
    sync_parent(path)
}

fn resolve_missing(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or(error)?;
            let basename = path
                .file_name()
                .ok_or_else(|| io::Error::other("Invalid media path"))?;
            Ok(resolve_missing(parent)?.join(basename))
        }
        result => result,
    }
}

fn move_path(root: &Path, relative: &Path, boundary: &Path) -> io::Result<PathBuf> {
    let path = root.join(relative);
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        || fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink())
        || !resolve_missing(&path)?.starts_with(boundary)
    {
        return Err(io::Error::other(format!(
            "Unsafe path in pending media move: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn move_file(source: &Path, destination: &Path) -> io::Result<()> {
    match fs::symlink_metadata(source) {
        Ok(source_metadata) if source_metadata.is_file() => {
            fs::create_dir_all(parent(destination)?)?;
            match fs::hard_link(source, destination) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let existing = fs::symlink_metadata(destination)?;
                    if !existing.is_file()
                        || existing.dev() != source_metadata.dev()
                        || existing.ino() != source_metadata.ino()
                    {
                        return Err(io::Error::other(format!(
                            "Conflicting path in pending media move: {}",
                            destination.display()
                        )));
                    }
                }
                Err(error) => return Err(error),
            }
            sync_parent(destination)?;
            fs::remove_file(source)?;
            sync_parent(source)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if fs::symlink_metadata(destination).is_ok_and(|meta| meta.is_file()) {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "Both paths are missing in pending media move: {}",
                    source.display()
                )))
            }
        }
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::other(format!(
            "Expected a regular file: {}",
            source.display()
        ))),
    }
}

fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::other("Missing parent directory"))
}

fn sync_parent(path: &Path) -> io::Result<()> {
    fs::File::open(parent(path)?)?.sync_all()
}

fn write_json(path: &Path, value: &Value, replace: bool) -> io::Result<()> {
    let mut pending = tempfile::NamedTempFile::new_in(parent(path)?)?;
    if replace {
        pending
            .as_file()
            .set_permissions(fs::metadata(path)?.permissions())?;
    }
    serde_json::to_writer_pretty(&mut pending, value)?;
    pending.write_all(b"\n")?;
    pending.as_file().sync_all()?;
    if replace {
        pending.persist(path)?;
    } else {
        pending.persist_noclobber(path)?;
    }
    sync_parent(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumes_legacy_journal_after_the_hard_link_was_created() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let show = root.join("Show");
        fs::create_dir(&show).unwrap();
        let source = root.join("episode.mp4");
        fs::write(&source, b"media").unwrap();
        let destination = show.join("episode.mp4");
        fs::hard_link(&source, &destination).unwrap();
        let archive = root.join("archive.json");
        let original = br#"{"video":{"file_names":["episode.mp4"]}}"#;
        fs::write(&archive, original).unwrap();
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o640)).unwrap();
        let updated = serde_json::json!({"video": {"file_names":["Show/episode.mp4"]}});
        let journal = serde_json::json!({
            "original": format!("{:x}", Sha256::digest(original)),
            "updated": updated,
            "moves": [["episode.mp4", "Show/episode.mp4"]],
            "video_ids": ["video"]
        });
        let pending = journal_path(&archive).unwrap();
        fs::write(&pending, serde_json::to_vec(&journal).unwrap()).unwrap();

        finish(&archive, root, &show, None, false).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(&destination).unwrap(), b"media");
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&archive).unwrap()).unwrap(),
            updated
        );
        assert_eq!(fs::metadata(&archive).unwrap().mode() & 0o777, 0o640);
        assert!(pending.exists());
        finish(&archive, root, &show, None, true).unwrap();
        assert!(!pending.exists());
    }

    #[test]
    fn resumes_nfo_writes_after_the_archive_was_published() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let show = root.join("Show");
        fs::create_dir(&show).unwrap();
        let archive = root.join("archive.json");
        let updated = serde_json::json!({"test": "updated"});
        fs::write(&archive, serde_json::to_vec(&updated).unwrap()).unwrap();
        let pending = journal_path(&archive).unwrap();
        let journal = serde_json::json!({
            "original": "unused once the updated archive is on disk",
            "updated": updated, "moves": [],
            "metadata": {
                "show": show, "series": "example", "title": "A & B",
                "episodes": [{
                    "year": 2026, "number": 3, "stem": "S2026E003 - A & B",
                    "aired": "2026-02-01", "id": "example-001",
                    "details": {
                        "title": "A & B <bonus>",
                        "description": "Episode description",
                        "playlist_metadata": {"id":"example", "description":"Channel description"}
                    }
                }]
            }
        });
        fs::write(&pending, serde_json::to_vec(&journal).unwrap()).unwrap();
        let season = show.join("Season 2026");
        fs::create_dir_all(season.join("season.nfo")).unwrap();

        assert!(finish(&archive, root, root, None, true).is_err());
        assert!(pending.is_file());
        fs::remove_dir(season.join("season.nfo")).unwrap();
        finish(&archive, root, root, None, true).unwrap();
        assert!(!pending.exists());
        let show_nfo = fs::read_to_string(show.join("tvshow.nfo")).unwrap();
        assert!(show_nfo.contains("<title>A &amp; B</title>"));
        assert!(show_nfo.contains("<plot>Channel description</plot>"));
        let episode_nfo = fs::read_to_string(season.join("S2026E003 - A & B.nfo")).unwrap();
        assert!(episode_nfo.contains("<title>A &amp; B &lt;bonus&gt;</title>"));
        assert!(episode_nfo.contains("<episode>3</episode>"));
        assert!(episode_nfo.contains("<aired>2026-02-01</aired>"));
    }

    #[test]
    fn blocks_archive_changes_and_conflicting_destinations() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join("from");
        let destination = root.join("to");
        let archive = root.join("archive.json");
        let pending = journal_path(&archive).unwrap();
        fs::write(&source, b"source").unwrap();
        fs::write(&destination, b"conflict").unwrap();
        fs::write(&archive, b"{}").unwrap();
        let journal = serde_json::json!({
            "original": format!("{:x}", Sha256::digest(b"{}")),
            "updated": {"test": "update"},
            "moves": [["from", "to"]]
        });
        fs::write(&pending, serde_json::to_vec(&journal).unwrap()).unwrap();
        assert!(
            finish(&archive, root, root, None, true)
                .unwrap_err()
                .to_string()
                .contains("Conflicting path")
        );
        fs::remove_file(&destination).unwrap();
        fs::write(&archive, br#"{"external":1}"#).unwrap();
        assert!(
            finish(&archive, root, root, None, true)
                .unwrap_err()
                .to_string()
                .contains("Archive changed")
        );
        assert!(pending.is_file());
        assert_eq!(fs::read(source).unwrap(), b"source");
        assert!(!destination.exists());
    }
}
