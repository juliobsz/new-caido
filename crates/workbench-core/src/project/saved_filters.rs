use rusqlite::{Connection, params};
use std::fmt;

use crate::browse::{FilterError, HISTORY_FILTER_GRAMMAR_VERSION, HistoryFilter};

use super::{Project, ProjectError};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS saved_history_filters (
    name TEXT PRIMARY KEY CHECK (length(trim(name)) > 0),
    query TEXT NOT NULL,
    grammar_version INTEGER NOT NULL CHECK (grammar_version > 0)
) STRICT, WITHOUT ROWID;";

pub(super) fn ensure_table(conn: &Connection, path: &std::path::Path) -> Result<(), ProjectError> {
    conn.execute_batch(SCHEMA)
        .map_err(|err| ProjectError::sqlite(path, err))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedHistoryFilter {
    pub name: String,
    pub query: String,
    pub grammar_version: u32,
}

#[derive(Debug)]
pub enum SavedFilterError {
    Project(ProjectError),
    EmptyName,
    EmptyQuery,
    DuplicateName,
    Missing,
    InvalidQuery(FilterError),
}

impl fmt::Display for SavedFilterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Project(error) => error.fmt(f),
            Self::InvalidQuery(error) => {
                write!(f, "Invalid filter at byte {}. {error}", error.offset)
            }
            Self::EmptyName => f.write_str("Enter a name for the saved filter."),
            Self::EmptyQuery => f.write_str("Enter a history filter to save."),
            Self::DuplicateName => {
                f.write_str("A saved filter already has that name. Choose another name.")
            }
            Self::Missing => f.write_str("That saved filter no longer exists."),
        }
    }
}

impl std::error::Error for SavedFilterError {}

impl From<ProjectError> for SavedFilterError {
    fn from(error: ProjectError) -> Self {
        Self::Project(error)
    }
}

impl Project {
    pub fn saved_history_filters(&self) -> Result<Vec<SavedHistoryFilter>, ProjectError> {
        let sql = |err| ProjectError::sqlite(&self.info.path, err);
        let mut stmt = self
            .conn
            .prepare("SELECT name, query, grammar_version FROM saved_history_filters ORDER BY name")
            .map_err(sql)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(SavedHistoryFilter {
                    name: row.get(0)?,
                    query: row.get(1)?,
                    grammar_version: row.get(2)?,
                })
            })
            .map_err(sql)?;
        rows.collect::<Result<_, _>>().map_err(sql)
    }

    pub fn save_history_filter(
        &mut self,
        name: &str,
        query: &str,
    ) -> Result<SavedHistoryFilter, SavedFilterError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(SavedFilterError::EmptyName);
        }
        if query.trim().is_empty() {
            return Err(SavedFilterError::EmptyQuery);
        }
        HistoryFilter::parse(query).map_err(SavedFilterError::InvalidQuery)?;
        let inserted = self
            .conn
            .execute(
                "INSERT INTO saved_history_filters (name, query, grammar_version)
             VALUES (?1, ?2, ?3) ON CONFLICT(name) DO NOTHING",
                params![name, query, HISTORY_FILTER_GRAMMAR_VERSION],
            )
            .map_err(|err| ProjectError::sqlite(&self.info.path, err))?;
        if inserted == 0 {
            return Err(SavedFilterError::DuplicateName);
        }
        Ok(SavedHistoryFilter {
            name: name.into(),
            query: query.into(),
            grammar_version: HISTORY_FILTER_GRAMMAR_VERSION,
        })
    }

    pub fn remove_history_filter(&mut self, name: &str) -> Result<(), SavedFilterError> {
        let removed = self
            .conn
            .execute("DELETE FROM saved_history_filters WHERE name = ?1", [name])
            .map_err(|err| ProjectError::sqlite(&self.info.path, err))?;
        if removed == 0 {
            return Err(SavedFilterError::Missing);
        }
        Ok(())
    }
}
