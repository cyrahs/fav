//! The 写真 photo-set library behind the front end's home page.
//!
//! Not part of Python's API (D199). nas-gitops `apps/photosets` (`photoset-derive`) turns
//! each photo set on 115 (`/115/collection/photosets/<brand>/<set>/`) into browse-sized
//! derivatives on their own volume, `<root>/<brand>/<set>/`: `t/<file>.avif` (640 px wide),
//! `p/<file>.avif` (2048 px long edge), `v/<file>.mp4` (a short preview of a video) and
//! `set.json` (schema `photoset/1`: title, brand, issue, date, models, and per file its
//! size, dimensions and `ThumbHash` placeholder). fav mounts that volume read-only at
//! [`DEFAULT_ROOT`] (`PHOTOSETS_ROOT` overrides it).
//!
//! - The scanner ([`Photosets::spawn_scanner`]) walks `<root>/<brand>/<set>/set.json` every
//!   [`SCAN_INTERVAL`] and keeps the `photoset` table in step: a set whose `set.json` changed
//!   (mtime or size) is read again, a set whose directory is gone is dropped. Only the
//!   summary the gallery lists lives in the table; a set's files are read from its
//!   `set.json` when it is opened.
//! - `GET /api/v2/photosets/library`, `GET /api/v2/photosets`, `GET /api/v2/photosets/{id}`
//!   and `POST /api/v2/photosets/rescan` (API token) answer the front end.
//! - The files themselves are not the API's job: in the cluster the `HTTPRoute` sends
//!   [`FILES_PREFIX`] to an nginx next to the volume and [`ORIGINALS_PREFIX`] to one that
//!   reads the originals from `CloudDrive`. When fav sees a [`FILES_PREFIX`] request anyway (a
//!   development build, the page smoke test), it serves the derivative itself
//!   ([`answer_file`]); originals it cannot reach.

use std::collections::{HashMap, HashSet};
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
/// How often the scanner walks the volume.
pub const SCAN_INTERVAL: Duration = Duration::from_mins(2);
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
    /// Set directories with a `set.json`.
    pub sets: usize,
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    /// `set.json` files that could not be read or parsed (their rows are kept as they were).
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
        } else if report.added + report.updated + report.removed + report.failed > 0 {
            log().info(format!(
                "Photo sets: {} indexed, {} added, {} updated, {} removed, {} unreadable",
                report.sets, report.added, report.updated, report.removed, report.failed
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

/// One `set.json` on the volume.
#[derive(Debug, Clone)]
struct Found {
    rel: String,
    brand: String,
    mtime_ns: i64,
    size: i64,
}

/// What the walk saw: every set, and what it could not see for sure (brands whose listing
/// failed, sets whose `set.json` could not be looked at), whose rows must not be dropped:
/// a dropped row comes back with a new id, which breaks links to the set.
#[derive(Debug, Default)]
struct Walk {
    sets: Vec<Found>,
    unreadable_brands: HashSet<String>,
    unreadable_sets: HashSet<String>,
}

fn visible(name: &str) -> bool {
    !name.starts_with('.') && name != "lost+found"
}

fn mtime_ns(metadata: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt as _;
    metadata.mtime().saturating_mul(1_000_000_000).saturating_add(metadata.mtime_nsec())
}

/// Walk `<root>/<brand>/<set>/set.json`. Only a failure to list the root itself is an error.
fn walk(root: &Path) -> Result<Walk, String> {
    let mut walk = Walk::default();
    let brands = std::fs::read_dir(root).map_err(|error| format!("cannot list {}: {error}", root.display()))?;
    for brand in brands.flatten() {
        let Ok(brand_name) = brand.file_name().into_string() else {
            continue;
        };
        if !visible(&brand_name) || !brand.file_type().is_ok_and(|kind| kind.is_dir()) {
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
            let Ok(set_name) = set.file_name().into_string() else {
                continue;
            };
            if !visible(&set_name) {
                continue;
            }
            let metadata = match std::fs::metadata(set.path().join("set.json")) {
                Ok(metadata) if metadata.is_file() => metadata,
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    walk.unreadable_sets.insert(format!("{brand_name}/{set_name}"));
                    continue;
                }
            };
            walk.sets.push(Found {
                rel: format!("{brand_name}/{set_name}"),
                brand: brand_name.clone(),
                mtime_ns: mtime_ns(&metadata),
                size: i64::try_from(metadata.len()).unwrap_or(i64::MAX),
            });
        }
    }
    Ok(walk)
}

async fn scan_once(db: &Db, root: PathBuf) -> Result<ScanReport, String> {
    let walk_root = root.clone();
    let walk = tokio::task::spawn_blocking(move || walk(&walk_root))
        .await
        .map_err(|error| error.to_string())??;
    let known: HashMap<String, (i64, i64)> = sqlx::query("SELECT rel, file_mtime_ns, file_size FROM photoset;")
        .fetch_all(db.pool())
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter_map(|row| {
            Some((
                row.try_get::<String, _>("rel").ok()?,
                (row.try_get("file_mtime_ns").ok()?, row.try_get("file_size").ok()?),
            ))
        })
        .collect();

    let mut report = ScanReport {
        sets: walk.sets.len(),
        ..ScanReport::default()
    };
    let changed: Vec<Found> = walk
        .sets
        .iter()
        .filter(|found| known.get(&found.rel) != Some(&(found.mtime_ns, found.size)))
        .cloned()
        .collect();
    // Read the changed set.json files in batches, off the async threads.
    for batch in changed.chunks(200) {
        let batch = batch.to_vec();
        let batch_root = root.clone();
        let parsed = tokio::task::spawn_blocking(move || {
            batch
                .into_iter()
                .map(|found| {
                    let summary = read_set(&batch_root.join(&found.rel)).map(|set| summarize(&found, &set));
                    (found, summary)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|error| error.to_string())?;
        for (found, summary) in parsed {
            match summary {
                Ok(summary) => {
                    upsert(db, &found, &summary).await.map_err(|error| error.to_string())?;
                    if known.contains_key(&found.rel) {
                        report.updated += 1;
                    } else {
                        report.added += 1;
                    }
                }
                Err(error) => {
                    log().warning(format!("Cannot index photo set {}: {error}", found.rel));
                    report.failed += 1;
                }
            }
        }
    }

    // Drop the sets whose directory is gone, unless the walk could not see their brand, or
    // it found nothing at all (an empty mount point is not a deleted library).
    if walk.sets.is_empty() && !known.is_empty() {
        report.error = Some(format!(
            "{} holds no photo sets; keeping the {} indexed",
            root.display(),
            known.len()
        ));
        return Ok(report);
    }
    let present: HashSet<&str> = walk.sets.iter().map(|found| found.rel.as_str()).collect();
    let gone: Vec<String> = known
        .keys()
        .filter(|rel| !present.contains(rel.as_str()) && !walk.unreadable_sets.contains(rel.as_str()))
        .filter(|rel| !walk.unreadable_brands.contains(rel.split('/').next().unwrap_or_default()))
        .cloned()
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

fn read_set(dir: &Path) -> Result<Value, String> {
    let bytes = std::fs::read(dir.join("set.json")).map_err(|error| error.to_string())?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if value.is_object() {
        Ok(value)
    } else {
        Err("set.json is not an object".to_owned())
    }
}

/// The gallery's summary of a set.
#[derive(Debug, Clone, PartialEq)]
struct Summary {
    brand_name: String,
    title: String,
    issue: Option<i32>,
    date: String,
    models: Vec<String>,
    images: i32,
    videos: i32,
    bytes: i64,
    cover: Value,
    preview_video: String,
    search: String,
    derived_at: Option<DateTime<Utc>>,
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn count(value: Option<&Value>) -> i32 {
    value
        .and_then(Value::as_i64)
        .and_then(|number| i32::try_from(number).ok())
        .unwrap_or(0)
}

fn files<'a>(set: &'a Value, key: &str) -> &'a [Value] {
    set.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// A file entry as the front end needs it: name, size, dimensions, placeholder.
fn file_entry(file: &Value, video: bool) -> Value {
    let mut entry = Map::new();
    for key in ["f", "w", "h", "bytes", "thumbhash", "exif_dt", "dur", "animated"] {
        if let Some(value) = file.get(key).filter(|value| !value.is_null()) {
            entry.insert(key.to_owned(), value.clone());
        }
    }
    if video {
        entry.insert("video".to_owned(), Value::Bool(true));
    }
    Value::Object(entry)
}

fn summarize(found: &Found, set: &Value) -> Summary {
    let images = files(set, "images");
    let videos = files(set, "videos");
    let dir_name = found.rel.split_once('/').map_or(found.rel.as_str(), |(_, name)| name);
    let title = text(set, "title").unwrap_or_else(|| dir_name.to_owned());
    let brand_name = set
        .get("brand")
        .and_then(|brand| text(brand, "name"))
        .unwrap_or_else(|| found.brand.clone());
    let models: Vec<String> = set
        .get("models")
        .and_then(Value::as_array)
        .map(|models| models.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let named = |name: &str| {
        images
            .iter()
            .map(|file| (file, false))
            .chain(videos.iter().map(|file| (file, true)))
            .find(|(file, _)| file.get("f").and_then(Value::as_str) == Some(name))
    };
    let cover = text(set, "cover")
        .as_deref()
        .and_then(named)
        .or_else(|| images.first().map(|file| (file, false)))
        .or_else(|| videos.first().map(|file| (file, true)))
        .map_or_else(|| json!({}), |(file, video)| file_entry(file, video));
    let preview_video = videos
        .iter()
        .find(|file| file.get("dur").and_then(Value::as_f64).is_some_and(|dur| dur > 0.0))
        .and_then(|file| text(file, "f"))
        .unwrap_or_default();
    let counts = set.get("count");
    let image_count = match counts.and_then(|counts| counts.get("images")) {
        Some(value) => count(Some(value)),
        None => i32::try_from(images.len()).unwrap_or(i32::MAX),
    };
    let video_count = match counts.and_then(|counts| counts.get("videos")) {
        Some(value) => count(Some(value)),
        None => i32::try_from(videos.len()).unwrap_or(i32::MAX),
    };
    let mut search = format!("{title} {} {brand_name} {}", models.join(" "), found.brand);
    if let Some(id) = text(set, "id") {
        search.push(' ');
        search.push_str(&id);
    }
    Summary {
        issue: set.get("issue").and_then(Value::as_i64).and_then(|issue| i32::try_from(issue).ok()),
        date: text(set, "date").unwrap_or_default(),
        images: image_count,
        videos: video_count,
        bytes: set.get("bytes").and_then(Value::as_i64).unwrap_or(0),
        derived_at: text(set, "created_at")
            .and_then(|created| DateTime::parse_from_rfc3339(&created).ok())
            .map(|created| created.with_timezone(&Utc))
            .or_else(|| Some(DateTime::<Utc>::from_timestamp_nanos(found.mtime_ns))),
        search: search.to_lowercase(),
        cover,
        preview_video,
        models,
        brand_name,
        title,
    }
}

async fn upsert(db: &Db, found: &Found, summary: &Summary) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO photoset (rel, brand, brand_name, title, issue, set_date, models, image_count, video_count, bytes,
                               cover, preview_video, search, derived_at, file_mtime_ns, file_size, indexed_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7::jsonb, $8, $9, $10, $11::jsonb, $12, $13, $14, $15, $16, CURRENT_TIMESTAMP)
         ON CONFLICT (rel) DO UPDATE SET
             brand = EXCLUDED.brand, brand_name = EXCLUDED.brand_name, title = EXCLUDED.title,
             issue = EXCLUDED.issue, set_date = EXCLUDED.set_date, models = EXCLUDED.models,
             image_count = EXCLUDED.image_count, video_count = EXCLUDED.video_count, bytes = EXCLUDED.bytes,
             cover = EXCLUDED.cover, preview_video = EXCLUDED.preview_video, search = EXCLUDED.search,
             derived_at = EXCLUDED.derived_at, file_mtime_ns = EXCLUDED.file_mtime_ns,
             file_size = EXCLUDED.file_size, indexed_at = CURRENT_TIMESTAMP;",
    )
    .bind(&found.rel)
    .bind(&found.brand)
    .bind(&summary.brand_name)
    .bind(&summary.title)
    .bind(summary.issue)
    .bind(&summary.date)
    .bind(Value::from(summary.models.clone()).to_string())
    .bind(summary.images)
    .bind(summary.videos)
    .bind(summary.bytes)
    .bind(summary.cover.to_string())
    .bind(&summary.preview_video)
    .bind(&summary.search)
    .bind(summary.derived_at)
    .bind(found.mtime_ns)
    .bind(found.size)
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
                    "added": report.added,
                    "updated": report.updated,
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
    let row = sqlx::query(AssertSqlSafe(format!("SELECT {ITEM_COLUMNS} FROM photoset WHERE id = $1;")))
        .bind(id)
        .fetch_optional(state.db.pool())
        .await
        .map_err(|error| database_error(&error))?
        .ok_or_else(|| ApiError::new(404, "photoset_not_found", "No such photo set."))?;
    let mut item = list_item(&row).map_err(|error| database_error(&error))?;
    let rel = item["rel"].as_str().unwrap_or_default().to_owned();
    let brand = item["brand"].as_str().unwrap_or_default().to_owned();
    let issue = item["issue"].as_i64();
    let title = item["title"].as_str().unwrap_or_default().to_owned();

    let root = state
        .photosets
        .root()
        .map(Path::to_path_buf)
        .ok_or_else(|| ApiError::new(404, "photoset_not_found", "The photo set library is not mounted."))?;
    let dir = root.join(&rel);
    let set = tokio::task::spawn_blocking(move || read_set(&dir))
        .await
        .map_err(|error| crate::handlers::unhandled(&error))?
        .map_err(|error| ApiError::new(404, "photoset_not_found", format!("The set's set.json cannot be read: {error}")))?;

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

    let object = item.as_object_mut().expect("a list item is an object");
    object.insert(
        "files".to_owned(),
        Value::from(
            files(&set, "images")
                .iter()
                .map(|file| file_entry(file, false))
                .chain(files(&set, "videos").iter().map(|file| file_entry(file, true)))
                .collect::<Vec<_>>(),
        ),
    );
    for key in ["source", "path_115", "declared_count"] {
        object.insert(key.to_owned(), set.get(key).cloned().unwrap_or(Value::Null));
    }
    object.insert("errors".to_owned(), Value::from(files(&set, "errors").len()));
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
