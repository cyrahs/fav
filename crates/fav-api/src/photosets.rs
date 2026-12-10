//! The 写真 photo-set library behind the front end's home page.
//!
//! Not part of Python's API (D199, D200). nas-gitops `apps/photosets` (`photoset-derive`)
//! turns each photo set on 115 (`/115/collection/photosets/<brand>/<set>/`) into
//! browse-sized derivatives on their own volume, `<root>/<brand>/<set>/`: `t/<file>.avif`
//! (640 px wide), `p/<file>.avif` (2048 px long edge) and `v/<file>.mp4` (a short preview of
//! a video). fav mounts that volume at [`DEFAULT_ROOT`] (`PHOTOSETS_ROOT` overrides it).
//!
//! The metadata lives only in the `photoset` table. photoset-derive hands each set's
//! document (schema `photoset/1`: rel, title, brand, issue, date, models, source, and per
//! file its size, dimensions, SHA-1, dHash and `ThumbHash`) over as a file in
//! `<root>/_inbox/`; the scanner ([`Photosets::spawn_scanner`], every [`SCAN_INTERVAL`])
//! upserts it and deletes the file, so no JSON stays behind (a document it cannot read is
//! renamed `*.failed`). The same scan drops the rows whose set directory is gone.
//!
//! - `GET /api/v2/photosets/library`, `GET /api/v2/photosets`, `GET /api/v2/photosets/{id}`
//!   and `POST /api/v2/photosets/rescan` (API token) answer the front end from the table.
//! - The files themselves are not the API's job: in the cluster the `HTTPRoute` sends
//!   [`FILES_PREFIX`] to an nginx next to the volume and [`ORIGINALS_PREFIX`] to one that
//!   reads the originals from `CloudDrive`. When fav sees a [`FILES_PREFIX`] request anyway (a
//!   development build, the page smoke test), it serves the derivative itself
//!   ([`answer_file`]); originals it cannot reach.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use chrono::{DateTime, Utc};
use fav_db::Db;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, Row as _};

use crate::ApiState;
use crate::error::ApiError;
use crate::router::Request;

/// Where the deployment mounts the derivatives volume.
pub const DEFAULT_ROOT: &str = "/app/photosets";
/// The environment variable that moves [`DEFAULT_ROOT`]; empty turns the library off.
pub const ROOT_VARIABLE: &str = "PHOTOSETS_ROOT";
/// URL prefix of the derivatives: `<prefix>/<brand>/<set>/{t,p,v}/<file>`.
pub const FILES_PREFIX: &str = "/photosets/d";
/// URL prefix of the originals on 115: `<prefix>/<brand>/<set>/<file>`.
pub const ORIGINALS_PREFIX: &str = "/photosets/o";
/// Where photoset-derive leaves the sets' metadata documents for the scanner.
pub const INBOX_DIR: &str = "_inbox";
/// How often the scanner takes in the inbox and walks the volume.
pub const SCAN_INTERVAL: Duration = Duration::from_mins(1);
/// The largest page `GET /api/v2/photosets` returns.
const MAX_LIMIT: i64 = 500;
const DEFAULT_LIMIT: i64 = 120;
/// The derivative directories a file URL may name.
const DERIVED_DIRS: [&str; 3] = ["t", "p", "v"];

fn log() -> fav_core::logging::Logger {
    fav_core::logging::get("photosets")
}

/// The library: where the derivatives are, and the scanner's state.
#[derive(Clone)]
pub struct Photosets {
    inner: Arc<Inner>,
}

struct Inner {
    root: Option<PathBuf>,
    /// Whether `root` was a directory when last looked at (at start and at every scan), so
    /// requests do not stat it.
    mounted: std::sync::atomic::AtomicBool,
    db: Db,
    /// Held for the length of a scan, so two never overlap.
    scan_lock: tokio::sync::Mutex<()>,
    status: Mutex<ScanStatus>,
}

impl std::fmt::Debug for Photosets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Photosets").field("root", &self.inner.root).finish_non_exhaustive()
    }
}

/// What the last scan did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    /// Indexed sets whose directory is on the volume.
    pub sets: usize,
    /// Metadata documents taken in from the inbox.
    pub imported: usize,
    /// Rows dropped because their directory is gone.
    pub removed: usize,
    /// Inbox documents that could not be read (renamed `*.failed`).
    pub failed: usize,
    /// Why the scan stopped early, if it did.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ScanStatus {
    running: bool,
    finished_at: Option<DateTime<Utc>>,
    millis: u128,
    last: Option<ScanReport>,
}

impl Photosets {
    /// A library over `root`; `None` turns it off (every list is empty).
    pub fn new(root: Option<PathBuf>, db: Db) -> Self {
        Self {
            inner: Arc::new(Inner {
                mounted: std::sync::atomic::AtomicBool::new(root.as_deref().is_some_and(Path::is_dir)),
                root,
                db,
                scan_lock: tokio::sync::Mutex::new(()),
                status: Mutex::new(ScanStatus::default()),
            }),
        }
    }

    /// [`ROOT_VARIABLE`], else [`DEFAULT_ROOT`].
    pub fn from_env(db: Db) -> Self {
        let root = match std::env::var(ROOT_VARIABLE) {
            Ok(value) if value.trim().is_empty() => None,
            Ok(value) => Some(PathBuf::from(value.trim())),
            Err(_) => Some(PathBuf::from(DEFAULT_ROOT)),
        };
        Self::new(root, db)
    }

    /// The root, when it is configured and was a directory when last looked at.
    fn root(&self) -> Option<&Path> {
        self.inner
            .root
            .as_deref()
            .filter(|_| self.inner.mounted.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Scan now and then every [`SCAN_INTERVAL`], for the life of the process. Does nothing
    /// when the library is off.
    pub fn spawn_scanner(&self) {
        let Some(root) = self.inner.root.clone() else {
            return;
        };
        let library = self.clone();
        tokio::spawn(async move {
            let mut announced = false;
            loop {
                if tokio::fs::metadata(&root).await.is_ok_and(|metadata| metadata.is_dir()) {
                    if !announced {
                        log().info(format!("Indexing photo sets under {}", root.display()));
                        announced = true;
                    }
                    library.scan().await;
                }
                tokio::time::sleep(SCAN_INTERVAL).await;
            }
        });
    }

    /// Start a scan in the background unless one is running; whether it started.
    fn start_scan(&self) -> bool {
        // A scan that starts between this check and the spawned one only makes this one wait.
        if self.inner.root.is_none() || self.inner.scan_lock.try_lock().is_err() {
            return false;
        }
        let library = self.clone();
        tokio::spawn(async move {
            library.scan().await;
        });
        true
    }

    /// Bring the table in step with the volume once.
    pub async fn scan(&self) -> ScanReport {
        let _guard = self.inner.scan_lock.lock().await;
        let Some(root) = self.inner.root.clone() else {
            return ScanReport::default();
        };
        let mounted = tokio::fs::metadata(&root).await.is_ok_and(|metadata| metadata.is_dir());
        self.inner.mounted.store(mounted, std::sync::atomic::Ordering::Relaxed);
        if !mounted {
            return ScanReport::default();
        }
        self.set_status(|status| status.running = true);
        let started = Instant::now();
        let report = match scan_once(&self.inner.db, root).await {
            Ok(report) => report,
            Err(error) => ScanReport {
                error: Some(error),
                ..ScanReport::default()
            },
        };
        if let Some(error) = &report.error {
            log().warning(format!("Photo set scan stopped: {error}"));
        } else if report.imported + report.removed + report.failed > 0 {
            log().info(format!(
                "Photo sets: {} indexed, {} imported, {} removed, {} unreadable",
                report.sets, report.imported, report.removed, report.failed
            ));
        }
        self.set_status(|status| {
            status.running = false;
            status.finished_at = Some(Utc::now());
            status.millis = started.elapsed().as_millis();
            status.last = Some(report.clone());
        });
        report
    }

    fn set_status(&self, change: impl FnOnce(&mut ScanStatus)) {
        let mut status = self.inner.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        change(&mut status);
    }

    fn status(&self) -> ScanStatus {
        self.inner.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

// ---------- the scan ----------

fn visible(name: &str) -> bool {
    !name.starts_with('.') && name != "lost+found"
}

/// A set directory or brand name: not hidden, not [`INBOX_DIR`] or another `_` name.
fn set_name(name: &str) -> bool {
    visible(name) && !name.starts_with('_')
}

/// The metadata files waiting in `<root>/_inbox`, oldest first (their names start with the
/// time they were written).
fn inbox(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root.join(INBOX_DIR)) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| visible(name) && Path::new(name).extension().is_some_and(|ext| ext == "json"))
        })
        .map(|entry| entry.path())
        .collect();
    files.sort();
    files
}

/// What the walk saw: every set directory, and the brands it could not list for sure, whose
/// rows must not be dropped: a dropped row comes back with a new id, which breaks links.
#[derive(Debug, Default)]
struct Walk {
    sets: HashSet<String>,
    unreadable_brands: HashSet<String>,
}

/// List `<root>/<brand>/<set>/`. Only a failure to list the root itself is an error.
fn walk(root: &Path) -> Result<Walk, String> {
    let mut walk = Walk::default();
    let brands = std::fs::read_dir(root).map_err(|error| format!("cannot list {}: {error}", root.display()))?;
    for brand in brands.flatten() {
        let Ok(brand_name) = brand.file_name().into_string() else {
            continue;
        };
        if !set_name(&brand_name) || !brand.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(sets) = std::fs::read_dir(brand.path()) else {
            walk.unreadable_brands.insert(brand_name);
            continue;
        };
        for set in sets {
            let Ok(set) = set else {
                // The listing broke off: what it did not reach is not known to be gone.
                walk.unreadable_brands.insert(brand_name.clone());
                break;
            };
            if let Ok(name) = set.file_name().into_string()
                && set_name(&name)
            {
                walk.sets.insert(format!("{brand_name}/{name}"));
            }
        }
    }
    Ok(walk)
}

async fn scan_once(db: &Db, root: PathBuf) -> Result<ScanReport, String> {
    let mut report = ScanReport::default();

    // 1. Take in what photoset-derive left in the inbox, oldest first, a batch at a time.
    let inbox_root = root.clone();
    let waiting = tokio::task::spawn_blocking(move || inbox(&inbox_root))
        .await
        .map_err(|error| error.to_string())?;
    for batch in waiting.chunks(100) {
        let batch = batch.to_vec();
        let parsed = tokio::task::spawn_blocking(move || {
            batch
                .into_iter()
                .map(|path| {
                    let record = std::fs::read(&path)
                        .map_err(|error| error.to_string())
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).map_err(|error| error.to_string()))
                        .and_then(|doc| Record::from_doc(&doc));
                    (path, record)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|error| error.to_string())?;
        for (path, record) in parsed {
            let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            match record {
                Ok(record) => {
                    // A database error leaves the file for the next scan.
                    upsert(db, &record).await.map_err(|error| error.to_string())?;
                    report.imported += 1;
                    if let Err(error) = tokio::fs::remove_file(&path).await
                        && error.kind() != std::io::ErrorKind::NotFound
                    {
                        log().warning(format!("Cannot remove imported {name}: {error}"));
                    }
                }
                Err(error) => {
                    log().warning(format!("Cannot import photo set metadata {name}: {error}"));
                    report.failed += 1;
                    let mut failed = path.clone().into_os_string();
                    failed.push(".failed");
                    if let Err(error) = tokio::fs::rename(&path, &failed).await {
                        log().warning(format!("Cannot set {name} aside: {error}"));
                    }
                }
            }
        }
    }

    // 2. Drop the sets whose directory is gone, unless the walk could not see their brand, or
    // it found none at all (an empty mount point is not a deleted library).
    let walk_root = root.clone();
    let walk = tokio::task::spawn_blocking(move || walk(&walk_root))
        .await
        .map_err(|error| error.to_string())??;
    let known: Vec<String> = sqlx::query_scalar("SELECT rel FROM photoset;")
        .fetch_all(db.pool())
        .await
        .map_err(|error| error.to_string())?;
    report.sets = known.iter().filter(|rel| walk.sets.contains(rel.as_str())).count();
    if walk.sets.is_empty() && !known.is_empty() {
        report.error = Some(format!(
            "{} holds no photo sets; keeping the {} indexed",
            root.display(),
            known.len()
        ));
        return Ok(report);
    }
    let gone: Vec<&String> = known
        .iter()
        .filter(|rel| !walk.sets.contains(rel.as_str()))
        .filter(|rel| !walk.unreadable_brands.contains(rel.split('/').next().unwrap_or_default()))
        .collect();
    if !gone.is_empty() {
        let removed = sqlx::query("DELETE FROM photoset WHERE rel = ANY($1);")
            .bind(&gone)
            .execute(db.pool())
            .await
            .map_err(|error| error.to_string())?;
        report.removed = usize::try_from(removed.rows_affected()).unwrap_or(usize::MAX);
    }
    Ok(report)
}

/// A set as the table holds it, from one metadata document.
#[derive(Debug, Clone, PartialEq)]
struct Record {
    rel: String,
    brand: String,
    brand_name: String,
    title: String,
    code: String,
    issue: Option<i32>,
    date: String,
    models: Vec<String>,
    declared_count: Option<i32>,
    images: i32,
    videos: i32,
    bytes: i64,
    cover: Value,
    preview_video: String,
    search: String,
    /// Every file, images then videos, as photoset-derive described it (videos marked).
    files: Vec<Value>,
    errors: Value,
    source: Option<Value>,
    path_115: String,
    /// The spec and parameters the derivatives were made with, and when.
    derive: Value,
    derived_at: DateTime<Utc>,
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn small(value: Option<&Value>) -> Option<i32> {
    value.and_then(Value::as_i64).and_then(|number| i32::try_from(number).ok())
}

fn files<'a>(set: &'a Value, key: &str) -> &'a [Value] {
    set.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// A file entry as the front end needs it: name, size, dimensions, placeholder.
fn file_entry(file: &Value) -> Value {
    let mut entry = Map::new();
    for key in ["f", "w", "h", "bytes", "thumbhash", "exif_dt", "dur", "animated", "video"] {
        if let Some(value) = file.get(key).filter(|value| !value.is_null() && **value != Value::Bool(false)) {
            entry.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(entry)
}

fn parse_time(value: Option<String>) -> Option<DateTime<Utc>> {
    value
        .and_then(|time| DateTime::parse_from_rfc3339(&time).ok())
        .map(|time| time.with_timezone(&Utc))
}

impl Record {
    /// Read a `photoset/1` document; `rel` must name `<brand>/<set>`.
    fn from_doc(doc: &Value) -> Result<Self, String> {
        if !doc.is_object() {
            return Err("not a JSON object".to_owned());
        }
        let rel = text(doc, "rel").unwrap_or_default();
        let (brand, dir_name) = rel
            .split_once('/')
            .filter(|(brand, name)| set_name(brand) && set_name(name) && !name.contains('/'))
            .ok_or_else(|| format!("rel {rel:?} is not <brand>/<set>"))?;
        let (brand, dir_name) = (brand.to_owned(), dir_name.to_owned());
        let mut all: Vec<Value> = files(doc, "images").to_vec();
        all.extend(files(doc, "videos").iter().map(|file| {
            let mut file = file.clone();
            if let Some(object) = file.as_object_mut() {
                object.insert("video".to_owned(), Value::Bool(true));
            }
            file
        }));
        all.retain(|file| file.get("f").is_some_and(Value::is_string));
        let is_video = |file: &Value| file.get("video") == Some(&Value::Bool(true));
        let title = text(doc, "title").unwrap_or_else(|| dir_name.clone());
        let brand_name = doc
            .get("brand")
            .and_then(|brand| text(brand, "name"))
            .unwrap_or_else(|| brand.clone());
        let models: Vec<String> = doc
            .get("models")
            .and_then(Value::as_array)
            .map(|models| models.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        let cover_name = text(doc, "cover");
        let cover = cover_name
            .as_deref()
            .and_then(|name| all.iter().find(|file| file.get("f").and_then(Value::as_str) == Some(name)))
            .or_else(|| all.iter().find(|file| !is_video(file)))
            .or_else(|| all.first())
            .map_or_else(|| json!({}), file_entry);
        let preview_video = all
            .iter()
            .filter(|file| is_video(file))
            .find(|file| file.get("dur").and_then(Value::as_f64).is_some_and(|dur| dur > 0.0))
            .and_then(|file| text(file, "f"))
            .unwrap_or_default();
        let videos = all.iter().filter(|file| is_video(file)).count();
        let images = all.len() - videos;
        let bytes = all.iter().filter_map(|file| file.get("bytes").and_then(Value::as_i64)).sum();
        let code = text(doc, "id").unwrap_or_default();
        let search = format!("{title} {} {brand_name} {brand} {code}", models.join(" ")).to_lowercase();
        let derive = json!({
            "schema": doc.get("schema"),
            "spec": doc.get("spec"),
            "params": doc.get("derived"),
            "updated_at": doc.get("updated_at"),
        });
        Ok(Self {
            issue: small(doc.get("issue")),
            date: text(doc, "date").unwrap_or_default(),
            declared_count: small(doc.get("declared_count")),
            images: i32::try_from(images).unwrap_or(i32::MAX),
            videos: i32::try_from(videos).unwrap_or(i32::MAX),
            bytes,
            errors: Value::from(files(doc, "errors").to_vec()),
            source: doc.get("source").filter(|source| source.is_object()).cloned(),
            path_115: text(doc, "path_115").unwrap_or_default(),
            derived_at: parse_time(text(doc, "created_at"))
                .or_else(|| parse_time(text(doc, "updated_at")))
                .unwrap_or_else(Utc::now),
            files: all,
            cover,
            preview_video,
            search,
            code,
            derive,
            models,
            brand_name,
            title,
            brand,
            rel,
        })
    }
}

/// Insert or replace a set. A set derived again keeps its first `derived_at` (the gallery's
/// "new" order), and its source unless the new document names one.
async fn upsert(db: &Db, record: &Record) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO photoset (rel, brand, brand_name, title, code, issue, set_date, models, declared_count,
                               image_count, video_count, bytes, cover, preview_video, search, files, errors,
                               source, path_115, derive, derived_at, indexed_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::jsonb, $9, $10, $11, $12, $13::jsonb, $14, $15, $16::jsonb,
                 $17::jsonb, $18::jsonb, $19, $20::jsonb, $21, CURRENT_TIMESTAMP)
         ON CONFLICT (rel) DO UPDATE SET
             brand = EXCLUDED.brand, brand_name = EXCLUDED.brand_name, title = EXCLUDED.title,
             code = EXCLUDED.code, issue = EXCLUDED.issue, set_date = EXCLUDED.set_date,
             models = EXCLUDED.models, declared_count = EXCLUDED.declared_count,
             image_count = EXCLUDED.image_count, video_count = EXCLUDED.video_count, bytes = EXCLUDED.bytes,
             cover = EXCLUDED.cover, preview_video = EXCLUDED.preview_video, search = EXCLUDED.search,
             files = EXCLUDED.files, errors = EXCLUDED.errors,
             source = COALESCE(EXCLUDED.source, photoset.source), path_115 = EXCLUDED.path_115,
             derive = EXCLUDED.derive, derived_at = COALESCE(photoset.derived_at, EXCLUDED.derived_at),
             indexed_at = CURRENT_TIMESTAMP;",
    )
    .bind(&record.rel)
    .bind(&record.brand)
    .bind(&record.brand_name)
    .bind(&record.title)
    .bind(&record.code)
    .bind(record.issue)
    .bind(&record.date)
    .bind(Value::from(record.models.clone()).to_string())
    .bind(record.declared_count)
    .bind(record.images)
    .bind(record.videos)
    .bind(record.bytes)
    .bind(record.cover.to_string())
    .bind(&record.preview_video)
    .bind(&record.search)
    .bind(Value::from(record.files.clone()).to_string())
    .bind(record.errors.to_string())
    .bind(record.source.as_ref().map(Value::to_string))
    .bind(&record.path_115)
    .bind(record.derive.to_string())
    .bind(record.derived_at)
    .execute(db.pool())
    .await
    .map(|_| ())
}

// ---------- the API ----------

fn json_response(status: StatusCode, value: &Value) -> Response {
    let mut response = Response::new(Body::from(value.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn database_error(error: &sqlx::Error) -> ApiError {
    crate::handlers::internal("Photo set query failed", error)
}

fn invalid(field: &str, message: &str) -> ApiError {
    ApiError::new(422, "invalid_parameter", format!("{field}: {message}"))
}

/// The columns a list item is read from, in [`list_item`]'s order.
const ITEM_COLUMNS: &str = "id, rel, brand, brand_name, title, issue, set_date, models::text AS models, image_count, video_count, bytes,
     cover::text AS cover, preview_video, derived_at";

fn list_item(row: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    let parse = |column: &str| -> Result<Value, sqlx::Error> {
        let raw: String = row.try_get(column)?;
        Ok(serde_json::from_str(&raw).unwrap_or(Value::Null))
    };
    let date: String = row.try_get("set_date")?;
    let preview: String = row.try_get("preview_video")?;
    Ok(json!({
        "id": row.try_get::<i64, _>("id")?,
        "rel": row.try_get::<String, _>("rel")?,
        "brand": row.try_get::<String, _>("brand")?,
        "brand_name": row.try_get::<String, _>("brand_name")?,
        "title": row.try_get::<String, _>("title")?,
        "issue": row.try_get::<Option<i32>, _>("issue")?,
        "date": if date.is_empty() { Value::Null } else { Value::String(date) },
        "models": parse("models")?,
        "images": row.try_get::<i32, _>("image_count")?,
        "videos": row.try_get::<i32, _>("video_count")?,
        "bytes": row.try_get::<i64, _>("bytes")?,
        "cover": parse("cover")?,
        "preview_video": if preview.is_empty() { Value::Null } else { Value::String(preview) },
        "derived_at": row
            .try_get::<Option<DateTime<Utc>>, _>("derived_at")?
            .map(|time| crate::json::utc_z(&time)),
    }))
}

/// `GET /api/v2/photosets/library`: whether the library is mounted, its brands and size, the
/// file URL prefixes and the scanner's state.
pub(crate) async fn library(state: &ApiState) -> Result<Response, ApiError> {
    let photosets = &state.photosets;
    let enabled = photosets.root().is_some();
    let brands = sqlx::query(
        "SELECT brand, MAX(brand_name) AS name, COUNT(*) AS sets, COALESCE(SUM(image_count), 0)::bigint AS images
         FROM photoset GROUP BY brand ORDER BY COUNT(*) DESC, brand;",
    )
    .fetch_all(state.db.pool())
    .await
    .map_err(|error| database_error(&error))?;
    let mut total_sets = 0_i64;
    let mut total_images = 0_i64;
    let mut brand_list = Vec::with_capacity(brands.len());
    for row in &brands {
        let sets: i64 = row.try_get("sets").map_err(|error| database_error(&error))?;
        let images: i64 = row.try_get("images").map_err(|error| database_error(&error))?;
        total_sets += sets;
        total_images += images;
        brand_list.push(json!({
            "slug": row.try_get::<String, _>("brand").map_err(|error| database_error(&error))?,
            "name": row.try_get::<String, _>("name").map_err(|error| database_error(&error))?,
            "sets": sets,
            "images": images,
        }));
    }
    let status = photosets.status();
    Ok(json_response(
        StatusCode::OK,
        &json!({
            "enabled": enabled,
            "files_base": FILES_PREFIX,
            "originals_base": ORIGINALS_PREFIX,
            "sets": total_sets,
            "images": total_images,
            "brands": brand_list,
            "scan": {
                "running": status.running,
                "finished_at": status.finished_at.map(|time| crate::json::utc_z(&time)),
                "millis": u64::try_from(status.millis).unwrap_or(u64::MAX),
                "last": status.last.map(|report| json!({
                    "sets": report.sets,
                    "imported": report.imported,
                    "removed": report.removed,
                    "failed": report.failed,
                    "error": report.error,
                })),
            },
        }),
    ))
}

/// The orders `GET /api/v2/photosets` takes (`sort`).
fn order_by(sort: &str) -> Option<&'static str> {
    Some(match sort {
        "new" => "derived_at DESC NULLS LAST, id DESC",
        "old" => "derived_at ASC NULLS LAST, id ASC",
        "issue" => "brand ASC, issue DESC NULLS LAST, title DESC",
        "issue_asc" => "brand ASC, issue ASC NULLS LAST, title ASC",
        "date" => "NULLIF(set_date, '') DESC NULLS LAST, issue DESC NULLS LAST, id DESC",
        "images" => "image_count DESC, id DESC",
        "random" => "md5(id::text || $3), id",
        _ => return None,
    })
}

fn int_param(request: &Request, name: &str, default: i64, min: i64, max: i64) -> Result<i64, ApiError> {
    match request.query_last(name).map(str::trim) {
        None | Some("") => Ok(default),
        Some(raw) => match raw.parse::<i64>() {
            Ok(value) if (min..=max).contains(&value) => Ok(value),
            _ => Err(invalid(name, &format!("expected an integer from {min} to {max}"))),
        },
    }
}

/// `GET /api/v2/photosets?brand=&q=&sort=&seed=&offset=&limit=`: one page of sets.
pub(crate) async fn list(state: &ApiState, request: &Request) -> Result<Response, ApiError> {
    let brand = request.query_last("brand").unwrap_or_default().trim().to_owned();
    let query = request.query_last("q").unwrap_or_default().trim().to_lowercase();
    let sort = request.query_last("sort").map_or("new", str::trim);
    let order = order_by(sort).ok_or_else(|| invalid("sort", "expected new, old, issue, issue_asc, date, images or random"))?;
    let seed = request.query_last("seed").unwrap_or_default().to_owned();
    let offset = int_param(request, "offset", 0, 0, i64::from(i32::MAX))?;
    let limit = int_param(request, "limit", DEFAULT_LIMIT, 1, MAX_LIMIT)?;

    // Every word of the query must appear (title, models, brand, id).
    let words: Vec<String> = query.split_whitespace().map(str::to_owned).collect();
    let filter = "($1 = '' OR brand = $1) AND (SELECT bool_and(strpos(search, word) > 0) FROM unnest($2::text[]) AS word) IS NOT FALSE";
    let total: i64 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT COUNT(*) FROM photoset WHERE {filter};")))
        .bind(&brand)
        .bind(&words)
        .fetch_one(state.db.pool())
        .await
        .map_err(|error| database_error(&error))?;
    let rows = sqlx::query(AssertSqlSafe(format!(
        "SELECT {ITEM_COLUMNS} FROM photoset WHERE {filter} ORDER BY {order} OFFSET $4 LIMIT $5;"
    )))
    .bind(&brand)
    .bind(&words)
    .bind(&seed)
    .bind(offset)
    .bind(limit)
    .fetch_all(state.db.pool())
    .await
    .map_err(|error| database_error(&error))?;
    let items = rows
        .iter()
        .map(list_item)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| database_error(&error))?;
    Ok(json_response(
        StatusCode::OK,
        &json!({"total": total, "offset": offset, "limit": limit, "items": items}),
    ))
}

/// `GET /api/v2/photosets/{id}`: a set with every file, and its neighbours in the brand.
pub(crate) async fn detail(state: &ApiState, id: Option<&str>) -> Result<Response, ApiError> {
    let Some(id) = id.and_then(|id| id.parse::<i64>().ok()) else {
        return Err(ApiError::new(404, "photoset_not_found", "No such photo set."));
    };
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT {ITEM_COLUMNS}, files::text AS files, errors::text AS errors, source::text AS source, path_115,
                declared_count, code
         FROM photoset WHERE id = $1;"
    )))
    .bind(id)
    .fetch_optional(state.db.pool())
    .await
    .map_err(|error| database_error(&error))?
    .ok_or_else(|| ApiError::new(404, "photoset_not_found", "No such photo set."))?;
    let mut item = list_item(&row).map_err(|error| database_error(&error))?;
    let brand = item["brand"].as_str().unwrap_or_default().to_owned();
    let issue = item["issue"].as_i64();
    let title = item["title"].as_str().unwrap_or_default().to_owned();

    let neighbour = |direction: &str| {
        let (compare, order) = if direction == "prev" { ("<", "DESC") } else { (">", "ASC") };
        format!(
            "SELECT id FROM photoset WHERE brand = $1 AND (COALESCE(issue, -1), title, id) {compare} (COALESCE($2::int, -1), $3, $4)
             ORDER BY COALESCE(issue, -1) {order}, title {order}, id {order} LIMIT 1;"
        )
    };
    let mut neighbours = Map::new();
    for direction in ["prev", "next"] {
        let found: Option<i64> = sqlx::query_scalar(AssertSqlSafe(neighbour(direction)))
            .bind(&brand)
            .bind(issue.and_then(|issue| i32::try_from(issue).ok()))
            .bind(&title)
            .bind(id)
            .fetch_optional(state.db.pool())
            .await
            .map_err(|error| database_error(&error))?;
        neighbours.insert(direction.to_owned(), found.map_or(Value::Null, Value::from));
    }

    let parse = |column: &str| -> Result<Value, ApiError> {
        let raw: Option<String> = row.try_get(column).map_err(|error| database_error(&error))?;
        Ok(raw.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or(Value::Null))
    };
    let files = parse("files")?;
    let errors = parse("errors")?;
    let source = parse("source")?;
    let path_115: String = row.try_get("path_115").map_err(|error| database_error(&error))?;
    let declared: Option<i32> = row.try_get("declared_count").map_err(|error| database_error(&error))?;
    let code: String = row.try_get("code").map_err(|error| database_error(&error))?;

    let object = item.as_object_mut().expect("a list item is an object");
    object.insert(
        "files".to_owned(),
        Value::from(
            files
                .as_array()
                .map_or_else(Vec::new, |files| files.iter().map(file_entry).collect()),
        ),
    );
    object.insert("source".to_owned(), source);
    object.insert(
        "path_115".to_owned(),
        if path_115.is_empty() {
            Value::Null
        } else {
            Value::String(path_115)
        },
    );
    object.insert("declared_count".to_owned(), declared.map_or(Value::Null, Value::from));
    object.insert("code".to_owned(), if code.is_empty() { Value::Null } else { Value::String(code) });
    object.insert("errors".to_owned(), Value::from(errors.as_array().map_or(0, Vec::len)));
    object.insert("neighbours".to_owned(), Value::Object(neighbours));
    Ok(json_response(StatusCode::OK, &item))
}

/// `POST /api/v2/photosets/rescan`: scan now, in the background.
pub(crate) fn rescan(state: &ApiState) -> Response {
    let started = state.photosets.start_scan();
    json_response(StatusCode::ACCEPTED, &json!({"started": started}))
}

// ---------- the files, when no nginx stands in front ----------

/// A derivative under [`FILES_PREFIX`], when the request is for one.
pub(crate) async fn answer_file(state: &ApiState, request: &Request) -> Option<Result<Response, ApiError>> {
    let rest = request.path.strip_prefix(FILES_PREFIX)?;
    if !rest.starts_with('/') {
        return None;
    }
    if request.method != "GET" && request.method != "HEAD" {
        return Some(Err(ApiError::http(405).with_header("allow", "GET")));
    }
    let parts: Vec<&str> = rest.split('/').skip(1).collect();
    let valid = parts.len() >= 4
        && set_name(parts[0])
        && set_name(parts[1])
        && DERIVED_DIRS.contains(&parts[2])
        && parts
            .iter()
            .all(|part| !part.is_empty() && *part != "." && *part != ".." && visible(part));
    let Some(root) = state.photosets.root().filter(|_| valid) else {
        return Some(Err(ApiError::http(404)));
    };
    let path = parts.iter().fold(root.to_path_buf(), |path, part| path.join(part));
    if !tokio::fs::metadata(&path).await.is_ok_and(|metadata| metadata.is_file()) {
        return Some(Err(ApiError::http(404)));
    }
    Some(crate::web::file_response(&path).await.map(|mut response| {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=604800"));
        response
    }))
}

#[cfg(test)]
mod tests;
