use std::{collections::BTreeMap, fs, io, path::Path};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Input,
    Output,
}

#[derive(Clone, Deserialize)]
pub(crate) struct Candidate {
    pub kind: Kind,
    pub name: String,
    pub settings: String,
}

pub(crate) struct SharedProfile {
    pub candidate: Candidate,
    pub subscriptions: usize,
}

impl Kind {
    fn table(self) -> &'static str {
        match self {
            Self::Input => "input_profiles",
            Self::Output => "output_profiles",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
        }
    }
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct Profiles {
    pub input: BTreeMap<String, String>,
    pub output: BTreeMap<String, String>,
    pub assignments: BTreeMap<String, Assignment>,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct Assignment {
    pub input: String,
    pub output: String,
}

impl Profiles {
    pub fn input_for(&self, name: &str) -> &str {
        self.assignments
            .get(name)
            .map_or("", |assignment| &assignment.input)
    }

    pub fn output_for(&self, name: &str) -> &str {
        self.assignments
            .get(name)
            .map_or("", |assignment| &assignment.output)
    }

    fn definitions(&mut self, kind: Kind) -> &mut BTreeMap<String, String> {
        match kind {
            Kind::Input => &mut self.input,
            Kind::Output => &mut self.output,
        }
    }

    pub fn for_run(&self, names: &[String]) -> BTreeMap<&str, BTreeMap<&str, &str>> {
        self.assignments
            .iter()
            .filter(|(name, _)| names.is_empty() || names.contains(name))
            .filter_map(|(name, assignment)| {
                let mut options = BTreeMap::new();
                if let Some(text) = self.input.get(&assignment.input) {
                    options.insert("input", text.as_str());
                }
                if let Some(text) = self.output.get(&assignment.output) {
                    options.insert("output", text.as_str());
                }
                (!options.is_empty()).then_some((name.as_str(), options))
            })
            .collect()
    }
}

use crate::schedules::{ActivityStatus, Schedule, ScheduleActivity, Schedules};
use uuid::Uuid;

pub(crate) struct ProfileStore {
    connection: Connection,
}

impl ProfileStore {
    pub fn open(directory: &Path) -> io::Result<Self> {
        let mut connection =
            Connection::open(directory.join("profiles.sqlite3")).map_err(io::Error::other)?;
        connection
            .pragma_update(None, "foreign_keys", true)
            .map_err(io::Error::other)?;
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(io::Error::other)?;
        match version {
            0 => Self::initialize(&mut connection, directory)?,
            1..=6 => {}
            _ => return Err(io::Error::other("Unsupported profile database version")),
        }
        if version < 2 {
            let transaction = connection.transaction().map_err(io::Error::other)?;
            transaction
                .execute_batch(
                    "CREATE TABLE schedules (
                    id TEXT PRIMARY KEY NOT NULL,
                    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
                    time TEXT NOT NULL,
                    days INTEGER NOT NULL CHECK(days BETWEEN 1 AND 127)
                );
                CREATE TABLE schedule_assignments (
                    subscription TEXT PRIMARY KEY NOT NULL,
                    schedule_id TEXT NOT NULL REFERENCES schedules(id) ON DELETE CASCADE
                );
                PRAGMA user_version = 2;",
                )
                .map_err(io::Error::other)?;
            transaction.commit().map_err(io::Error::other)?;
        }
        if version < 3 {
            let transaction = connection.transaction().map_err(io::Error::other)?;
            transaction
                .execute_batch(
                    "CREATE TABLE schedule_events (
                    id INTEGER PRIMARY KEY,
                    at INTEGER NOT NULL,
                    schedule_name TEXT NOT NULL,
                    warning INTEGER NOT NULL,
                    message TEXT NOT NULL,
                    run_id TEXT
                );
                CREATE INDEX schedule_events_at ON schedule_events(at);
                PRAGMA user_version = 3;",
                )
                .map_err(io::Error::other)?;
            transaction.commit().map_err(io::Error::other)?;
        }
        if version < 4 {
            let transaction = connection.transaction().map_err(io::Error::other)?;
            transaction
                .execute_batch(
                    "CREATE TABLE imported_shared_profiles (
                    kind TEXT NOT NULL,
                    settings TEXT NOT NULL,
                    PRIMARY KEY (kind, settings)
                );
                PRAGMA user_version = 4;",
                )
                .map_err(io::Error::other)?;
            transaction.commit().map_err(io::Error::other)?;
        }
        if version < 5 {
            let transaction = connection.transaction().map_err(io::Error::other)?;
            transaction.execute_batch(
                "CREATE TABLE schedule_assignments_v5 (
                    subscription TEXT NOT NULL,
                    schedule_id TEXT NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
                    PRIMARY KEY (subscription, schedule_id)
                );
                INSERT INTO schedule_assignments_v5 SELECT subscription, schedule_id FROM schedule_assignments;
                DROP TABLE schedule_assignments;
                ALTER TABLE schedule_assignments_v5 RENAME TO schedule_assignments;
                CREATE INDEX schedule_assignments_schedule ON schedule_assignments(schedule_id);
                PRAGMA user_version = 5;"
            ).map_err(io::Error::other)?;
            transaction.commit().map_err(io::Error::other)?;
        }
        if version < 6 {
            let transaction = connection.transaction().map_err(io::Error::other)?;
            transaction
                .execute_batch(
                    "CREATE TABLE scheduler_settings (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    time_zone TEXT NOT NULL
                );
                PRAGMA user_version = 6;",
                )
                .map_err(io::Error::other)?;
            transaction.commit().map_err(io::Error::other)?;
        }
        Ok(Self { connection })
    }

    fn initialize(connection: &mut Connection, directory: &Path) -> io::Result<()> {
        let legacy = match fs::read(directory.join("profiles.json")) {
            Ok(bytes) => serde_json::from_slice::<Profiles>(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Profiles::default(),
            Err(error) => return Err(error),
        };
        let transaction = connection.transaction().map_err(io::Error::other)?;
        transaction.execute_batch(
            "CREATE TABLE input_profiles (name TEXT PRIMARY KEY NOT NULL, settings TEXT NOT NULL);
             CREATE TABLE output_profiles (name TEXT PRIMARY KEY NOT NULL, settings TEXT NOT NULL);
             CREATE TABLE assignments (
                 subscription TEXT PRIMARY KEY NOT NULL,
                 input TEXT REFERENCES input_profiles(name) ON UPDATE CASCADE ON DELETE RESTRICT,
                 output TEXT REFERENCES output_profiles(name) ON UPDATE CASCADE ON DELETE RESTRICT,
                 CHECK (input IS NOT NULL OR output IS NOT NULL)
             );"
        ).map_err(io::Error::other)?;
        for (kind, definitions) in [(Kind::Input, legacy.input), (Kind::Output, legacy.output)] {
            for (name, text) in definitions {
                Self::insert(&transaction, kind, &name, &text).map_err(io::Error::other)?;
            }
        }
        for (name, assignment) in legacy.assignments {
            Self::put_assignment(&transaction, &name, &assignment).map_err(io::Error::other)?;
        }
        transaction
            .pragma_update(None, "user_version", 1)
            .map_err(io::Error::other)?;
        transaction.commit().map_err(io::Error::other)
    }

    pub fn read(&self) -> rusqlite::Result<Profiles> {
        let mut profiles = Profiles::default();
        for kind in [Kind::Input, Kind::Output] {
            let mut statement = self
                .connection
                .prepare(&format!("SELECT name, settings FROM {}", kind.table()))?;
            for row in statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))? {
                let (name, text) = row?;
                profiles.definitions(kind).insert(name, text);
            }
        }
        let mut statement = self.connection.prepare(
            "SELECT subscription, COALESCE(input, ''), COALESCE(output, '') FROM assignments",
        )?;
        for row in statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                Assignment {
                    input: row.get(1)?,
                    output: row.get(2)?,
                },
            ))
        })? {
            let (name, assignment) = row?;
            profiles.assignments.insert(name, assignment);
        }
        Ok(profiles)
    }

    fn insert(
        connection: &Connection,
        kind: Kind,
        name: &str,
        text: &str,
    ) -> rusqlite::Result<usize> {
        connection.execute(
            &format!(
                "INSERT INTO {} (name, settings) VALUES (?1, ?2)",
                kind.table()
            ),
            params![name, text],
        )
    }

    pub fn save(
        &self,
        kind: Kind,
        name: &str,
        text: &str,
        previous: Option<&str>,
    ) -> rusqlite::Result<usize> {
        match previous {
            Some(previous) => self.connection.execute(
                &format!(
                    "UPDATE {} SET name = ?1, settings = ?2 WHERE name = ?3",
                    kind.table()
                ),
                params![name, text, previous],
            ),
            None => Self::insert(&self.connection, kind, name, text),
        }
    }

    pub fn delete(&self, kind: Kind, name: &str) -> rusqlite::Result<usize> {
        self.connection.execute(
            &format!("DELETE FROM {} WHERE name = ?1", kind.table()),
            [name],
        )
    }

    pub fn import(&mut self, candidates: &[SharedProfile]) -> rusqlite::Result<()> {
        let mut profiles = self.read()?;
        let transaction = self.connection.transaction()?;
        for shared in candidates {
            let candidate = &shared.candidate;
            let recorded = transaction.execute(
                "INSERT OR IGNORE INTO imported_shared_profiles (kind, settings) VALUES (?1, ?2)",
                params![candidate.kind.key(), candidate.settings],
            )?;
            let definitions = profiles.definitions(candidate.kind);
            if recorded == 0 || definitions.values().any(|text| text == &candidate.settings) {
                continue;
            }
            let base: String = candidate.name.chars().take(70).collect();
            let mut name = base.clone();
            for number in 2.. {
                if !definitions.contains_key(&name) {
                    break;
                }
                name = format!("{base} ({number})");
            }
            Self::insert(&transaction, candidate.kind, &name, &candidate.settings)?;
            definitions.insert(name, candidate.settings.clone());
        }
        transaction.commit()
    }

    pub fn schedules(&self) -> rusqlite::Result<Schedules> {
        let saved: Option<String> = self
            .connection
            .query_row(
                "SELECT time_zone FROM scheduler_settings WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let time_zone = saved
            .map(|name| name.parse().map_err(|_| rusqlite::Error::InvalidQuery))
            .transpose()?;
        let mut schedules = Schedules {
            time_zone,
            ..Schedules::default()
        };
        let mut query = self
            .connection
            .prepare("SELECT id, name, time, days FROM schedules ORDER BY name")?;
        for row in query.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get(1)?,
                row.get::<_, String>(2)?,
                row.get(3)?,
            ))
        })? {
            let (id, name, time, days) = row?;
            schedules.entries.push(Schedule {
                id: id
                    .parse()
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
                name,
                time: time
                    .parse()
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
                days,
            });
        }
        let mut query = self
            .connection
            .prepare("SELECT subscription, schedule_id FROM schedule_assignments")?;
        for row in query.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (subscription, id) = row?;
            schedules
                .assignments
                .entry(subscription)
                .or_default()
                .insert(
                    id.parse().map_err(|error| {
                        rusqlite::Error::ToSqlConversionFailure(Box::new(error))
                    })?,
                );
        }
        Ok(schedules)
    }

    pub fn record_schedule_event(
        &self,
        at: chrono::DateTime<chrono::Utc>,
        name: &str,
        status: ActivityStatus,
        message: &str,
        run_id: Option<Uuid>,
    ) {
        if let Err(error) = self.connection.execute(
            "INSERT INTO schedule_events (at, schedule_name, warning, message, run_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                at.timestamp(),
                name,
                status == ActivityStatus::Warning,
                message,
                run_id.map(|id| id.to_string())
            ],
        ) {
            eprintln!("Unable to record schedule event for {name}: {error}");
        }
    }

    pub fn schedule_events_since(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> rusqlite::Result<Vec<ScheduleActivity>> {
        let mut statement = self.connection.prepare(
            "SELECT at, schedule_name, warning, message, run_id FROM schedule_events
             WHERE at >= ?1 ORDER BY at DESC",
        )?;
        statement
            .query_map([since.timestamp()], |row| {
                let timestamp: i64 = row.get(0)?;
                let at = chrono::DateTime::from_timestamp(timestamp, 0)
                    .ok_or(rusqlite::Error::IntegralValueOutOfRange(0, timestamp))?;
                let warning: bool = row.get(2)?;
                let run_id = row
                    .get::<_, Option<String>>(4)?
                    .and_then(|id| id.parse().ok());
                Ok(ScheduleActivity {
                    at,
                    name: row.get(1)?,
                    status: if warning {
                        ActivityStatus::Warning
                    } else {
                        ActivityStatus::Failed
                    },
                    message: row.get(3)?,
                    run_id,
                })
            })?
            .collect()
    }

    pub fn save_schedule_time_zone(&self, zone: Option<chrono_tz::Tz>) -> rusqlite::Result<()> {
        match zone {
            Some(zone) => self.connection.execute(
                "INSERT INTO scheduler_settings VALUES (1, ?)
                 ON CONFLICT(id) DO UPDATE SET time_zone = excluded.time_zone",
                [zone.name()],
            )?,
            None => self
                .connection
                .execute("DELETE FROM scheduler_settings WHERE id = 1", [])?,
        };
        Ok(())
    }

    pub fn save_schedule(&self, schedule: &Schedule, new: bool) -> rusqlite::Result<usize> {
        let sql = if new {
            "INSERT INTO schedules (id, name, time, days) VALUES (?1, ?2, ?3, ?4)"
        } else {
            "UPDATE schedules SET name = ?2, time = ?3, days = ?4 WHERE id = ?1"
        };
        self.connection.execute(
            sql,
            rusqlite::params![
                schedule.id.to_string(),
                schedule.name,
                schedule.time.to_string(),
                schedule.days
            ],
        )
    }

    pub fn delete_schedule(&self, id: Uuid) -> rusqlite::Result<usize> {
        self.connection
            .execute("DELETE FROM schedules WHERE id = ?1", [id.to_string()])
    }

    pub fn assign_schedules(&self, name: &str, ids: &[Uuid]) -> rusqlite::Result<()> {
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute(
            "DELETE FROM schedule_assignments WHERE subscription = ?1",
            [name],
        )?;
        for id in ids {
            transaction.execute(
                "INSERT INTO schedule_assignments (subscription, schedule_id) VALUES (?1, ?2)",
                rusqlite::params![name, id.to_string()],
            )?;
        }
        transaction.commit()
    }

    pub async fn rename_subscription(
        &mut self,
        old: &str,
        new: &str,
        edit_yaml: impl Future<Output = Result<(), String>>,
    ) -> Result<Result<(), String>, rusqlite::Error> {
        self.connection.execute_batch("BEGIN IMMEDIATE")?;
        let renamed = ["assignments", "schedule_assignments"]
            .into_iter()
            .try_for_each(|table| {
                self.connection
                    .execute(
                        &format!("UPDATE {table} SET subscription = ?2 WHERE subscription = ?1"),
                        [old, new],
                    )
                    .map(|_| ())
            });
        match renamed {
            Ok(_) => match edit_yaml.await {
                Ok(()) => {
                    if let Err(error) = self.connection.execute_batch("COMMIT") {
                        let _ = self.connection.execute_batch("ROLLBACK");
                        return Err(error);
                    }
                    Ok(Ok(()))
                }
                Err(error) => {
                    self.connection.execute_batch("ROLLBACK")?;
                    Ok(Err(error))
                }
            },
            Err(error) => {
                self.connection.execute_batch("ROLLBACK")?;
                Err(error)
            }
        }
    }

    pub fn assign(&self, name: &str, assignment: &Assignment) -> rusqlite::Result<usize> {
        Self::put_assignment(&self.connection, name, assignment)
    }

    fn put_assignment(
        connection: &Connection,
        name: &str,
        assignment: &Assignment,
    ) -> rusqlite::Result<usize> {
        let input = (!assignment.input.is_empty()).then_some(&assignment.input);
        let output = (!assignment.output.is_empty()).then_some(&assignment.output);
        if input.is_none() && output.is_none() {
            return connection.execute("DELETE FROM assignments WHERE subscription = ?1", [name]);
        }
        connection.execute(
            "INSERT INTO assignments (subscription, input, output) VALUES (?1, ?2, ?3)
             ON CONFLICT(subscription) DO UPDATE SET input = excluded.input, output = excluded.output",
            params![name, input, output],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn importing_shared_profiles_preserves_existing_definitions_and_assignments() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::open(directory.path()).unwrap();
        store
            .save(Kind::Input, "Max 1080p", "existing", None)
            .unwrap();
        store
            .assign(
                "Channel",
                &Assignment {
                    input: "Max 1080p".into(),
                    output: String::new(),
                },
            )
            .unwrap();
        let profiles = [SharedProfile {
            candidate: Candidate {
                name: "Max 1080p".into(),
                kind: Kind::Input,
                settings: "format: best".into(),
            },
            subscriptions: 2,
        }];
        store.import(&profiles).unwrap();
        store.import(&profiles).unwrap();
        let stored = store.read().unwrap();
        assert_eq!(stored.input.len(), 2);
        assert_eq!(stored.input["Max 1080p"], "existing");
        assert_eq!(stored.input["Max 1080p (2)"], "format: best");
        assert_eq!(stored.input_for("Channel"), "Max 1080p");
        store.delete(Kind::Input, "Max 1080p (2)").unwrap();
        drop(store);
        let mut restarted = ProfileStore::open(directory.path()).unwrap();
        restarted.import(&profiles).unwrap();
        assert!(
            !restarted
                .read()
                .unwrap()
                .input
                .contains_key("Max 1080p (2)")
        );
    }

    #[test]
    fn version_four_schedule_assignments_survive_the_multi_schedule_migration() {
        let directory = tempfile::tempdir().unwrap();
        let store = ProfileStore::open(directory.path()).unwrap();
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        for (id, name) in [(first, "Early"), (second, "Late")] {
            store
                .save_schedule(
                    &super::Schedule {
                        id,
                        name: name.to_owned(),
                        time: "09:00".parse().unwrap(),
                        days: 127,
                    },
                    true,
                )
                .unwrap();
        }
        store
            .connection
            .execute_batch(
                "
            DROP TABLE scheduler_settings;
            DROP TABLE schedule_assignments;
            CREATE TABLE schedule_assignments (
                subscription TEXT PRIMARY KEY NOT NULL,
                schedule_id TEXT NOT NULL REFERENCES schedules(id) ON DELETE CASCADE
            );
            PRAGMA user_version = 4;
        ",
            )
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO schedule_assignments VALUES ('Channel', ?)",
                [first.to_string()],
            )
            .unwrap();
        drop(store);
        let store = ProfileStore::open(directory.path()).unwrap();
        assert!(store.schedules().unwrap().selected("Channel", &first));
        store.assign_schedules("Channel", &[first, second]).unwrap();
        assert!(store.schedules().unwrap().selected("Channel", &second));
        store.delete_schedule(first).unwrap();
        let schedules = store.schedules().unwrap();
        assert!(!schedules.selected("Channel", &first));
        assert!(schedules.selected("Channel", &second));
    }

    #[test]
    fn migration_rename_and_delete_preserve_profile_references() {
        let directory = tempfile::tempdir().unwrap();
        let legacy = directory.path().join("profiles.json");
        fs::write(
            &legacy,
            r#"{"input":{"HD":"format"},"output":{"Library":"output"},
                "assignments":{"Channel":{"input":"HD","output":"Library"}}}"#,
        )
        .unwrap();

        let store = ProfileStore::open(directory.path()).unwrap();
        assert_eq!(store.read().unwrap().input_for("Channel"), "HD");
        assert_eq!(store.read().unwrap().output_for("Channel"), "Library");
        assert!(store.delete(Kind::Input, "HD").is_err());
        assert!(store.delete(Kind::Output, "Library").is_err());
        assert!(
            store
                .assign(
                    "Channel",
                    &Assignment {
                        input: "Library".into(),
                        output: String::new()
                    }
                )
                .is_err()
        );
        assert_eq!(
            store
                .save(Kind::Input, "720p", "format", Some("HD"))
                .unwrap(),
            1
        );
        assert_eq!(store.read().unwrap().input_for("Channel"), "720p");
        assert_eq!(store.read().unwrap().output_for("Channel"), "Library");
        assert!(
            store
                .save(Kind::Input, "720p", "other format", None)
                .is_err()
        );

        store
            .assign(
                "Channel",
                &Assignment {
                    input: String::new(),
                    output: "Library".into(),
                },
            )
            .unwrap();
        assert_eq!(store.delete(Kind::Input, "720p").unwrap(), 1);
        drop(store);

        let reopened = ProfileStore::open(directory.path()).unwrap();
        let profiles = reopened.read().unwrap();
        assert!(profiles.input.is_empty());
        assert_eq!(profiles.output_for("Channel"), "Library");
        assert!(legacy.exists());
    }

    #[test]
    fn dangling_legacy_assignment_rolls_back_migration() {
        let directory = tempfile::tempdir().unwrap();
        let legacy = directory.path().join("profiles.json");
        fs::write(
            &legacy,
            r#"{"input":{},"output":{},"assignments":{"Channel":{"input":"Missing","output":""}}}"#,
        )
        .unwrap();
        assert!(ProfileStore::open(directory.path()).is_err());

        fs::write(&legacy, r#"{"input":{},"output":{},"assignments":{}}"#).unwrap();
        assert!(ProfileStore::open(directory.path()).is_ok());
    }
}
