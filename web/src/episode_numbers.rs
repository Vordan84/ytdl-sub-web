use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
};

use serde_json::{Value, json};

type Catalog = BTreeMap<String, (String, String)>;
pub(crate) type Current = BTreeMap<String, (u16, usize, String)>;

pub(crate) struct Video {
    pub id: String,
    pub year: u16,
    pub title: String,
    pub media: Option<PathBuf>,
}

struct Fallback {
    videos: Vec<Video>,
    current: Current,
}

impl Fallback {
    pub fn calculate(self) -> io::Result<Value> {
        let mut last_by_year = BTreeMap::<_, usize>::new();
        for (year, number, _) in self.current.values() {
            let last = last_by_year.entry(*year).or_default();
            *last = (*last).max(*number);
        }
        let mut rows = Vec::new();
        for video in self.videos {
            if self.current.contains_key(&video.id) {
                continue;
            }
            let number = last_by_year.entry(video.year).or_default();
            *number += 1;
            if *number > 9999 {
                return Err(io::Error::other(format!(
                    "Season {} has used all 9,999 episode numbers",
                    video.year
                )));
            }
            let filename = stem(video.year, *number, &suffix(&video.title, &video.id));
            rows.push((video.id, video.year, *number, filename));
        }
        Ok(json!({"rows": rows, "warnings": []}))
    }
}

pub(crate) struct Reservation {
    pub database: PathBuf,
    pub series: String,
    pub videos: Vec<Video>,
    pub catalog: Option<Catalog>,
}

impl Reservation {
    pub fn save(self) -> io::Result<Value> {
        use rusqlite::{Connection, OpenFlags, TransactionBehavior};

        let mut database =
            Connection::open_with_flags(self.database, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(io::Error::other)?;
        database
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(io::Error::other)?;
        let transaction = database
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        transaction
            .execute_batch(
                "
            CREATE TABLE IF NOT EXISTS episodes (
                series TEXT NOT NULL, video_id TEXT NOT NULL, year INTEGER NOT NULL,
                number INTEGER NOT NULL CHECK(number BETWEEN 1 AND 9999), stem TEXT NOT NULL,
                PRIMARY KEY (series, video_id), UNIQUE (series, year, number)
            );
        ",
            )
            .map_err(io::Error::other)?;
        let mut current = {
            let mut statement = transaction
                .prepare("SELECT video_id, year, number, stem FROM episodes WHERE series = ?")
                .map_err(io::Error::other)?;
            statement
                .query_map([&self.series], |row| {
                    Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
                })
                .map_err(io::Error::other)?
                .collect::<rusqlite::Result<Current>>()
                .map_err(io::Error::other)?
        };
        let planned = match self.catalog {
            Some(catalog) => Publication {
                series: self.series.clone(),
                year: None,
                videos: self.videos,
                catalog,
                current: current.clone(),
            }
            .calculate()?,
            None => Fallback {
                videos: self.videos,
                current: current.clone(),
            }
            .calculate()?,
        };
        let rows: Vec<(String, u16, usize, String)> =
            serde_json::from_value(planned["rows"].clone())?;
        for (id, year, number, name) in rows {
            transaction.execute(
                "INSERT INTO episodes (series, video_id, year, number, stem) VALUES (?, ?, ?, ?, ?)",
                (&self.series, &id, year, number, &name),
            ).map_err(io::Error::other)?;
            current.insert(id, (year, number, name));
        }
        transaction.commit().map_err(io::Error::other)?;
        Ok(json!({"current": current, "warnings": planned["warnings"]}))
    }
}

pub(crate) struct Publication {
    pub series: String,
    pub year: Option<u16>,
    pub videos: Vec<Video>,
    pub catalog: Catalog,
    pub current: Current,
}

impl Publication {
    pub fn calculate(self) -> io::Result<Value> {
        let rankings = rankings(&self.catalog)?;
        match self.year {
            Some(year) => self.renumber(year, &rankings),
            None => self.assign_new(&rankings),
        }
    }

    fn assign_new(&self, rankings: &Rankings<'_>) -> io::Result<Value> {
        let ranks: BTreeMap<_, _> = rankings
            .iter()
            .flat_map(|(year, ranking)| {
                ranking
                    .iter()
                    .enumerate()
                    .map(move |(number, id)| (*id, (*year, number + 1)))
            })
            .collect();
        let mut occupied: BTreeSet<_> = self
            .current
            .values()
            .map(|(year, number, _)| (*year, *number))
            .collect();
        let mut rows = Vec::new();
        let mut warnings = Vec::new();
        for video in &self.videos {
            if self.current.contains_key(&video.id) {
                continue;
            }
            let &(year, mut number) = ranks.get(video.id.as_str()).ok_or_else(|| {
                io::Error::other(format!("Missing publication rank for {}", video.id))
            })?;
            if occupied.contains(&(year, number)) {
                let latest = occupied
                    .range((year, 0)..=(year, usize::MAX))
                    .next_back()
                    .map_or(0, |(_, number)| *number);
                number = rankings[&year].len().max(latest) + 1;
                warnings.push(format!(
                    "Publication rank is already assigned for {}; using episode {number}. Preview renumbering to reconcile the season.",
                    video.id
                ));
            }
            check_number(year, number)?;
            occupied.insert((year, number));
            rows.push((
                &video.id,
                year,
                number,
                stem(year, number, &suffix(&video.title, &video.id)),
            ));
        }
        Ok(json!({"rows": rows, "warnings": warnings}))
    }

    fn renumber(&self, year: u16, rankings: &Rankings<'_>) -> io::Result<Value> {
        let mut original: BTreeMap<&str, u16> = self
            .current
            .iter()
            .map(|(id, (year, _, _))| (id.as_str(), *year))
            .collect();
        for video in &self.videos {
            original.entry(&video.id).or_insert(video.year);
        }
        let published: BTreeMap<_, _> = rankings
            .iter()
            .flat_map(|(year, ranking)| ranking.iter().map(move |id| (*id, *year)))
            .collect();
        let mut impacted = BTreeSet::from([year]);
        loop {
            let linked: BTreeSet<_> = original
                .iter()
                .filter_map(|(id, previous)| {
                    let next = published.get(id)?;
                    (impacted.contains(previous) || impacted.contains(next))
                        .then_some([*previous, *next])
                })
                .flatten()
                .collect();
            if linked.is_subset(&impacted) {
                break;
            }
            impacted.extend(linked);
        }
        let selected: Vec<_> = self
            .videos
            .iter()
            .filter(|video| {
                impacted.contains(&original[video.id.as_str()])
                    || published
                        .get(video.id.as_str())
                        .is_some_and(|year| impacted.contains(year))
            })
            .collect();
        if selected.is_empty() {
            return Err(io::Error::other(format!(
                "No archived videos were found for the publication update to season {year}."
            )));
        }
        let missing: Vec<_> = selected
            .iter()
            .filter_map(|video| {
                (!published.contains_key(video.id.as_str())).then_some(video.id.as_str())
            })
            .collect();
        if !missing.is_empty() {
            return Err(io::Error::other(format!(
                "YouTube did not provide publication dates for: {}",
                missing.join(", ")
            )));
        }
        let local: BTreeMap<_, _> = selected
            .iter()
            .map(|video| (video.id.as_str(), *video))
            .collect();
        let mut rows = Vec::new();
        let mut changes = Vec::new();
        let mut previous: Vec<_> = self.current.iter().collect();
        previous.sort_by_key(|(_, (_, number, _))| *number);
        for season in &impacted {
            let ranking = rankings.get(season).map_or(&[][..], Vec::as_slice);
            let mut occupied: BTreeSet<_> = (1..=ranking.len()).collect();
            for (index, id) in ranking.iter().enumerate() {
                let number = index + 1;
                let old = self.current.get(*id);
                let video = local.get(id);
                let title = video.map_or(self.catalog[*id].1.as_str(), |video| &video.title);
                let tail = old.map_or_else(
                    || suffix(title, id),
                    |(_, _, name)| stem_suffix(name).to_owned(),
                );
                rows.push((*id, *season, number, stem(*season, number, &tail)));
                if let Some(video) = video {
                    let before = old
                        .map(|(season, number, _)| (*season, *number))
                        .or_else(|| video.media.as_deref().and_then(filename_number));
                    if before != Some((*season, number)) {
                        let before = before.filter(|(_, number)| *number != 0).map_or_else(
                            || "Unassigned".into(),
                            |(season, number)| format!("S{season}E{number:03}"),
                        );
                        changes.push(json!({"title": title, "before": before, "after": number, "season": season}));
                    }
                }
            }
            for (id, (old_year, old_number, old_name)) in &previous {
                if old_year != season || self.catalog.contains_key(id.as_str()) {
                    continue;
                }
                let (number, name) = if occupied.contains(old_number) {
                    let number = occupied.last().copied().unwrap_or_default() + 1;
                    (number, stem(*season, number, stem_suffix(old_name)))
                } else {
                    (*old_number, old_name.clone())
                };
                rows.push((id.as_str(), *season, number, name));
                occupied.insert(number);
            }
            check_number(*season, occupied.last().copied().unwrap_or_default())?;
        }
        Ok(json!({
            "ids": selected.iter().map(|video| &video.id).collect::<Vec<_>>(),
            "assignments": {"series": self.series, "years": impacted, "publication_rows": rows},
            "changes": changes
        }))
    }
}

type Rankings<'a> = BTreeMap<u16, Vec<&'a str>>;

fn rankings(catalog: &Catalog) -> io::Result<Rankings<'_>> {
    let mut sorted: Vec<_> = catalog.iter().collect();
    sorted.sort_unstable_by_key(|(id, (published, _))| (published, *id));
    let mut rankings = BTreeMap::<_, Vec<_>>::new();
    for (id, (published, _)) in sorted {
        let year = published
            .get(..4)
            .and_then(|year| year.parse::<u16>().ok())
            .ok_or_else(|| io::Error::other(format!("Invalid publication date for {id}")))?;
        rankings.entry(year).or_default().push(id.as_str());
    }
    Ok(rankings)
}

fn check_number(season: u16, number: usize) -> io::Result<()> {
    if number > 9999 {
        return Err(io::Error::other(format!(
            "Season {season} has no available episode number."
        )));
    }
    Ok(())
}

fn stem(year: u16, number: usize, tail: &str) -> String {
    format!("S{year}E{number:03} - {tail}")
}

fn stem_suffix(name: &str) -> &str {
    name.split_once(" - ").map_or("", |(_, tail)| tail)
}

fn suffix(title: &str, id: &str) -> String {
    format!("{} [{id}]", safe_title(title))
}

pub(crate) fn safe_title(title: &str) -> String {
    let title = title.replace(|ch: char| ch < ' ' || r#"<>:"/\|?*[]"#.contains(ch), "_");
    let title = title.trim_matches([' ', '.']);
    let mut end = 150.min(title.len());
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    let title = title[..end].trim_end_matches([' ', '.']);
    let title = if title.is_empty() { "Untitled" } else { title };
    title.to_owned()
}

fn filename_number(path: &std::path::Path) -> Option<(u16, usize)> {
    let (prefix, _) = path.file_name()?.to_str()?.split_once(" - ")?;
    let (year, number) = prefix.strip_prefix('S')?.split_once('E')?;
    if year.len() != 4
        || !(3..=4).contains(&number.len())
        || !year
            .bytes()
            .chain(number.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((year.parse().ok()?, number.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_reservations_keep_unique_numbers_and_retry_keeps_existing_row() {
        let database = tempfile::NamedTempFile::new().unwrap();
        let start = std::sync::Barrier::new(2);
        let reserve = |id: &str| {
            Reservation {
                database: database.path().to_owned(),
                series: "example".to_owned(),
                videos: vec![Video {
                    id: id.to_owned(),
                    year: 2026,
                    title: id.to_owned(),
                    media: None,
                }],
                catalog: None,
            }
            .save()
            .unwrap()
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                reserve("first");
            });
            start.wait();
            reserve("second");
        });
        let result = reserve("first");
        let values = result["current"].as_object().unwrap();
        assert_eq!(values.len(), 2);
        let numbers: BTreeSet<_> = values
            .values()
            .map(|row| row[1].as_u64().unwrap())
            .collect();
        assert_eq!(numbers, BTreeSet::from([1, 2]));
    }
}
