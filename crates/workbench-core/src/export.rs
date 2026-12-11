//! Export of explicitly selected, locally stored exchanges to a file
//! (`docs/specs/projects.md`, M4.2).
//!
//! Exporting is a two-step operation so that the file holds exactly what the
//! user reviewed:
//!
//! 1. [`prepare_export`] reads the selected exchanges from one consistent
//!    read snapshot of the project and renders the complete output in memory.
//!    The resulting [`ExportPlan`] carries an [`ExportPreview`] that lists the
//!    emitted exchange IDs, fields, every header it kept or omitted and the
//!    committed byte range of every body, together with the exact output text
//!    and its SHA-256 digest.
//! 2. [`ExportPlan::write_to`] writes those bytes, unchanged, to a user-private
//!    temporary file next to the destination and publishes it with a rename.
//!
//! Live capture can keep committing after step 1: new exchanges, additional
//! body bytes or a newly arrived response never reach a prepared plan. A
//! changed selection or option needs a new plan; [`ExportPlan::matches`]
//! tells a caller whether a plan still describes its current choice.
//!
//! Defaults omit message bodies and sensitive headers. Both need explicit
//! opt-in through [`ExportOptions`]. Sensitive header detection is
//! case-insensitive (see [`is_sensitive_header`]). The CSV format carries
//! metadata only and never contains headers or bodies; header and body
//! opt-ins are ignored for it, and its preview says so.
//!
//! The source project is only read, through a read-only connection; an export
//! never writes to it and refuses a destination that names the project file or
//! one of its sidecars, or any existing workbench project or backup file.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;

use crate::project::{
    BodyCaptureLayer, BodyCompleteness, BodyMeta, COMPANIONS, ExchangeDetail, ExchangeId,
    MessageDirection, MessageRevision, PROJECT_APPLICATION_ID, ProjectError, ProjectId,
    ProjectReader, create_private_new, publish_new, sidecar,
};

/// Identifies the JSON export document type. Independent of product branding.
pub const TRAFFIC_EXPORT_FORMAT_ID: &str = "workbench.traffic-export";

/// Version of the JSON export document layout.
pub const TRAFFIC_EXPORT_FORMAT_VERSION: u32 = 1;

/// Most exchanges one export may contain.
pub const MAX_EXPORT_EXCHANGES: usize = 10_000;

/// Most committed body bytes one export may include. The plan holds the
/// rendered output in memory, and base64 adds a third on top of this.
pub const MAX_EXPORT_BODY_BYTES: u64 = 64 * 1024 * 1024;

/// Bytes read per body range request while preparing a plan.
const BODY_READ_LEN: usize = 1024 * 1024;

/// Header names that always count as sensitive. Compared after
/// [normalization](normalize_header_name): ASCII lowercase with `-`, `_`, `.`
/// and whitespace removed, so `X-Api-Key`, `x_api_key` and `X-API_KEY` match
/// the same entry.
pub const SENSITIVE_HEADER_NAMES: [&str; 12] = [
    "authorization",
    "proxyauthorization",
    "cookie",
    "setcookie",
    "setcookie2",
    "xapikey",
    "apikey",
    "xauthtoken",
    "xcsrftoken",
    "xxsrftoken",
    "xamzsecuritytoken",
    "wwwauthenticate",
];

/// Name fragments that make any header sensitive, compared after
/// [normalization](normalize_header_name).
pub const SENSITIVE_HEADER_FRAGMENTS: [&str; 8] = [
    "auth",
    "token",
    "secret",
    "session",
    "cookie",
    "password",
    "credential",
    "apikey",
];

/// ASCII-lowercases `name` and drops `-`, `_`, `.` and whitespace, the
/// separators that vary between spellings of the same header.
fn normalize_header_name(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '-' | '_' | '.') && !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Whether `name` is a header an export omits unless sensitive headers are
/// explicitly included. After [normalization](normalize_header_name), matches
/// [`SENSITIVE_HEADER_NAMES`] exactly and any name containing one of
/// [`SENSITIVE_HEADER_FRAGMENTS`].
pub fn is_sensitive_header(name: &str) -> bool {
    let normalized = normalize_header_name(name);
    SENSITIVE_HEADER_NAMES.contains(&normalized.as_str())
        || SENSITIVE_HEADER_FRAGMENTS
            .iter()
            .any(|fragment| normalized.contains(fragment))
}

// --- options and selection ------------------------------------------------------

/// Output file format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TrafficExportFormat {
    /// Versioned JSON with headers, explicit value encodings and optional
    /// base64 bodies.
    #[default]
    Json,
    /// One CSV row of metadata per exchange. Never contains headers or bodies.
    MetadataCsv,
}

impl TrafficExportFormat {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::MetadataCsv => "CSV metadata",
        }
    }

    pub const fn file_extension(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::MetadataCsv => "csv",
        }
    }

    /// Whether the format can carry headers and bodies at all.
    pub const fn carries_messages(self) -> bool {
        matches!(self, Self::Json)
    }
}

/// What an export emits. [`Default`] is JSON without bodies or sensitive
/// headers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ExportOptions {
    pub format: TrafficExportFormat,
    /// Emit the committed bytes of request and response bodies (JSON only).
    pub include_bodies: bool,
    /// Emit the values of sensitive headers (JSON only).
    pub include_sensitive_headers: bool,
}

impl ExportOptions {
    /// The options as they apply to the chosen format: CSV never carries
    /// headers or bodies, so both opt-ins are off for it.
    pub const fn effective(self) -> Self {
        if self.format.carries_messages() {
            self
        } else {
            Self {
                format: self.format,
                include_bodies: false,
                include_sensitive_headers: false,
            }
        }
    }
}

/// The exchanges a user explicitly selected for export in one project.
///
/// IDs are deduplicated and kept in ascending ID order, which is insertion
/// order for stored exchanges.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExportSelection {
    project_id: ProjectId,
    ids: Vec<ExchangeId>,
}

impl ExportSelection {
    pub fn new(project_id: ProjectId, ids: impl IntoIterator<Item = ExchangeId>) -> Self {
        let mut ids: Vec<ExchangeId> = ids.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        Self { project_id, ids }
    }

    pub fn project_id(&self) -> &ProjectId {
        &self.project_id
    }

    pub fn ids(&self) -> &[ExchangeId] {
        &self.ids
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn contains(&self, id: ExchangeId) -> bool {
        self.ids.binary_search(&id).is_ok()
    }
}

/// Background-thread request that prepares an [`ExportPlan`], mirroring the
/// browse requests: run it on a fresh [`ProjectReader`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportRequest {
    pub selection: ExportSelection,
    pub options: ExportOptions,
}

impl ExportRequest {
    pub fn run(&self, reader: &ProjectReader) -> Result<ExportPlan, ExportError> {
        prepare_export(reader, &self.selection, self.options)
    }
}

// --- errors ---------------------------------------------------------------------

/// Why an export could not be prepared or written.
#[derive(Debug)]
pub enum ExportError {
    /// Nothing was selected.
    EmptySelection,
    /// The selection belongs to a different project than the reader.
    ProjectMismatch {
        selection: ProjectId,
        reader: ProjectId,
    },
    TooManyExchanges {
        count: usize,
        limit: usize,
    },
    /// A selected exchange is not stored in the project.
    ExchangeNotFound {
        id: ExchangeId,
    },
    /// Included bodies exceed [`MAX_EXPORT_BODY_BYTES`].
    BodiesTooLarge {
        bytes: u64,
        limit: u64,
    },
    /// The stored body did not return its committed range contiguously.
    BodyRangeMismatch {
        exchange_id: ExchangeId,
        direction: MessageDirection,
        expected: u64,
        read: u64,
    },
    /// Reading the project failed.
    Project(ProjectError),
    /// The destination cannot receive the export; nothing was written.
    InvalidDestination {
        path: PathBuf,
        reason: String,
    },
    /// Writing or publishing the file failed. An existing file at the
    /// destination is left as it was and the temporary file is removed.
    Write {
        path: PathBuf,
        reason: String,
    },
}

impl From<ProjectError> for ExportError {
    fn from(err: ProjectError) -> Self {
        match err {
            ProjectError::RecordNotFound {
                kind: "exchange",
                id,
            } => Self::ExchangeNotFound {
                id: ExchangeId::from_raw(id),
            },
            other => Self::Project(other),
        }
    }
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySelection => write!(f, "select at least one exchange to export"),
            Self::ProjectMismatch { selection, reader } => write!(
                f,
                "the selection belongs to project {} but the open project is {}; select exchanges again",
                selection.short(),
                reader.short()
            ),
            Self::TooManyExchanges { count, limit } => write!(
                f,
                "{count} exchanges are selected; an export holds at most {limit}"
            ),
            Self::ExchangeNotFound { id } => {
                write!(f, "selected exchange #{id} is not stored in this project")
            }
            Self::BodiesTooLarge { bytes, limit } => write!(
                f,
                "the selected bodies hold {bytes} committed bytes; an export can include at most {limit}. Export fewer exchanges or omit bodies"
            ),
            Self::BodyRangeMismatch {
                exchange_id,
                direction,
                expected,
                read,
            } => write!(
                f,
                "exchange #{exchange_id} {} body returned {read} of {expected} committed bytes",
                direction.as_str()
            ),
            Self::Project(err) => write!(f, "could not read the project: {err}"),
            Self::InvalidDestination { path, reason } => {
                write!(f, "cannot export to '{}': {reason}", path.display())
            }
            Self::Write { path, reason } => {
                write!(f, "could not write '{}': {reason}", path.display())
            }
        }
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Project(err) => Some(err),
            _ => None,
        }
    }
}

// --- preview --------------------------------------------------------------------

/// What the export does with one stored header field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderDisposition {
    pub exchange_id: ExchangeId,
    pub direction: MessageDirection,
    /// Position of the field in the stored message.
    pub position: usize,
    pub name: String,
    pub sensitive: bool,
    /// Whether the value is written. Omitted fields keep only their name and
    /// position in the output.
    pub value_emitted: bool,
}

/// What the export does with one stored body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyDisposition {
    pub exchange_id: ExchangeId,
    pub direction: MessageDirection,
    pub capture_layer: BodyCaptureLayer,
    /// Committed length in the snapshot the plan was read from.
    pub committed_len: u64,
    pub expected_len: Option<u64>,
    pub completeness: BodyCompleteness,
    pub terminal_reason: Option<String>,
    /// Byte range written as base64, or `None` when the content is omitted.
    /// Always starts at zero and ends at `committed_len` when present.
    pub emitted: Option<Range<u64>>,
}

/// Exactly what a prepared plan writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportPreview {
    pub project_id: ProjectId,
    /// Options as requested.
    pub requested: ExportOptions,
    /// Options as applied to the format (see [`ExportOptions::effective`]).
    pub effective: ExportOptions,
    /// Emitted exchanges in output order.
    pub exchange_ids: Vec<ExchangeId>,
    /// Emitted fields: CSV column names, or JSON field paths.
    pub fields: Vec<String>,
    /// Every stored header of the selected exchanges (JSON only).
    pub headers: Vec<HeaderDisposition>,
    /// Every stored body of the selected exchanges.
    pub bodies: Vec<BodyDisposition>,
    /// When the snapshot was read, in Unix milliseconds.
    pub prepared_at_ms: i64,
    pub byte_len: usize,
    /// Lowercase hex SHA-256 of the output bytes.
    pub sha256: String,
}

impl ExportPreview {
    pub fn omitted_sensitive_headers(&self) -> impl Iterator<Item = &HeaderDisposition> {
        self.headers
            .iter()
            .filter(|h| h.sensitive && !h.value_emitted)
    }

    pub fn included_sensitive_headers(&self) -> impl Iterator<Item = &HeaderDisposition> {
        self.headers
            .iter()
            .filter(|h| h.sensitive && h.value_emitted)
    }

    /// Total committed body bytes written as base64.
    pub fn emitted_body_bytes(&self) -> u64 {
        self.bodies
            .iter()
            .filter_map(|b| b.emitted.as_ref())
            .map(|r| r.end - r.start)
            .sum()
    }

    /// Bodies whose committed bytes are not the complete message content.
    pub fn partial_bodies(&self) -> impl Iterator<Item = &BodyDisposition> {
        self.bodies
            .iter()
            .filter(|b| b.completeness != BodyCompleteness::Complete)
    }
}

// --- plan -----------------------------------------------------------------------

/// Test hook run with the destination just before publication.
#[cfg(any(test, feature = "test-faults"))]
type PublishHook = std::sync::Arc<dyn Fn(&Path) + Send + Sync>;

/// A fully rendered export ready to write. Immutable once prepared.
#[derive(Clone)]
pub struct ExportPlan {
    selection: ExportSelection,
    preview: ExportPreview,
    text: String,
    protected: Vec<PathBuf>,
    #[cfg(any(test, feature = "test-faults"))]
    fail_write_after: Option<usize>,
    #[cfg(any(test, feature = "test-faults"))]
    before_publish: Option<PublishHook>,
}

impl fmt::Debug for ExportPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportPlan")
            .field("selection", &self.selection)
            .field("byte_len", &self.preview.byte_len)
            .field("sha256", &self.preview.sha256)
            .finish_non_exhaustive()
    }
}

/// Result of a completed write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportReceipt {
    pub path: PathBuf,
    pub format: TrafficExportFormat,
    pub exchange_count: usize,
    pub byte_len: usize,
    pub sha256: String,
}

impl ExportPlan {
    pub fn selection(&self) -> &ExportSelection {
        &self.selection
    }

    pub fn preview(&self) -> &ExportPreview {
        &self.preview
    }

    /// The exact output; JSON and CSV are always valid UTF-8.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn bytes(&self) -> &[u8] {
        self.text.as_bytes()
    }

    /// Whether this plan was prepared for `selection` with `options`. A
    /// caller must prepare a new plan when this is false.
    pub fn matches(&self, selection: &ExportSelection, options: ExportOptions) -> bool {
        &self.selection == selection && self.preview.requested == options
    }

    /// A suggested file name such as `exchanges-3.json`.
    pub fn suggested_file_name(&self) -> String {
        format!(
            "exchanges-{}.{}",
            self.selection.len(),
            self.preview.effective.format.file_extension()
        )
    }

    /// Makes the next [`write_to`](Self::write_to) fail after writing `bytes`
    /// bytes of the temporary file, for write-failure tests.
    #[cfg(any(test, feature = "test-faults"))]
    pub fn fail_write_after_for_test(&mut self, bytes: usize) {
        self.fail_write_after = Some(bytes);
    }

    /// Runs `hook` with the destination after the temporary file is written
    /// and before it is published, so a test can order a competing writer
    /// deterministically.
    #[cfg(any(test, feature = "test-faults"))]
    pub fn before_publish_for_test(&mut self, hook: impl Fn(&Path) + Send + Sync + 'static) {
        self.before_publish = Some(std::sync::Arc::new(hook));
    }

    /// Writes the planned bytes to `path` through a user-private temporary
    /// file in the same directory, then publishes it.
    ///
    /// A destination that did not exist when checked is published with a
    /// no-replace rename, so a file created there in the meantime (a project,
    /// a backup, anything) keeps the name and the export fails. An existing
    /// ordinary file the user chose to replace is checked again immediately
    /// before the replacing rename. On failure the temporary file is removed.
    pub fn write_to(&self, path: impl AsRef<Path>) -> Result<ExportReceipt, ExportError> {
        let path = path.as_ref();
        let (target, existing) = self.check_destination(path)?;
        let parent = target.parent().unwrap_or(Path::new("."));
        let tmp = unique_temp_path(parent, &target);
        let failure = |reason: String| ExportError::Write {
            path: path.to_path_buf(),
            reason,
        };

        let written = (|| -> io::Result<()> {
            let mut file = create_private_new(&tmp)?;
            #[cfg(any(test, feature = "test-faults"))]
            if let Some(limit) = self.fail_write_after {
                let limit = limit.min(self.text.len());
                file.write_all(&self.text.as_bytes()[..limit])?;
                return Err(io::Error::other("injected export write failure"));
            }
            file.write_all(self.text.as_bytes())?;
            file.sync_all()
        })();
        if let Err(err) = written {
            let _ = fs::remove_file(&tmp);
            return Err(failure(format!("could not write the export file: {err}")));
        }
        #[cfg(any(test, feature = "test-faults"))]
        if let Some(hook) = &self.before_publish {
            hook(&target);
        }

        let published = match existing {
            Destination::Absent => match publish_no_replace(&tmp, &target) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(failure(
                    "another file was created at this name while the export was being written; \
                     it was left unchanged. Export again to choose a destination"
                        .into(),
                )),
                Err(err) => Err(failure(format!("could not publish the export file: {err}"))),
            },
            Destination::Existing => self.check_not_project(&target, path).and_then(|()| {
                fs::rename(&tmp, &target)
                    .map_err(|err| failure(format!("could not publish the export file: {err}")))
            }),
        };
        if let Err(err) = published {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(ExportReceipt {
            path: path.to_path_buf(),
            format: self.preview.effective.format,
            exchange_count: self.preview.exchange_ids.len(),
            byte_len: self.text.len(),
            sha256: self.preview.sha256.clone(),
        })
    }

    /// Resolves `path` and refuses directories, missing parents, project
    /// companion names, the open project's files and any other project.
    fn check_destination(&self, path: &Path) -> Result<(PathBuf, Destination), ExportError> {
        let invalid = |reason: String| ExportError::InvalidDestination {
            path: path.to_path_buf(),
            reason,
        };
        let Some(name) = path.file_name() else {
            return Err(invalid("choose a file name".into()));
        };
        if is_companion_name(name) {
            return Err(invalid(COMPANION_NAME.into()));
        }
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let parent = fs::canonicalize(parent)
            .map_err(|err| invalid(format!("the folder is not available: {err}")))?;
        if !parent.is_dir() {
            return Err(invalid("the parent is not a folder".into()));
        }
        let target = parent.join(name);
        if target.is_dir() {
            return Err(invalid("a folder already has this name".into()));
        }
        self.check_not_project(&target, path)?;
        let existing = match fs::symlink_metadata(&target) {
            Ok(_) => Destination::Existing,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Destination::Absent,
            Err(err) => return Err(invalid(format!("could not inspect the file: {err}"))),
        };
        Ok((target, existing))
    }

    /// Refuses `target` when it, or the file a link resolves to, is the open
    /// project's database or companion, has a companion-file name, carries a
    /// project header, or has project companion files beside it: a project
    /// whose committed data may still be only in its WAL, or one being
    /// created or held open by another writer.
    fn check_not_project(&self, target: &Path, display: &Path) -> Result<(), ExportError> {
        let invalid = |reason: &str| ExportError::InvalidDestination {
            path: display.to_path_buf(),
            reason: reason.to_string(),
        };
        let resolved = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        if self
            .protected
            .iter()
            .any(|p| same_path(p, &resolved) || same_path(p, target))
        {
            return Err(invalid(
                "this is the project's own file; choose a different name",
            ));
        }
        if resolved.file_name().is_some_and(is_companion_name) {
            return Err(invalid(COMPANION_NAME));
        }
        if is_project_database(&resolved) {
            return Err(invalid(
                "this file is a workbench project or backup; choose a different name",
            ));
        }
        for candidate in [target, resolved.as_path()] {
            if COMPANIONS
                .iter()
                .any(|suffix| fs::symlink_metadata(sidecar(candidate, suffix)).is_ok())
            {
                return Err(invalid(
                    "workbench project files are next to this name; choose a different name",
                ));
            }
        }
        Ok(())
    }
}

const COMPANION_NAME: &str = "this name is a project companion file (-wal, -shm, -journal or .lock); choose a different name";

/// Whether the destination existed when it was checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Destination {
    Absent,
    Existing,
}

/// Whether a file name ends with a project companion suffix, ignoring ASCII
/// case: the rule backup and restore apply to their destinations.
fn is_companion_name(name: &std::ffi::OsStr) -> bool {
    let name = name.as_encoded_bytes();
    COMPANIONS.iter().any(|suffix| {
        name.len() >= suffix.len()
            && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
    })
}

/// Moves `source` to `destination` only if nothing exists there: the
/// platform no-replace rename backup and restore publish with, or a hard link
/// (which also fails on an existing destination) where that is unavailable.
fn publish_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    match publish_new(source, destination) {
        Err(err) if err.kind() == io::ErrorKind::Unsupported => {
            fs::hard_link(source, destination)?;
            let _ = fs::remove_file(source);
            Ok(())
        }
        other => other,
    }
}

/// Whether `path` is an existing SQLite database stamped with the workbench
/// project application ID: another project or a backup, which an export must
/// never overwrite. Unreadable or short files are not projects.
fn is_project_database(path: &Path) -> bool {
    const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
    const APPLICATION_ID_OFFSET: usize = 68;
    let mut header = [0u8; APPLICATION_ID_OFFSET + 4];
    let read = fs::File::open(path).and_then(|mut file| {
        use std::io::Read as _;
        file.read_exact(&mut header)
    });
    read.is_ok()
        && header.starts_with(SQLITE_MAGIC)
        && u32::from_be_bytes([
            header[APPLICATION_ID_OFFSET],
            header[APPLICATION_ID_OFFSET + 1],
            header[APPLICATION_ID_OFFSET + 2],
            header[APPLICATION_ID_OFFSET + 3],
        ]) == PROJECT_APPLICATION_ID
}

fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    } else {
        a == b
    }
}

fn unique_temp_path(parent: &Path, target: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let stem = target.file_name().unwrap_or_default().to_string_lossy();
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{stem}.export-{}-{seq}.tmp", std::process::id()))
}

fn protected_paths(db: &Path) -> Vec<PathBuf> {
    let db = fs::canonicalize(db).unwrap_or_else(|_| db.to_path_buf());
    let mut paths = vec![db.clone()];
    for suffix in COMPANIONS {
        paths.push(sidecar(&db, suffix));
    }
    paths
}

// --- preparation ----------------------------------------------------------------

/// A selected exchange as read from the snapshot, with body bytes when they
/// are included.
struct Snapshot {
    detail: ExchangeDetail,
    request_body: Option<Vec<u8>>,
    response_body: Option<Vec<u8>>,
}

/// Reads the selected exchanges from one consistent snapshot of `reader`'s
/// project and renders the export described by `options`.
pub fn prepare_export(
    reader: &ProjectReader,
    selection: &ExportSelection,
    options: ExportOptions,
) -> Result<ExportPlan, ExportError> {
    if selection.is_empty() {
        return Err(ExportError::EmptySelection);
    }
    let project_id = reader.info().id.clone();
    if selection.project_id() != &project_id {
        return Err(ExportError::ProjectMismatch {
            selection: selection.project_id().clone(),
            reader: project_id,
        });
    }
    if selection.len() > MAX_EXPORT_EXCHANGES {
        return Err(ExportError::TooManyExchanges {
            count: selection.len(),
            limit: MAX_EXPORT_EXCHANGES,
        });
    }
    let effective = options.effective();
    let prepared_at_ms = now_ms();

    let records = reader.read_consistent(|reader| -> Result<Vec<Snapshot>, ExportError> {
        let mut details = Vec::with_capacity(selection.len());
        for &id in selection.ids() {
            details.push(reader.read_exchange(id)?);
        }
        if effective.include_bodies {
            let total: u64 = details
                .iter()
                .flat_map(|d| [Some(&d.request), d.response.as_ref()])
                .flatten()
                .filter_map(|r| r.body.as_ref())
                .map(|b| b.committed_len)
                .sum();
            if total > MAX_EXPORT_BODY_BYTES {
                return Err(ExportError::BodiesTooLarge {
                    bytes: total,
                    limit: MAX_EXPORT_BODY_BYTES,
                });
            }
        }
        details
            .into_iter()
            .map(|detail| {
                let (request_body, response_body) = if effective.include_bodies {
                    (
                        read_body(reader, &detail.request)?,
                        match &detail.response {
                            Some(r) => read_body(reader, r)?,
                            None => None,
                        },
                    )
                } else {
                    (None, None)
                };
                Ok(Snapshot {
                    detail,
                    request_body,
                    response_body,
                })
            })
            .collect()
    })?;

    let mut headers = Vec::new();
    let mut bodies = Vec::new();
    for record in &records {
        for (revision, body) in record_messages(record) {
            for (position, field) in revision.headers.iter().enumerate() {
                let sensitive = is_sensitive_header(&field.name);
                headers.push(HeaderDisposition {
                    exchange_id: revision.exchange_id,
                    direction: revision.direction,
                    position,
                    name: field.name.clone(),
                    sensitive,
                    value_emitted: effective.format.carries_messages()
                        && (!sensitive || effective.include_sensitive_headers),
                });
            }
            if let Some(meta) = &revision.body {
                bodies.push(BodyDisposition {
                    exchange_id: revision.exchange_id,
                    direction: revision.direction,
                    capture_layer: meta.capture_layer,
                    committed_len: meta.committed_len,
                    expected_len: meta.expected_len,
                    completeness: meta.completeness,
                    terminal_reason: meta.terminal_reason.clone(),
                    emitted: body.map(|bytes| 0..bytes.len() as u64),
                });
            }
        }
    }
    if !effective.format.carries_messages() {
        headers.clear();
    }

    let (text, fields) = match effective.format {
        TrafficExportFormat::Json => (
            render_json(&project_id, effective, prepared_at_ms, &records),
            json_fields(effective),
        ),
        TrafficExportFormat::MetadataCsv => (
            render_csv(&records),
            CSV_COLUMNS.iter().map(|c| (*c).to_string()).collect(),
        ),
    };
    let sha256 = sha256_hex(text.as_bytes());

    Ok(ExportPlan {
        selection: selection.clone(),
        preview: ExportPreview {
            project_id,
            requested: options,
            effective,
            exchange_ids: records.iter().map(|r| r.detail.summary.id).collect(),
            fields,
            headers,
            bodies,
            prepared_at_ms,
            byte_len: text.len(),
            sha256,
        },
        text,
        protected: protected_paths(&reader.info().path),
        #[cfg(any(test, feature = "test-faults"))]
        fail_write_after: None,
        #[cfg(any(test, feature = "test-faults"))]
        before_publish: None,
    })
}

fn record_messages(record: &Snapshot) -> Vec<(&MessageRevision, Option<&Vec<u8>>)> {
    let mut out = vec![(&record.detail.request, record.request_body.as_ref())];
    if let Some(response) = &record.detail.response {
        out.push((response, record.response_body.as_ref()));
    }
    out
}

/// Reads `[0, committed_len)` of a revision's body within the caller's
/// snapshot.
fn read_body(
    reader: &ProjectReader,
    revision: &MessageRevision,
) -> Result<Option<Vec<u8>>, ExportError> {
    let Some(meta) = &revision.body else {
        return Ok(None);
    };
    let mut bytes = Vec::with_capacity(usize::try_from(meta.committed_len).unwrap_or(0));
    while (bytes.len() as u64) < meta.committed_len {
        let offset = bytes.len() as u64;
        let want = usize::try_from(meta.committed_len - offset)
            .unwrap_or(usize::MAX)
            .min(BODY_READ_LEN);
        let range = reader.read_body_range(meta.id, offset, want)?;
        if range.bytes.is_empty() {
            break;
        }
        bytes.extend_from_slice(&range.bytes);
    }
    if bytes.len() as u64 != meta.committed_len {
        return Err(ExportError::BodyRangeMismatch {
            exchange_id: revision.exchange_id,
            direction: revision.direction,
            expected: meta.committed_len,
            read: bytes.len() as u64,
        });
    }
    Ok(Some(bytes))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

// --- JSON -----------------------------------------------------------------------

/// Minimal JSON value with deterministic key order.
enum Json {
    Null,
    Bool(bool),
    Int(i128),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(&'static str, Json)>),
}

impl Json {
    fn str(s: impl Into<String>) -> Self {
        Self::Str(s.into())
    }

    fn opt_str(s: Option<&str>) -> Self {
        s.map_or(Self::Null, Self::str)
    }

    fn opt_int(n: Option<impl Into<i128>>) -> Self {
        n.map_or(Self::Null, |n| Self::Int(n.into()))
    }

    fn write(&self, out: &mut String, indent: usize) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Int(n) => out.push_str(&n.to_string()),
            Self::Str(s) => write_json_string(out, s),
            Self::Arr(items) if items.is_empty() => out.push_str("[]"),
            Self::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, indent + 1);
                    item.write(out, indent + 1);
                }
                newline(out, indent);
                out.push(']');
            }
            Self::Obj(fields) if fields.is_empty() => out.push_str("{}"),
            Self::Obj(fields) => {
                out.push('{');
                for (i, (key, value)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, indent + 1);
                    write_json_string(out, key);
                    out.push_str(": ");
                    value.write(out, indent + 1);
                }
                newline(out, indent);
                out.push('}');
            }
        }
    }
}

fn newline(out: &mut String, indent: usize) {
    out.push('\n');
    for _ in 0..indent {
        out.push_str("  ");
    }
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // Control characters plus the line and paragraph separators that
            // some JavaScript parsers reject inside strings.
            c if (c as u32) < 0x20 || c == '\u{7f}' || c == '\u{2028}' || c == '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A byte string with an explicit encoding: UTF-8 text when the bytes are
/// valid UTF-8, base64 otherwise.
fn encoded_bytes(bytes: &[u8]) -> Json {
    match std::str::from_utf8(bytes) {
        Ok(text) => Json::Obj(vec![
            ("encoding", Json::str("utf8")),
            ("text", Json::str(text)),
        ]),
        Err(_) => Json::Obj(vec![
            ("encoding", Json::str("base64")),
            (
                "data",
                Json::Str(base64::engine::general_purpose::STANDARD.encode(bytes)),
            ),
        ]),
    }
}

fn json_body(meta: &BodyMeta, bytes: Option<&Vec<u8>>, options: ExportOptions) -> Json {
    let content = match bytes {
        Some(bytes) => Json::Obj(vec![
            ("encoding", Json::str("base64")),
            (
                "range",
                Json::Obj(vec![
                    ("start", Json::Int(0)),
                    ("end", Json::Int(bytes.len() as i128)),
                ]),
            ),
            (
                "data",
                Json::Str(base64::engine::general_purpose::STANDARD.encode(bytes)),
            ),
        ]),
        None => Json::Obj(vec![(
            "omitted",
            Json::str(if options.include_bodies {
                "unavailable"
            } else {
                "bodies_not_selected"
            }),
        )]),
    };
    Json::Obj(vec![
        ("capture_layer", Json::str(meta.capture_layer.as_str())),
        (
            "committed_range",
            Json::Obj(vec![
                ("start", Json::Int(0)),
                ("end", Json::Int(meta.committed_len.into())),
            ]),
        ),
        ("expected_len", Json::opt_int(meta.expected_len)),
        ("completeness", Json::str(meta.completeness.as_str())),
        (
            "terminal_reason",
            Json::opt_str(meta.terminal_reason.as_deref()),
        ),
        ("content", content),
    ])
}

fn json_message(
    revision: &MessageRevision,
    body: Option<&Vec<u8>>,
    options: ExportOptions,
) -> Json {
    let mut headers = Vec::new();
    for (position, field) in revision.headers.iter().enumerate() {
        let sensitive = is_sensitive_header(&field.name);
        let mut fields = vec![
            ("position", Json::Int(position as i128)),
            ("name", Json::str(field.name.clone())),
            ("sensitive", Json::Bool(sensitive)),
        ];
        if sensitive && !options.include_sensitive_headers {
            fields.push(("value", Json::Null));
            fields.push(("omitted", Json::str("sensitive_header")));
        } else {
            fields.push(("value", encoded_bytes(&field.value)));
        }
        headers.push(Json::Obj(fields));
    }
    Json::Obj(vec![
        ("revision_id", Json::Int(revision.id.as_i64().into())),
        (
            "protocol_version",
            Json::str(revision.protocol_version.clone()),
        ),
        ("status_code", Json::opt_int(revision.status_code)),
        (
            "reason_phrase",
            Json::opt_str(revision.reason_phrase.as_deref()),
        ),
        ("fidelity", Json::str(revision.fidelity.as_str())),
        ("state", Json::str(revision.state.as_str())),
        (
            "error_category",
            Json::opt_str(revision.error_category.map(|c| c.as_str())),
        ),
        (
            "terminal_reason",
            Json::opt_str(revision.terminal_reason.as_deref()),
        ),
        ("recorded_at_ms", Json::Int(revision.recorded_at_ms.into())),
        ("headers", Json::Arr(headers)),
        (
            "body",
            revision
                .body
                .as_ref()
                .map_or(Json::Null, |meta| json_body(meta, body, options)),
        ),
    ])
}

fn render_json(
    project_id: &ProjectId,
    options: ExportOptions,
    prepared_at_ms: i64,
    records: &[Snapshot],
) -> String {
    let exchanges = records
        .iter()
        .map(|record| {
            let s = &record.detail.summary;
            Json::Obj(vec![
                ("id", Json::Int(s.id.as_i64().into())),
                ("seq", Json::Int(s.seq.into())),
                ("method", Json::str(s.method.clone())),
                ("authority", Json::str(s.authority.clone())),
                ("path", Json::str(s.path.clone())),
                ("status_code", Json::opt_int(s.status_code)),
                ("state", Json::str(s.state.as_str())),
                ("started_at_ms", Json::Int(s.started_at_ms.into())),
                ("ended_at_ms", Json::opt_int(s.ended_at_ms)),
                ("duration_ms", Json::opt_int(s.duration_ms)),
                (
                    "error_category",
                    Json::opt_str(s.error_category.map(|c| c.as_str())),
                ),
                (
                    "terminal_reason",
                    Json::opt_str(s.terminal_reason.as_deref()),
                ),
                (
                    "request",
                    json_message(
                        &record.detail.request,
                        record.request_body.as_ref(),
                        options,
                    ),
                ),
                (
                    "response",
                    record.detail.response.as_ref().map_or(Json::Null, |r| {
                        json_message(r, record.response_body.as_ref(), options)
                    }),
                ),
            ])
        })
        .collect();
    let doc = Json::Obj(vec![
        ("format", Json::str(TRAFFIC_EXPORT_FORMAT_ID)),
        (
            "format_version",
            Json::Int(TRAFFIC_EXPORT_FORMAT_VERSION.into()),
        ),
        ("project_id", Json::str(project_id.as_str())),
        ("prepared_at_ms", Json::Int(prepared_at_ms.into())),
        (
            "options",
            Json::Obj(vec![
                ("include_bodies", Json::Bool(options.include_bodies)),
                (
                    "include_sensitive_headers",
                    Json::Bool(options.include_sensitive_headers),
                ),
            ]),
        ),
        ("exchange_count", Json::Int(records.len() as i128)),
        ("exchanges", Json::Arr(exchanges)),
    ]);
    let mut out = String::new();
    doc.write(&mut out, 0);
    out.push('\n');
    out
}

fn json_fields(options: ExportOptions) -> Vec<String> {
    let mut fields: Vec<String> = [
        "format",
        "format_version",
        "project_id",
        "prepared_at_ms",
        "options",
        "exchange_count",
        "exchanges[].id",
        "exchanges[].seq",
        "exchanges[].method",
        "exchanges[].authority",
        "exchanges[].path",
        "exchanges[].status_code",
        "exchanges[].state",
        "exchanges[].started_at_ms",
        "exchanges[].ended_at_ms",
        "exchanges[].duration_ms",
        "exchanges[].error_category",
        "exchanges[].terminal_reason",
    ]
    .iter()
    .map(|f| (*f).to_string())
    .collect();
    for message in ["request", "response"] {
        for field in [
            "revision_id",
            "protocol_version",
            "status_code",
            "reason_phrase",
            "fidelity",
            "state",
            "error_category",
            "terminal_reason",
            "recorded_at_ms",
        ] {
            fields.push(format!("exchanges[].{message}.{field}"));
        }
        fields.push(format!(
            "exchanges[].{message}.headers[] (names and positions; {} values)",
            if options.include_sensitive_headers {
                "all"
            } else {
                "sensitive values omitted, other"
            }
        ));
        fields.push(format!(
            "exchanges[].{message}.body (capture layer, committed range, expected length, completeness)"
        ));
        fields.push(format!(
            "exchanges[].{message}.body.content ({})",
            if options.include_bodies {
                "base64 of the committed range"
            } else {
                "omitted"
            }
        ));
    }
    fields
}

// --- CSV ------------------------------------------------------------------------

/// Columns of the metadata CSV, in order.
pub const CSV_COLUMNS: [&str; 19] = [
    "exchange_id",
    "seq",
    "method",
    "authority",
    "path",
    "status_code",
    "state",
    "started_at_ms",
    "ended_at_ms",
    "duration_ms",
    "error_category",
    "terminal_reason",
    "has_response",
    "request_body_committed_len",
    "request_body_expected_len",
    "request_body_completeness",
    "response_body_committed_len",
    "response_body_expected_len",
    "response_body_completeness",
];

/// Quotes a captured text value for CSV. A value a spreadsheet could
/// evaluate as a formula (leading `=`, `+`, `-`, `@`, tab, carriage return,
/// line feed or their full-width forms) gets a leading apostrophe, and every
/// text value is wrapped in double quotes with inner quotes doubled.
pub fn csv_text_field(value: &str) -> String {
    let risky = value.chars().next().is_some_and(|c| {
        matches!(
            c,
            '=' | '+'
                | '-'
                | '@'
                | '\t'
                | '\r'
                | '\n'
                | '\u{ff1d}'
                | '\u{ff0b}'
                | '\u{ff0d}'
                | '\u{ff20}'
        )
    });
    let mut out = String::with_capacity(value.len() + 3);
    out.push('"');
    if risky {
        out.push('\'');
    }
    for c in value.chars() {
        if c == '"' {
            out.push('"');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn csv_opt_num(n: Option<impl ToString>) -> String {
    n.map(|n| n.to_string()).unwrap_or_default()
}

fn render_csv(records: &[Snapshot]) -> String {
    let mut out = String::new();
    out.push_str(&CSV_COLUMNS.join(","));
    out.push_str("\r\n");
    for record in records {
        let s = &record.detail.summary;
        let body = |r: Option<&MessageRevision>| {
            let meta = r.and_then(|r| r.body.as_ref());
            (
                csv_opt_num(meta.map(|m| m.committed_len)),
                csv_opt_num(meta.and_then(|m| m.expected_len)),
                meta.map(|m| csv_text_field(m.completeness.as_str()))
                    .unwrap_or_default(),
            )
        };
        let (req_len, req_expected, req_complete) = body(Some(&record.detail.request));
        let (resp_len, resp_expected, resp_complete) = body(record.detail.response.as_ref());
        let row = [
            s.id.to_string(),
            s.seq.to_string(),
            csv_text_field(&s.method),
            csv_text_field(&s.authority),
            csv_text_field(&s.path),
            csv_opt_num(s.status_code),
            csv_text_field(s.state.as_str()),
            s.started_at_ms.to_string(),
            csv_opt_num(s.ended_at_ms),
            csv_opt_num(s.duration_ms),
            s.error_category
                .map(|c| csv_text_field(c.as_str()))
                .unwrap_or_default(),
            s.terminal_reason
                .as_deref()
                .map(csv_text_field)
                .unwrap_or_default(),
            csv_text_field(if record.detail.response.is_some() {
                "true"
            } else {
                "false"
            }),
            req_len,
            req_expected,
            req_complete,
            resp_len,
            resp_expected,
            resp_complete,
        ];
        out.push_str(&row.join(","));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;
