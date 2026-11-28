use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    episode_numbers::{Current as Numbers, Publication, Reservation, Video, safe_title},
    media_files::{self, ArchivedEpisode as Episode, PlannedVideo},
};

type Files = BTreeMap<String, Vec<PathBuf>>;
type Catalog = BTreeMap<String, (String, String)>;

#[derive(Deserialize)]
pub(crate) struct Target {
    name: String,
    root: PathBuf,
    library: PathBuf,
    playlist: Option<String>,
    archive: PathBuf,
    in_place: bool,
    files: Files,
}

#[derive(Default, Deserialize)]
struct Lookup {
    videos: Catalog,
    owners: BTreeSet<String>,
}

#[derive(Default, Deserialize, Serialize)]
struct Publications {
    videos: Catalog,
    shorts: BTreeSet<String>,
}

pub(crate) type Shorts<'a> = dyn Fn(&str, &BTreeSet<String>) -> io::Result<BTreeSet<String>> + 'a;
type LookupSource<'a> = dyn Fn(&Target, &str, &str) -> io::Result<Lookup> + 'a;

pub(crate) struct Workflow<'a> {
    database: PathBuf,
    key: Option<&'a str>,
    shorts: &'a Shorts<'a>,
    lookup: &'a LookupSource<'a>,
}

fn lookup(target: &Target, series: &str, key: &str) -> io::Result<Lookup> {
    decode(
        crate::publications::Lookup {
            series: series.to_owned(),
            playlist: target.playlist.clone(),
            key: key.to_owned(),
        }
        .fetch()?,
    )
}

impl<'a> Workflow<'a> {
    pub fn new(history: &Path, key: Option<&'a str>, shorts: &'a Shorts<'a>) -> Self {
        Self {
            database: history.join("episode-numbers.sqlite3"),
            key,
            shorts,
            lookup: &lookup,
        }
    }

    pub fn before(&self, targets: &[Target]) -> io::Result<()> {
        let conn = open(&self.database)?;
        for target in targets {
            target.ensure_idle()?;
            conn.execute(
                "INSERT OR IGNORE INTO export_baseline VALUES (?, ?)",
                params![
                    path_text(&target.archive)?,
                    encode(&target.files.keys().collect::<Vec<_>>())?
                ],
            )
            .map_err(io::Error::other)?;
        }
        Ok(())
    }

    pub fn after(&self, targets: &[Target], log: &mut dyn Write) -> io::Result<()> {
        let conn = open(&self.database)?;
        for target in targets {
            target.ensure_idle()?;
            let prior: Option<String> = conn
                .query_row(
                    "SELECT ignored_ids FROM export_baseline WHERE archive = ?",
                    [path_text(&target.archive)?],
                    |row| row.get(0),
                )
                .optional()
                .map_err(io::Error::other)?;
            let prior = prior.ok_or_else(|| {
                io::Error::other(format!("No export baseline for {:?}", target.name))
            })?;
            let ignored: BTreeSet<String> = serde_json::from_str(&prior)?;
            let (mut episodes, issues) = target.inspect(|id| !ignored.contains(id));
            for issue in issues {
                writeln!(log, "{issue}")?;
            }
            if episodes.is_empty() {
                continue;
            }
            let (series, title) = target.identity(&episodes)?;
            let publications = self.publications(&conn, target, &series, &episodes, false)?;
            filter(&mut episodes, &publications);
            if episodes.is_empty() {
                continue;
            }
            update_dates(&mut episodes, &publications)?;
            save_publications(&conn, &series, &publications)?;
            let numbers = reserve(&self.database, &series, &episodes, &publications, log)?;
            let show = target.show(&conn, &episodes, &series, &title)?;
            let (plan, journal) = target.plan(&show, &episodes, &numbers)?;
            if let Some(issues) = plan["issues"]
                .as_array()
                .filter(|issues| !issues.is_empty())
            {
                return Err(io::Error::other(
                    issues
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n"),
                ));
            }
            target.apply(
                &self.database,
                &show,
                (&series, &title),
                &episodes,
                &numbers,
                journal,
            )?;
            writeln!(
                log,
                "YouTube TV library updated for {}: {} episode(s).",
                target.name,
                episodes.len()
            )?;
        }
        Ok(())
    }

    pub fn update(
        &self,
        target: Option<&Target>,
        yaml: &[u8],
        approval: Option<&str>,
        year: Option<u16>,
    ) -> io::Result<Value> {
        let mut plan =
            json!({"library":"","archive":"","files":[],"metadata":[],"issues":[],"approval":""});
        let Some(target) = target else {
            if approval.is_some() {
                return Err(stale());
            }
            plan["issues"] = json!(["This subscription has no supported YouTube TV layout."]);
            return Ok(plan);
        };
        plan["library"] = json!(target.library);
        plan["archive"] = json!(target.archive);
        let mut only = None;
        let pending = media_files::journal_path(&target.archive)?;
        if pending.exists() {
            if approval != Some("resume") {
                plan["issues"] = json!([
                    "A media move was interrupted. Resume it before previewing another update."
                ]);
                plan["approval"] = json!("resume");
                return Ok(plan);
            }
            if !fs::symlink_metadata(&pending)?.is_file() {
                return Err(io::Error::other(
                    "The pending media move must be a regular file.",
                ));
            }
            let journal: Value = serde_json::from_reader(fs::File::open(pending)?)?;
            target.finish(&self.database)?;
            if journal.get("metadata").is_some() {
                return Ok(plan);
            }
            only = Some(decode::<BTreeSet<String>>(journal["video_ids"].clone())?);
        } else if approval == Some("resume") {
            return Err(io::Error::other(
                "This move has already been recovered. Preview again.",
            ));
        }
        let resume = only.is_some();
        let year = if resume { None } else { year };
        if year.is_some() && self.key.is_none() {
            return Err(io::Error::other(
                "Set a YouTube Data API key in Settings to renumber episodes.",
            ));
        }
        let refreshed;
        let target = if resume {
            refreshed = target.reopen()?;
            &refreshed
        } else {
            target
        };
        let (mut episodes, mut issues) =
            target.inspect(|id| only.as_ref().is_none_or(|ids| ids.contains(id)));
        if episodes.is_empty() {
            if approval.is_some() && !resume {
                return Err(stale());
            }
            issues.push(
                "No archived videos with usable metadata were found at the current output path."
                    .into(),
            );
            plan["issues"] = json!(issues);
            return Ok(plan);
        }
        let (series, title) = target.identity(&episodes)?;
        let preview = self.preview_database()?;
        let conn = open(preview.path())?;
        let publications = self.publications(&conn, target, &series, &episodes, year.is_some())?;
        let archived_shorts: BTreeSet<_> = episodes
            .iter()
            .filter_map(|(_, id, _, _)| {
                publications
                    .as_ref()
                    .filter(|catalog| catalog.shorts.contains(id))
                    .map(|_| id.clone())
            })
            .collect();
        filter(&mut episodes, &publications);
        if episodes.is_empty() {
            return Err(io::Error::other(
                "The archive contains no eligible videos after excluding YouTube Shorts.",
            ));
        }

        let mut changes = None;
        let mut assignments = None;
        let numbers = if let Some(year) = year {
            let publications = publications.as_ref().expect("renumbering requires a key");
            let current = load_numbers(&conn, &series)?;
            let ranked = Publication {
                series: series.clone(),
                year: Some(year),
                catalog: publications.videos.clone(),
                videos: numbering_input(&episodes),
                current: current.clone(),
            }
            .calculate()?;
            let ids: BTreeSet<String> = decode(ranked["ids"].clone())?;
            episodes.retain(|(_, id, _, _)| ids.contains(id));
            let mut assignment = ranked["assignments"].clone();
            let years: BTreeSet<u16> = decode(assignment["years"].clone())?;
            if archived_shorts
                .iter()
                .any(|id| current.get(id).is_some_and(|row| years.contains(&row.0)))
            {
                return Err(io::Error::other(
                    "This season contains a Short with a saved episode number. Its existing files and number were left in place.",
                ));
            }
            let mut rows: Vec<(String, u16, usize, String)> =
                decode(assignment["publication_rows"].clone())?;
            rows.retain(|(id, ..)| {
                !publications.shorts.contains(id) || target.files.contains_key(id)
            });
            let ids = rows.iter().map(|(id, ..)| id.clone()).collect();
            media_files::check_shared_archive(&target.root, &target.archive, &ids)?;
            assignment["publication_rows"] = json!(rows);
            assignments = Some(assignment);
            changes = Some(ranked["changes"].clone());
            rows.into_iter()
                .map(|(id, season, number, stem)| (id, (season, number, stem)))
                .collect()
        } else {
            update_dates(&mut episodes, &publications)?;
            reserve(
                preview.path(),
                &series,
                &episodes,
                &publications,
                &mut io::sink(),
            )?
        };
        if year.is_some() {
            update_dates(&mut episodes, &publications)?;
        }
        let show = target.show(&conn, &episodes, &series, &title)?;
        let (mut plan, mut journal) = target.plan(&show, &episodes, &numbers)?;
        let move_issues: Vec<String> = decode(plan["issues"].clone())?;
        issues.extend(move_issues);
        plan["issues"] = json!(issues);
        if let Some(year) = year {
            let count = publications.as_ref().map(|data| {
                data.videos
                    .values()
                    .filter(|(stamp, _)| stamp.starts_with(&year.to_string()))
                    .count()
            });
            plan["visible_uploads"] = json!(count);
            plan["publication_order"] = json!(true);
            plan["renumbering"] = json!(changes);
            journal["episode_assignments"] = json!(assignments);
        }
        let approved = issues.is_empty()
            && changes
                .as_ref()
                .is_none_or(|changes| changes.as_array().is_some_and(|rows| !rows.is_empty()));
        let expected = if approved {
            signature(yaml, &episodes, &plan, &journal)?
        } else {
            String::new()
        };
        plan["approval"] = json!(expected);
        if let Some(approval) = approval {
            if !resume && (expected.is_empty() || approval != expected) {
                return Err(stale());
            }
            if !expected.is_empty() {
                let conn = open(&self.database)?;
                save_publications(&conn, &series, &publications)?;
                if target.show(&conn, &episodes, &series, &title)? != show {
                    return Err(stale());
                }
                if year.is_none() {
                    let saved = reserve(
                        &self.database,
                        &series,
                        &episodes,
                        &publications,
                        &mut io::sink(),
                    )?;
                    if episodes
                        .iter()
                        .any(|(_, id, _, _)| saved.get(id) != numbers.get(id))
                    {
                        return Err(stale());
                    }
                }
                target.apply(
                    &self.database,
                    &show,
                    (&series, &title),
                    &episodes,
                    &numbers,
                    journal,
                )?;
            }
        }
        Ok(plan)
    }

    fn preview_database(&self) -> io::Result<tempfile::NamedTempFile> {
        let preview = tempfile::NamedTempFile::new()?;
        if self.database.is_file() {
            let source =
                Connection::open_with_flags(&self.database, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(io::Error::other)?;
            let mut destination = Connection::open(preview.path()).map_err(io::Error::other)?;
            rusqlite::backup::Backup::new(&source, &mut destination)
                .map_err(io::Error::other)?
                .run_to_completion(64, std::time::Duration::from_millis(5), None)
                .map_err(io::Error::other)?;
        }
        Ok(preview)
    }

    fn publications(
        &self,
        database: &Connection,
        target: &Target,
        series: &str,
        episodes: &[Episode],
        refresh: bool,
    ) -> io::Result<Option<Publications>> {
        let Some(key) = self.key else {
            return Ok(None);
        };
        if !refresh {
            let saved: Option<String> = database
                .query_row(
                    "SELECT catalog FROM youtube_publications WHERE series = ?",
                    [series],
                    |row| row.get(0),
                )
                .optional()
                .map_err(io::Error::other)?;
            if let Some(saved) = saved {
                let data: Value = serde_json::from_str(&saved)?;
                if data.get("videos").is_some() && data.get("shorts").is_some() {
                    let data: Publications = decode(data)?;
                    if episodes.iter().all(|(_, id, _, _)| {
                        data.videos.contains_key(id) || data.shorts.contains(id)
                    }) {
                        return Ok(Some(data));
                    }
                }
            }
        }
        let mut lookup = (self.lookup)(target, series, key)?;
        let mut shorts = if lookup.owners.is_empty() {
            BTreeSet::new()
        } else {
            (self.shorts)(&target.name, &lookup.owners)?
        };
        shorts.retain(|id| lookup.videos.contains_key(id));
        shorts.extend(
            episodes
                .iter()
                .filter(|(_, _, metadata, _)| archived_short(metadata))
                .map(|(_, id, _, _)| id.clone()),
        );
        lookup.videos.retain(|id, _| !shorts.contains(id));
        Ok(Some(Publications {
            videos: lookup.videos,
            shorts,
        }))
    }
}

impl Target {
    fn ensure_idle(&self) -> io::Result<()> {
        if media_files::journal_path(&self.archive)?.exists() {
            return Err(io::Error::other(format!(
                "Resume the pending media move for {} before downloading.",
                self.name
            )));
        }
        Ok(())
    }
    fn inspect(&self, select: impl Fn(&str) -> bool) -> (Vec<Episode>, Vec<String>) {
        media_files::inspect_archive(&self.root, self.files.iter().filter(|(id, _)| select(id)))
    }
    fn reopen(&self) -> io::Result<Self> {
        let entries: BTreeMap<String, ArchiveEntry> =
            serde_json::from_reader(fs::File::open(&self.archive)?)?;
        Ok(Self {
            name: self.name.clone(),
            root: self.root.clone(),
            library: self.library.clone(),
            playlist: self.playlist.clone(),
            archive: self.archive.clone(),
            in_place: self.in_place,
            files: entries
                .into_iter()
                .map(|(id, entry)| (id, entry.file_names))
                .collect(),
        })
    }
    fn identity(&self, episodes: &[Episode]) -> io::Result<(String, String)> {
        let metadata = &episodes
            .last()
            .ok_or_else(|| io::Error::other("No archived episodes"))?
            .2;
        let series = self
            .playlist
            .as_deref()
            .or_else(|| metadata["channel_id"].as_str())
            .filter(|id| {
                (10..=100).contains(&id.len())
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            })
            .ok_or_else(|| {
                io::Error::other(format!("No stable YouTube series ID for {:?}", self.name))
            })?;
        if self.playlist.is_none()
            && episodes
                .iter()
                .any(|(_, _, data, _)| data["channel_id"].as_str() != Some(series))
        {
            return Err(io::Error::other(format!(
                "Multiple YouTube channels in {:?}",
                self.name
            )));
        }
        let key = if self.playlist.is_some() {
            "playlist_title"
        } else {
            "channel"
        };
        let title = metadata[key]
            .as_str()
            .filter(|title| !title.is_empty())
            .unwrap_or(&self.name);
        Ok((series.to_owned(), title.to_owned()))
    }
    fn show(
        &self,
        database: &Connection,
        episodes: &[Episode],
        series: &str,
        title: &str,
    ) -> io::Result<PathBuf> {
        if !self.in_place {
            let library = path_text(&self.library)?;
            database
                .execute(
                    "INSERT OR IGNORE INTO export_folders VALUES (?, ?, ?)",
                    params![library, series, format!("{} [{series}]", safe_title(title))],
                )
                .map_err(io::Error::other)?;
            let folder: String = database
                .query_row(
                    "SELECT folder FROM export_folders WHERE library = ? AND series = ?",
                    params![library, series],
                    |row| row.get(0),
                )
                .map_err(io::Error::other)?;
            return Ok(self.library.join(folder));
        }
        let folders: BTreeSet<_> = episodes
            .iter()
            .map(|(_, _, _, media)| {
                let folder = media
                    .parent()
                    .ok_or_else(|| io::Error::other("Archived video has no parent directory"))?;
                if let Some(season) = folder
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_prefix("Season "))
                    && season.len() == 4
                    && season.bytes().all(|byte| byte.is_ascii_digit())
                    && let Some(number) = media
                        .file_name()
                        .and_then(|name| name.to_str())
                        .and_then(|name| name.strip_prefix(&format!("S{season}E")))
                        .and_then(|name| name.split_once(" - ").map(|(number, _)| number))
                    && (3..=4).contains(&number.len())
                    && number.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return folder
                        .parent()
                        .ok_or_else(|| io::Error::other("Season has no show directory"));
                }
                Ok(folder)
            })
            .collect::<io::Result<_>>()?;
        if folders.len() != 1 {
            return Err(io::Error::other(
                "The subscription's videos span multiple show folders. Resolve the archive paths before applying updates.",
            ));
        }
        let show = folders.first().filter(|show| **show != self.root && show.starts_with(&self.root))
            .ok_or_else(|| io::Error::other("Expected the archived videos to be in an existing show folder under the library root."))?;
        Ok(show.to_path_buf())
    }
    fn plan(
        &self,
        show: &Path,
        episodes: &[Episode],
        numbers: &Numbers,
    ) -> io::Result<(Value, Value)> {
        let videos = episodes
            .iter()
            .map(|(_, id, _, media)| {
                let (year, _, stem) = numbers
                    .get(id)
                    .ok_or_else(|| io::Error::other("Missing episode number"))?;
                Ok(PlannedVideo {
                    id,
                    media,
                    year: *year,
                    stem,
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        media_files::plan(&self.archive, &self.root, &self.library, show, &videos)
    }
    fn apply(
        &self,
        database: &Path,
        show: &Path,
        identity: (&str, &str),
        episodes: &[Episode],
        numbers: &Numbers,
        mut journal: Value,
    ) -> io::Result<()> {
        let (series, title) = identity;
        let metadata = episodes.iter().map(|(aired, id, data, _)| {
            let (year, number, stem) = numbers.get(id).ok_or_else(|| io::Error::other("Missing episode number"))?;
            Ok(json!({"year":year,"number":number,"stem":stem,"aired":aired,"id":id,
                "details":{"title":data["title"],"description":data["description"],"playlist_metadata":data["playlist_metadata"]}}))
        }).collect::<io::Result<Vec<_>>>()?;
        journal["metadata"] =
            json!({"show":show,"series":series,"title":title,"episodes":metadata});
        media_files::start(&self.archive, &self.root, &journal)?;
        if let Some((_, _, _, source)) = episodes.first() {
            for filename in ["poster.jpg", "fanart.jpg"] {
                let source = source.with_file_name(filename);
                let destination = show.join(filename);
                if source.is_file() && !destination.exists() {
                    fs::create_dir_all(show)?;
                    let mut pending = tempfile::NamedTempFile::new_in(show)?;
                    io::copy(&mut fs::File::open(source)?, &mut pending)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        pending
                            .as_file()
                            .set_permissions(fs::Permissions::from_mode(0o644))?;
                    }
                    match pending.persist_noclobber(destination) {
                        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
                        result => {
                            result?;
                        }
                    }
                }
            }
        }
        self.finish(database)
    }
    fn finish(&self, database: &Path) -> io::Result<()> {
        media_files::finish(
            &self.archive,
            &self.root,
            &self.library,
            Some(database),
            true,
        )
    }
}

#[derive(Deserialize)]
struct ArchiveEntry {
    file_names: Vec<PathBuf>,
}

fn open(path: &Path) -> io::Result<Connection> {
    let database = Connection::open(path).map_err(io::Error::other)?;
    database.execute_batch("
        CREATE TABLE IF NOT EXISTS export_baseline (archive TEXT PRIMARY KEY, ignored_ids TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS export_folders (library TEXT NOT NULL, series TEXT NOT NULL, folder TEXT NOT NULL, PRIMARY KEY (library, series));
        CREATE TABLE IF NOT EXISTS youtube_publications (series TEXT PRIMARY KEY, catalog TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS episodes (
            series TEXT NOT NULL, video_id TEXT NOT NULL, year INTEGER NOT NULL, number INTEGER NOT NULL CHECK(number BETWEEN 1 AND 9999),
            stem TEXT NOT NULL, PRIMARY KEY (series, video_id), UNIQUE (series, year, number)
        );
    ").map_err(io::Error::other)?;
    Ok(database)
}
fn load_numbers(database: &Connection, series: &str) -> io::Result<Numbers> {
    let mut statement = database
        .prepare("SELECT video_id, year, number, stem FROM episodes WHERE series = ?")
        .map_err(io::Error::other)?;
    statement
        .query_map([series], |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
        })
        .map_err(io::Error::other)?
        .collect::<rusqlite::Result<_>>()
        .map_err(io::Error::other)
}
fn save_publications(
    database: &Connection,
    series: &str,
    publications: &Option<Publications>,
) -> io::Result<()> {
    if let Some(publications) = publications {
        database.execute("INSERT INTO youtube_publications VALUES (?, ?) ON CONFLICT(series) DO UPDATE SET catalog = excluded.catalog",
            params![series, encode(publications)?]).map_err(io::Error::other)?;
    }
    Ok(())
}
fn numbering_input(episodes: &[Episode]) -> Vec<Video> {
    use chrono::Datelike;
    episodes
        .iter()
        .map(|(aired, id, data, media)| Video {
            id: id.clone(),
            year: aired.year() as u16,
            title: data["title"].as_str().unwrap_or_default().to_owned(),
            media: Some(media.clone()),
        })
        .collect()
}
fn reserve(
    database: &Path,
    series: &str,
    episodes: &[Episode],
    publications: &Option<Publications>,
    log: &mut dyn Write,
) -> io::Result<Numbers> {
    let result = Reservation {
        database: database.to_owned(),
        series: series.to_owned(),
        videos: numbering_input(episodes),
        catalog: publications.as_ref().map(|data| data.videos.clone()),
    }
    .save()?;
    for warning in result["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        writeln!(log, "{warning}")?;
    }
    decode(result["current"].clone())
}
fn filter(episodes: &mut Vec<Episode>, publications: &Option<Publications>) {
    episodes.retain(|(_, id, metadata, _)| {
        publications.as_ref().map_or_else(
            || !archived_short(metadata),
            |data| !data.shorts.contains(id),
        )
    });
}
fn update_dates(episodes: &mut [Episode], publications: &Option<Publications>) -> io::Result<()> {
    if let Some(data) = publications {
        let missing: Vec<_> = episodes
            .iter()
            .filter_map(|(_, id, _, _)| (!data.videos.contains_key(id)).then_some(id.as_str()))
            .collect();
        if !missing.is_empty() {
            return Err(io::Error::other(format!(
                "YouTube did not provide publication dates for: {}",
                missing.join(", ")
            )));
        }
        for (date, id, _, _) in episodes {
            let stamp = &data.videos[id].0;
            *date = stamp
                .get(..10)
                .and_then(|date| date.parse().ok())
                .ok_or_else(|| io::Error::other(format!("Invalid publication date for {id}")))?;
        }
    }
    Ok(())
}
fn archived_short(metadata: &Value) -> bool {
    ["original_url", "webpage_url", "playlist_webpage_url"]
        .into_iter()
        .any(|key| {
            metadata[key]
                .as_str()
                .and_then(|url| url.parse::<axum::http::Uri>().ok())
                .is_some_and(|url| {
                    url.path().contains("/shorts/") || url.path().ends_with("/shorts")
                })
        })
}
fn signature(
    yaml: &[u8],
    episodes: &[Episode],
    plan: &Value,
    journal: &Value,
) -> io::Result<String> {
    let mut signature = Sha256::new();
    signature.update(Sha256::digest(yaml));
    for (aired, _, metadata, source) in episodes {
        let stat = fs::metadata(source)?;
        signature.update(serde_json::to_vec(&json!([
            source,
            stat.len(),
            stat.mtime(),
            stat.mtime_nsec(),
            aired,
            metadata
        ]))?);
    }
    for item in plan["files"].as_array().into_iter().flatten() {
        let path: PathBuf = decode(item["source"].clone())?;
        let stat = fs::metadata(path)?;
        signature.update(serde_json::to_vec(&json!([
            stat.len(),
            stat.mtime(),
            stat.mtime_nsec(),
            stat.ino()
        ]))?);
    }
    signature.update(serde_json::to_vec(&(plan, journal))?);
    Ok(format!("{:x}", signature.finalize()))
}
fn stale() -> io::Error {
    io::Error::other(
        "The upload listing, archive, files, or settings changed. Preview the update again.",
    )
}
fn decode<T: serde::de::DeserializeOwned>(value: Value) -> io::Result<T> {
    serde_json::from_value(value).map_err(Into::into)
}
fn encode<T: Serialize>(value: &T) -> io::Result<String> {
    serde_json::to_string(value).map_err(Into::into)
}
fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::other("Expected a UTF-8 archive path"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn renumbering_keeps_other_seasons_and_rejects_stale_publication_data() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("media");
        let show = root.join("Our show");
        let history = dir.path().join("history");
        fs::create_dir_all(&show).unwrap();
        fs::create_dir(&history).unwrap();
        let series = "UC0123456789012345678901";
        let recent = "video000003";
        let earlier = "video000004";
        let archive = root.join(".ytdl-sub-Our show-download-archive.json");
        let mut entries = BTreeMap::new();
        for (id, title, date) in [
            (recent, "Current title", "20260203"),
            (earlier, "Previous season", "20250101"),
        ] {
            let video = format!("Our show/{id}.mp4");
            let sidecar = format!("Our show/{id}.info.json");
            fs::write(root.join(&video), id).unwrap();
            fs::write(root.join(&sidecar), encode(&json!({
                "id":id,"upload_date":date,"title":title,"channel_id":series,"channel":"Our show"
            })).unwrap()).unwrap();
            entries.insert(
                id,
                json!({"file_names":[video, sidecar],"upload_date":date,"extractor":"youtube"}),
            );
        }
        fs::write(&archive, encode(&entries).unwrap()).unwrap();
        let target = Target {
            name: "Our show".into(),
            root: root.clone(),
            library: root.clone(),
            playlist: None,
            archive: archive.clone(),
            in_place: true,
            files: Files::new(),
        }
        .reopen()
        .unwrap();
        let shorts = |_: &str, _: &BTreeSet<String>| Ok(BTreeSet::from(["video000009".to_owned()]));
        let plain = Workflow::new(&history, None, &shorts);
        let yaml = b"fixture subscription";
        let initial = plain.update(Some(&target), yaml, None, None).unwrap();
        plain
            .update(Some(&target), yaml, initial["approval"].as_str(), None)
            .unwrap();
        let target = target.reopen().unwrap();
        let original_bytes = fs::read(&archive).unwrap();
        let original: Value = serde_json::from_slice(&original_bytes).unwrap();
        assert!(
            plain
                .update(Some(&target), yaml, None, Some(2026))
                .unwrap_err()
                .to_string()
                .contains("API key")
        );
        let uploads = RefCell::new(BTreeMap::from([
            (
                recent.into(),
                ("2026-02-03T00:00:00+00:00".into(), "Current title".into()),
            ),
            (
                earlier.into(),
                ("2025-01-01T00:00:00+00:00".into(), "Previous season".into()),
            ),
            (
                "video000001".into(),
                ("2026-01-01T00:00:00+00:00".into(), "Not downloaded".into()),
            ),
            (
                "video000002".into(),
                (
                    "2026-01-01T12:00:00+00:00".into(),
                    "Also not downloaded".into(),
                ),
            ),
            (
                "video000009".into(),
                ("2026-01-15T12:00:00+00:00".into(), "Short".into()),
            ),
        ]));
        let source = |_: &Target, _: &str, _: &str| {
            Ok(Lookup {
                videos: uploads.borrow().clone(),
                owners: BTreeSet::from([series.to_owned()]),
            })
        };
        let workflow = Workflow {
            lookup: &source,
            ..Workflow::new(&history, Some("test-key"), &shorts)
        };
        let plan = workflow
            .update(Some(&target), yaml, None, Some(2026))
            .unwrap();
        assert_eq!(
            plan["renumbering"],
            json!([
                {"title":"Current title","before":"S2026E001","after":3,"season":2026}
            ])
        );
        assert_eq!(fs::read(&archive).unwrap(), original_bytes);
        uploads.borrow_mut().insert(
            "video000000".into(),
            ("2026-01-01T00:00:00+00:00".into(), "Another upload".into()),
        );
        assert!(
            workflow
                .update(Some(&target), yaml, plan["approval"].as_str(), Some(2026))
                .unwrap_err()
                .to_string()
                .contains("Preview the update again")
        );
        uploads.borrow_mut().remove("video000000");
        workflow
            .update(Some(&target), yaml, plan["approval"].as_str(), Some(2026))
            .unwrap();

        let after: Value = serde_json::from_reader(fs::File::open(&archive).unwrap()).unwrap();
        assert_eq!(after[earlier], original[earlier]);
        for name in after[recent]["file_names"].as_array().unwrap() {
            let name = name.as_str().unwrap();
            assert!(name.contains("S2026E003"));
            assert!(root.join(name).is_file());
        }
        assert!(
            !show
                .join(format!(
                    "Season 2026/S2026E001 - Current title [{recent}].mp4"
                ))
                .exists()
        );
        let database = open(&workflow.database).unwrap();
        let numbers = load_numbers(&database, series).unwrap();
        assert_eq!(numbers.len(), 4);
        assert_eq!(numbers[earlier].0, 2025);
        assert_eq!(numbers[recent].1, 3);
        let target = target.reopen().unwrap();
        let cached = Workflow {
            lookup: &|_, _, _| panic!("expected cached publication listing"),
            ..Workflow::new(&history, Some("test-key"), &shorts)
        };
        assert!(cached.update(Some(&target), yaml, None, None).is_ok());

        uploads.borrow_mut().get_mut(earlier).unwrap().0 = "2026-01-01T00:00:00+00:00".into();
        for (id, date) in [("video000001", "2026-01-02"), ("video000002", "2026-01-03")] {
            uploads.borrow_mut().get_mut(id).unwrap().0 = format!("{date}T00:00:00+00:00");
        }
        let plan = workflow
            .update(Some(&target), yaml, None, Some(2025))
            .unwrap();
        assert!(plan["renumbering"].as_array().unwrap().contains(&json!({
            "title":"Previous season","before":"S2025E001","after":1,"season":2026
        })));
        workflow
            .update(Some(&target), yaml, plan["approval"].as_str(), Some(2025))
            .unwrap();
        let target = target.reopen().unwrap();
        let unchanged = workflow
            .update(Some(&target), yaml, None, Some(2026))
            .unwrap();
        assert_eq!(unchanged["renumbering"], json!([]));
        assert_eq!(unchanged["approval"], "");
        let nfo = target.files[earlier]
            .iter()
            .find(|p| p.extension().is_some_and(|ext| ext == "nfo"))
            .unwrap();
        assert!(
            fs::read_to_string(root.join(nfo))
                .unwrap()
                .contains("<aired>2026-01-01</aired>")
        );
    }
}
