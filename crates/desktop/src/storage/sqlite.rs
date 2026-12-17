use crate::settings::Settings;
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::Path;
use tracking_core::{
    ActiveSession, FrameMetadata, FrameSelection, Snapshot, Task, TimeFrame, TrackingError,
    repository::Repository,
};
use uuid::Uuid;

#[cfg(test)]
#[path = "sqlite_tests.rs"]
mod tests;

pub struct SqliteRepository(Connection);

impl SqliteRepository {
    fn read_tags<P: rusqlite::Params>(
        connection: &Connection,
        sql: &str,
        params: P,
    ) -> Result<Vec<String>, String> {
        let mut statement = connection.prepare(sql).map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params, |row| row.get(0))
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        let mut connection = Connection::open(path).map_err(|error| error.to_string())?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|error| error.to_string())?;
        connection
            .execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(|error| error.to_string())?;
        let version: u32 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if version > 5 {
            return Err("This database requires a newer version of Kalaganaka.".into());
        }
        if version < 5 {
            let transaction = connection
                .transaction()
                .map_err(|error| error.to_string())?;
            if version == 0 {
                transaction
                    .execute_batch(include_str!("../../migrations/001_initial.sql"))
                    .map_err(|error| error.to_string())?;
            }
            if version < 2 {
                transaction
                    .execute_batch(include_str!("../../migrations/002_settings.sql"))
                    .map_err(|error| error.to_string())?;
            }
            if version < 3 {
                transaction
                    .execute_batch(include_str!("../../migrations/003_task_limit.sql"))
                    .map_err(|error| error.to_string())?;
            }
            if version < 4 {
                transaction
                    .execute_batch(include_str!(
                        "../../migrations/004_remove_task_limit_constraint.sql"
                    ))
                    .map_err(|error| error.to_string())?;
            }
            transaction
                .execute_batch(include_str!("../../migrations/005_frame_metadata.sql"))
                .map_err(|error| error.to_string())?;
            transaction.commit().map_err(|error| error.to_string())?;
        }
        Ok(Self(connection))
    }

    pub fn load_settings(&self) -> Result<Settings, String> {
        let (value, task_limit): (String, u32) = self
            .0
            .query_row(
                "SELECT theme, task_limit FROM settings WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| error.to_string())?;
        Ok(Settings {
            theme: value.parse()?,
            task_limit,
        })
    }

    pub fn save_settings(&self, settings: Settings) -> Result<(), String> {
        self.0
            .execute(
                "INSERT INTO settings (singleton, theme, task_limit) VALUES (1, ?1, ?2)
             ON CONFLICT(singleton) DO UPDATE SET theme = excluded.theme, task_limit = excluded.task_limit",
                params![settings.theme.as_str(), settings.task_limit],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn delete_frame(&mut self, frame: FrameSelection) -> Result<Snapshot, String> {
        let transaction = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let deleted = match frame {
            FrameSelection::Completed(id) => {
                let id = id.to_string();
                transaction
                    .execute("DELETE FROM frame_tags WHERE frame_id = ?1", [&id])
                    .map_err(|error| error.to_string())?;
                transaction
                    .execute("DELETE FROM time_frames WHERE id = ?1", [&id])
                    .map_err(|error| error.to_string())?
            }
            FrameSelection::Active(task, started_at) => {
                // Older databases may store the same instant with different precision.
                let active: Option<(String, String)> = transaction
                    .query_row(
                        "SELECT task_id, started_at FROM active_session WHERE singleton = 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(|error| error.to_string())?;
                let (stored_task, stored_start) =
                    active.ok_or_else(|| TrackingError::UnknownFrame.to_string())?;
                if parse_id(stored_task)? != task || parse_time(stored_start)? != started_at {
                    return Err(TrackingError::UnknownFrame.to_string());
                }
                transaction
                    .execute("DELETE FROM active_tags", [])
                    .map_err(|error| error.to_string())?;
                transaction
                    .execute("DELETE FROM active_session WHERE singleton = 1", [])
                    .map_err(|error| error.to_string())?
            }
        };
        if deleted == 0 {
            return Err(TrackingError::UnknownFrame.to_string());
        }
        let snapshot = Self::load_snapshot(&transaction)?;
        transaction.commit().map_err(|error| error.to_string())?;
        Ok(snapshot)
    }

    fn load_snapshot(connection: &Connection) -> Result<Snapshot, String> {
        let mut snapshot = Snapshot::default();
        let mut statement = connection
            .prepare("SELECT id, name, colour FROM tasks ORDER BY rowid")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (id, name, colour) = row.map_err(|error| error.to_string())?;
            snapshot.tasks.push(Task {
                id: parse_id(id)?,
                name,
                colour,
            });
        }
        let mut statement = connection
            .prepare(
                "SELECT id, task_id, started_at, ended_at, description FROM time_frames ORDER BY started_at",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (id, task_id, start, end, description) = row.map_err(|error| error.to_string())?;
            let tags = Self::read_tags(
                connection,
                "SELECT tag FROM frame_tags WHERE frame_id = ?1 ORDER BY rowid",
                [&id],
            )?;
            snapshot.frames.push(TimeFrame {
                id: parse_id(id)?,
                task_id: parse_id(task_id)?,
                started_at: parse_time(start)?,
                ended_at: parse_time(end)?,
                metadata: FrameMetadata { tags, description },
            });
        }
        let mut statement = connection
            .prepare("SELECT task_id, started_at, description FROM active_session")
            .map_err(|error| error.to_string())?;
        let mut rows = statement.query([]).map_err(|error| error.to_string())?;
        if let Some(row) = rows.next().map_err(|error| error.to_string())? {
            snapshot.active = Some(ActiveSession {
                task_id: parse_id(row.get(0).map_err(|error| error.to_string())?)?,
                started_at: parse_time(row.get(1).map_err(|error| error.to_string())?)?,
                metadata: FrameMetadata {
                    description: row.get(2).map_err(|error| error.to_string())?,
                    tags: Self::read_tags(
                        connection,
                        "SELECT tag FROM active_tags ORDER BY rowid",
                        [],
                    )?,
                },
            });
        }
        snapshot.tags = Self::read_tags(connection, "SELECT name FROM tags ORDER BY rowid", [])?;
        Ok(snapshot)
    }
}

fn parse_id(value: String) -> Result<Uuid, String> {
    Uuid::parse_str(&value).map_err(|error| error.to_string())
}
fn parse_time(value: String) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(&value)
        .map(|time| time.with_timezone(&Utc))
        .map_err(|error| error.to_string())
}
fn timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

impl Repository for SqliteRepository {
    type Error = String;

    fn load(&self) -> Result<Snapshot, String> {
        Self::load_snapshot(&self.0)
    }

    fn save(&mut self, snapshot: &Snapshot) -> Result<(), String> {
        let transaction = self.0.transaction().map_err(|error| error.to_string())?;
        for task in &snapshot.tasks {
            transaction.execute("INSERT INTO tasks (id, name, colour) VALUES (?1, ?2, ?3) ON CONFLICT(id) DO UPDATE SET name = excluded.name",
                params![task.id.to_string(), task.name, task.colour]).map_err(|error| error.to_string())?;
        }
        for tag in &snapshot.tags {
            transaction
                .execute("INSERT OR IGNORE INTO tags (name) VALUES (?1)", [tag])
                .map_err(|error| error.to_string())?;
        }
        for frame in &snapshot.frames {
            transaction.execute("INSERT INTO time_frames (id, task_id, started_at, ended_at, description) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(id) DO UPDATE SET started_at = excluded.started_at, ended_at = excluded.ended_at, description = excluded.description",
                params![frame.id.to_string(), frame.task_id.to_string(), timestamp(frame.started_at), timestamp(frame.ended_at), frame.metadata.description])
                .map_err(|error| error.to_string())?;
            transaction
                .execute(
                    "DELETE FROM frame_tags WHERE frame_id = ?1",
                    [frame.id.to_string()],
                )
                .map_err(|error| error.to_string())?;
            for tag in &frame.metadata.tags {
                transaction
                    .execute(
                        "INSERT INTO frame_tags (frame_id, tag) VALUES (?1, ?2)",
                        params![frame.id.to_string(), tag],
                    )
                    .map_err(|error| error.to_string())?;
            }
        }
        transaction
            .execute("DELETE FROM active_tags", [])
            .map_err(|error| error.to_string())?;
        transaction
            .execute("DELETE FROM active_session", [])
            .map_err(|error| error.to_string())?;
        if let Some(active) = &snapshot.active {
            transaction.execute("INSERT INTO active_session (singleton, task_id, started_at, description) VALUES (1, ?1, ?2, ?3)",
                params![active.task_id.to_string(), timestamp(active.started_at), active.metadata.description]).map_err(|error| error.to_string())?;
            for tag in &active.metadata.tags {
                transaction
                    .execute("INSERT INTO active_tags (tag) VALUES (?1)", [tag])
                    .map_err(|error| error.to_string())?;
            }
        }
        transaction.commit().map_err(|error| error.to_string())
    }
}
