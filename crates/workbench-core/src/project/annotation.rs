//! Exchange annotations: a user's note and color for one stored exchange
//! (`docs/specs/projects.md`, Annotation record and Write annotation).
//!
//! Annotations live in their own table. Writing, replacing or removing one
//! never touches exchange, message, header or body rows, so captured evidence
//! stays byte-for-byte unchanged.

use std::fmt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::{ExchangeId, ProjectError, ProjectId};

/// Largest accepted note, in UTF-8 bytes (64 KiB).
pub const MAX_ANNOTATION_NOTE_BYTES: usize = 64 * 1024;

/// Tables required by schema v4 in addition to v1–v3 tables.
pub(crate) const REQUIRED_V4_TABLES: [&str; 1] = ["exchange_annotations"];

/// Schema v4 additions (M4.1): at most one annotation per exchange. A row
/// always carries a color or a non-empty note; clearing both deletes it.
pub(crate) const SCHEMA_V4_EXTENSIONS: &str = "
CREATE TABLE exchange_annotations (
    exchange_id   INTEGER PRIMARY KEY REFERENCES exchanges(id),
    color         TEXT    CHECK (color IS NULL OR color IN (
                      'red',
                      'orange',
                      'yellow',
                      'green',
                      'blue',
                      'purple'
                  )),
    note          TEXT    NOT NULL CHECK (length(CAST(note AS BLOB)) <= 65536),
    updated_at_ms INTEGER NOT NULL,
    CHECK (color IS NOT NULL OR note <> '')
) STRICT;
";

/// Highlight color of an annotated exchange. Every color has a text label,
/// so the UI never conveys it by color alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnnotationColor {
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
}

impl AnnotationColor {
    /// Every color, in display order.
    pub const ALL: [Self; 6] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Blue,
        Self::Purple,
    ];

    /// Stable stored identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Red => "red",
            Self::Orange => "orange",
            Self::Yellow => "yellow",
            Self::Green => "green",
            Self::Blue => "blue",
            Self::Purple => "purple",
        }
    }

    /// Human-readable name, used as the color's text alternative.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Blue => "Blue",
            Self::Purple => "Purple",
        }
    }

    fn parse(raw: &str, path: &Path) -> Result<Self, ProjectError> {
        Self::ALL
            .into_iter()
            .find(|color| color.as_str() == raw)
            .ok_or_else(|| ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("unknown annotation color {raw:?}"),
            })
    }
}

impl fmt::Display for AnnotationColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// The editable content of an annotation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Annotation {
    pub color: Option<AnnotationColor>,
    pub note: String,
}

impl Annotation {
    /// True when there is nothing to keep: no color and a note that is empty
    /// or only whitespace. Saving an empty annotation removes the stored one.
    pub fn is_empty(&self) -> bool {
        self.color.is_none() && self.note.trim().is_empty()
    }

    fn validate(&self) -> Result<(), ProjectError> {
        if self.note.len() > MAX_ANNOTATION_NOTE_BYTES {
            return Err(ProjectError::InvalidArgument {
                reason: "the note is longer than 64 KiB",
            });
        }
        Ok(())
    }
}

/// A committed annotation as stored in the project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredAnnotation {
    pub exchange_id: ExchangeId,
    pub annotation: Annotation,
    /// Commit time in milliseconds since the Unix epoch.
    pub updated_at_ms: i64,
}

/// Acknowledgement of a committed annotation write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationSaved {
    pub project_id: ProjectId,
    pub exchange_id: ExchangeId,
    /// The annotation now stored, or `None` when the write removed it.
    pub stored: Option<StoredAnnotation>,
}

pub(crate) fn read_annotation(
    conn: &Connection,
    path: &Path,
    exchange_id: ExchangeId,
) -> Result<Option<StoredAnnotation>, ProjectError> {
    let row = conn
        .query_row(
            "SELECT color, note, updated_at_ms FROM exchange_annotations WHERE exchange_id = ?1",
            [exchange_id.as_i64()],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|err| ProjectError::sqlite(path, err))?;
    let Some((color, note, updated_at_ms)) = row else {
        return Ok(None);
    };
    let color = color
        .map(|raw| AnnotationColor::parse(&raw, path))
        .transpose()?;
    Ok(Some(StoredAnnotation {
        exchange_id,
        annotation: Annotation { color, note },
        updated_at_ms,
    }))
}

/// Replaces, or for an empty annotation removes, the annotation of one
/// exchange in a single `IMMEDIATE` transaction and returns what is stored
/// after commit. When `expected_project` is given, the write is refused with
/// [`ProjectError::ProjectChanged`] unless the database is that project.
pub(crate) fn write_annotation(
    conn: &mut Connection,
    path: &Path,
    expected_project: Option<&ProjectId>,
    exchange_id: ExchangeId,
    annotation: &Annotation,
) -> Result<Option<StoredAnnotation>, ProjectError> {
    annotation.validate()?;
    let sql = |err| ProjectError::sqlite(path, err);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    if let Some(expected) = expected_project {
        let found: String = tx
            .query_row(
                "SELECT project_id FROM project WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if found != expected.as_str() {
            return Err(ProjectError::ProjectChanged {
                expected: expected.clone(),
            });
        }
    }
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM exchanges WHERE id = ?1)",
            [exchange_id.as_i64()],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if !exists {
        return Err(ProjectError::RecordNotFound {
            kind: "exchange",
            id: exchange_id.as_i64(),
        });
    }
    let stored = if annotation.is_empty() {
        tx.execute(
            "DELETE FROM exchange_annotations WHERE exchange_id = ?1",
            [exchange_id.as_i64()],
        )
        .map_err(sql)?;
        None
    } else {
        let updated_at_ms = now_ms();
        tx.execute(
            "INSERT INTO exchange_annotations (exchange_id, color, note, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(exchange_id) DO UPDATE SET
                 color = excluded.color,
                 note = excluded.note,
                 updated_at_ms = excluded.updated_at_ms",
            params![
                exchange_id.as_i64(),
                annotation.color.map(AnnotationColor::as_str),
                annotation.note,
                updated_at_ms,
            ],
        )
        .map_err(sql)?;
        Some(StoredAnnotation {
            exchange_id,
            annotation: annotation.clone(),
            updated_at_ms,
        })
    };
    tx.commit().map_err(sql)?;
    Ok(stored)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
