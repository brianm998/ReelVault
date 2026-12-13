// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ReelVault Contributors

use crate::error::{Result, ReelVaultError};
use crate::metadata_keys::{self, SqlVal};

use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeSet, HashSet};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use uuid::Uuid;

/// Current Unix time in whole seconds (UTC).
pub(crate) fn now_secs() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// Current Unix time in milliseconds (UTC).
pub(crate) fn now_ms() -> i64 {
    unix_ms(time::OffsetDateTime::now_utc())
}

/// Unix milliseconds of `dt` (floored, matching the previous `timestamp_millis` behaviour).
pub(crate) fn unix_ms(dt: time::OffsetDateTime) -> i64 {
    dt.unix_timestamp_nanos().div_euclid(1_000_000) as i64
}

/// Parse a naive `PrimitiveDateTime` with a runtime format description,
/// interpreted as UTC, returning Unix milliseconds.
pub(crate) fn parse_naive_utc_ms(s: &str, fmt: &str) -> Option<i64> {
    let desc = time::format_description::parse_borrowed::<2>(fmt).ok()?;
    let p = time::PrimitiveDateTime::parse(s, &desc).ok()?;
    Some(unix_ms(p.assume_utc()))
}

/// SQLite catalog the daemon currently serves. The pool is interior-mutable
/// so the gRPC `OpenCatalog` / `CloseCatalog` RPCs can swap which file backs
/// the server without restarting the process. `None` means "no catalog open"
/// — every method that touches SQL returns
/// [`ReelVaultError::DatabaseError`] in that state, and the service layer
/// turns those into `FailedPrecondition` for the client.
pub struct Database {
    pool: RwLock<Option<Arc<ConnPool>>>,
    /// In-memory copy of paired-device token hashes so the per-request auth
    /// check never touches SQLite. Loaded lazily from the open catalog and
    /// reset whenever the catalog changes.
    paired: Mutex<PairedCache>,
    /// Memoised grid `total_count`s, see [`Database::list_videos_grouped`].
    counts: Mutex<CountCache>,
}

/// Grid totals keyed by the filter spec, valid while the catalog files'
/// fingerprint (see [`Database::catalog_fingerprint`]) is unchanged.
#[derive(Default)]
struct CountCache {
    fingerprint: Option<CatalogFingerprint>,
    totals: std::collections::HashMap<String, i64>,
    /// COUNT queries actually executed (tests assert later pages skip it).
    queries_run: u64,
}

type CatalogFingerprint = (PathBuf, Vec<Option<(u64, std::time::SystemTime)>>);

/// Cached paired-token hashes plus the ones seen since the last `last_seen` flush.
#[derive(Default)]
struct PairedCache {
    loaded: bool,
    hashes: HashSet<String>,
    seen: HashSet<String>,
}

/// Most idle connections kept around per catalog. Excess connections returned
/// by [`PooledConnection::drop`] are simply closed. Concurrency above this
/// limit still works — `get` opens extra connections on demand — the cap only
/// bounds how many stay warm.
const MAX_IDLE_CONNECTIONS: usize = 8;

/// Idle-connection pool for one catalog file. Swapped wholesale when the
/// catalog path changes; guards created against the old pool return their
/// connection to it harmlessly (the old pool drops with its last guard).
struct ConnPool {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
}

impl ConnPool {
    fn new(path: PathBuf) -> Self {
        ConnPool {
            path,
            idle: Mutex::new(Vec::new()),
        }
    }

    fn get(self: &Arc<Self>) -> Result<PooledConnection> {
        let reused = self
            .idle
            .lock()
            .map_err(|_| ReelVaultError::DatabaseError("Connection pool poisoned".to_string()))?
            .pop();
        let conn = match reused {
            Some(c) => c,
            None => open_configured(&self.path)?,
        };
        Ok(PooledConnection {
            conn: Some(conn),
            pool: Arc::clone(self),
        })
    }
}

/// Open a connection with the per-connection behavior pragmas every catalog
/// connection must carry. `journal_mode` is persistent in the file but cheap
/// to assert; `foreign_keys` and the busy timeout are connection-local and
/// silently absent without this (FK cascades wouldn't fire, and concurrent
/// writers would fail immediately with `SQLITE_BUSY` instead of waiting).
fn open_configured(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)
        .map_err(|e| ReelVaultError::DatabaseError(format!("Failed to open database: {}", e)))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    let _ = conn.pragma_update(None, "foreign_keys", "ON");
    // Page cache: negative = KiB. 64 MB holds a 100k-video catalog's hot
    // pages (the default 2,000 pages is ~8 MB); mmap serves the rest without
    // copying through the pager.
    let _ = conn.pragma_update(None, "cache_size", -65536);
    let _ = conn.pragma_update(None, "mmap_size", 268_435_456i64);
    Ok(conn)
}

/// An open catalog connection on loan from the pool. Derefs to
/// [`rusqlite::Connection`], so call sites use it exactly like an owned
/// connection; dropping it returns the connection to the pool (or closes it
/// when the pool already holds [`MAX_IDLE_CONNECTIONS`]).
pub struct PooledConnection {
    conn: Option<Connection>,
    pool: Arc<ConnPool>,
}

impl Deref for PooledConnection {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("connection taken before drop")
    }
}

impl DerefMut for PooledConnection {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("connection taken before drop")
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if let Ok(mut idle) = self.pool.idle.lock() {
                if idle.len() < MAX_IDLE_CONNECTIONS {
                    idle.push(conn);
                }
            }
        }
    }
}

/// Representative-row selection shared by the grid listing and the facet
/// queries: proxies are always hidden, and grouped videos collapse to their
/// group's preferred row. The fallback to the lowest id fires not only when no
/// preference is set, but also when the recorded `preferred_video_id` is no
/// longer a live member of the group (e.g. it was moved into another stack) —
/// otherwise that whole stack would match no clause and silently disappear
/// from the grid. Kept as one const so the grid and its facets count
/// identically.
///
/// Soft-deleted rows (`deleted_at` set) are never representatives, and a deleted
/// preferred member (or MIN id) is skipped: the representative is chosen among
/// live members only, so deleting a stack's top card promotes the next member.
pub const REPRESENTATIVE_FILTER: &str = "v.proxy_of IS NULL \
     AND v.deleted_at IS NULL \
     AND (v.group_id IS NULL \
     OR v.id = (SELECT preferred_video_id FROM video_groups WHERE id = v.group_id) \
     OR (NOT EXISTS (SELECT 1 FROM videos vp \
                     WHERE vp.id = (SELECT preferred_video_id FROM video_groups WHERE id = v.group_id) \
                       AND vp.group_id = v.group_id \
                       AND vp.deleted_at IS NULL) \
        AND v.id = (SELECT MIN(v2.id) FROM videos v2 \
                    WHERE v2.group_id = v.group_id AND v2.deleted_at IS NULL)))";

/// True when `sql` references table alias `alias` (as `alias.`), ignoring
/// matches that are the tail of a longer identifier (`um.` is not `m.`). A
/// false positive only keeps a join that wasn't needed, never drops one.
fn references_alias(sql: &str, alias: &str) -> bool {
    let pat = format!("{alias}.");
    let b = sql.as_bytes();
    sql.match_indices(&pat).any(|(i, _)| {
        i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] == b'.')
    })
}

/// The LEFT JOINs (`metadata m`, `video_user_marks um`) a query needs,
/// judged from its WHERE / ORDER BY / select text. Both are 1:1 on video_id,
/// so omitting an unreferenced one changes no rows, but SQLite doesn't prune
/// them itself and each costs ~25% of a 100k-row count.
fn optional_joins(sql: &str) -> String {
    let mut j = String::new();
    if references_alias(sql, "m") {
        j.push_str(" LEFT JOIN metadata m ON v.id = m.video_id");
    }
    if references_alias(sql, "um") {
        j.push_str(" LEFT JOIN video_user_marks um ON v.id = um.video_id");
    }
    j
}

/// Separator joining a metadata column's multiple selected facet tokens into a
/// single `MetadataFilter.value` over the wire. ASCII Unit Separator (0x1F),
/// which never appears in real metadata values; [`Database::build_filter_clauses`]
/// splits on it and OR-matches the parts. The clients must use the same byte.
pub(crate) const METADATA_VALUE_SEPARATOR: char = '\u{1f}';

/// Leading marker on a metadata filter's `value` that flips it from "is" to
/// "is not": keep videos that do NOT match any of the selected tokens (absent /
/// NULL counts as "not present"). ASCII Record Separator (0x1E) — never appears
/// in real metadata values, so it's an unambiguous prefix. Clients add it; the
/// proto stays unchanged (no Swift regen needed for a per-column negate flag).
pub(crate) const METADATA_NEGATE_PREFIX: char = '\u{1e}';

/// Everything that scopes a video listing or a facet query. Built by the
/// service layer and consumed by [`Database::list_videos_grouped`],
/// [`Database::distinct_facet_values`], and
/// [`Database::metadata_keys_with_data`] so the WHERE clause is assembled in
/// exactly one place ([`Database::build_filter_clauses`]).
#[derive(Default, Debug)]
pub struct FilterSpec {
    /// Directory prefix (recursive). Empty = all locations. Tilde-expanded.
    pub location_filter: String,
    /// Tag IDs; a matching video must carry ALL of them.
    pub tag_ids: Vec<String>,
    /// `(lat, lon, radius_km)` bounding-box proximity. None = no geo filter.
    pub geo: Option<(f64, f64, f64)>,
    /// Minimum star rating (0 = no filter; 1..5 = "≥ this many stars").
    pub min_rating: i32,
    /// Exact color label ("" = no filter).
    pub color_label: String,
    /// Manual collection membership (None / "" = no filter).
    pub collection_id: Option<String>,
    /// Full-text query over filename / notes ("" = no filter).
    pub search_query: String,
    /// Generic metadata filters: `(key token, value token)`. An empty value is
    /// skipped. Keys are resolved through [`crate::metadata_keys`].
    pub metadata_filters: Vec<(String, String)>,
    /// Tri-state presence filters from the Library Filter's "attribute" mode.
    /// `None` = no constraint; `Some(true)` = must have; `Some(false)` = must
    /// not have. `Some(false)` is the exact complement of `Some(true)`.
    ///   - `has_location`: a non-null, non-(0,0) GPS pair.
    ///   - `has_keywords`: at least one tag.
    ///   - `has_proxies`: at least one linked proxy.
    pub has_location: Option<bool>,
    pub has_keywords: Option<bool>,
    pub has_proxies: Option<bool>,
    /// Full-resolution presence filter. `None` = no constraint; otherwise the
    /// precomputed tuple set + the tri-state target (see [`FullResolutionFilter`]).
    pub full_resolution: Option<FullResolutionFilter>,
}

/// The full-resolution attribute filter, resolved into a SQL-friendly form by
/// the service layer. Classifying a video as full resolution needs the sensor
/// cache + built-in table (see `core/src/full_resolution.rs`), which live
/// above the SQL layer — so the service enumerates the catalog's distinct
/// `(camera_model, width, height)` combinations that classify as FULL and
/// hands them down as `full_tuples`. [`Database::build_filter_clauses`] then
/// turns that into a plain in-query membership test, which keeps pagination
/// and counts correct without storing a derived column that could go stale
/// when camera mappings or the sensor cache change.
#[derive(Clone, Debug)]
pub struct FullResolutionFilter {
    /// `true` keeps only videos whose `(camera, w, h)` is in `full_tuples`;
    /// `false` keeps only those that are NOT (which includes UNSPECIFIED).
    pub want_full: bool,
    /// Distinct `(camera_model, width, height)` combos that classify as FULL.
    pub full_tuples: Vec<(String, i64, i64)>,
}

/// One distinct value of a facet column, with the number of representative
/// videos that carry it under the current cascade. `display` is `Some` only
/// when it can't be derived from `token` by the client (i.e. keywords, where
/// the token is a tag id and the display is the tag name).
pub struct FacetCount {
    pub token: String,
    pub display: Option<String>,
    pub count: i64,
}

/// Build the half-open `[lower, upper)` byte range that contains every
/// string starting with `prefix`.  Used by per-video post-index queries
/// to find all videos in a given parent directory: a range query on
/// `videos.path` is guaranteed to use the `path` UNIQUE autoindex (where a `LIKE`
/// would only do so under `case_sensitive_like = ON`, which this
/// catalog doesn't enable).
///
/// Returns `(lower, upper)` where `lower = prefix` and `upper = prefix`
/// with its last byte incremented by 1.  Callers in this module pass
/// `parent_dir + '/'` so the upper bound naturally lands on
/// `parent_dir + '0'` (`/` is 0x2F, `0` is 0x30) — i.e. every string
/// lexicographically between the two starts with `parent_dir/`.
fn path_prefix_range(prefix: &str) -> (String, String) {
    let lower = prefix.to_string();
    let mut upper_bytes = lower.clone().into_bytes();
    if let Some(last) = upper_bytes.last_mut() {
        // Saturating: a prefix ending in 0xFF is unreachable for real
        // filesystem paths but if it ever happens, falling back to an
        // empty upper bound would match nothing — same effect as no
        // bucket-mates.
        *last = last.saturating_add(1);
    }
    // Safe: incrementing one ASCII byte (the path separator from the
    // caller) keeps the string valid UTF-8.
    let upper = String::from_utf8(upper_bytes).unwrap_or_else(|_| lower.clone());
    (lower, upper)
}

// ── Catalog Sync structs ────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SyncLinkParams {
    pub local_video_id: String,
    pub peer_key: String,
    pub remote_video_id: String,
    pub origin_hash: Option<String>,
    pub is_derived: bool,
    pub derived_height: Option<i32>,
    pub local_rev: i64,
    pub remote_rev: i64,
}

#[derive(Debug, Clone)]
pub struct SyncLink {
    pub id: String,
    pub local_video_id: String,
    pub peer_key: String,
    pub remote_video_id: String,
    pub origin_hash: Option<String>,
    pub is_derived: bool,
    pub derived_height: Option<i32>,
    pub last_synced_ms: i64,
    pub local_rev_at_sync: i64,
    pub remote_rev_at_sync: i64,
}

#[derive(Debug, Clone)]
pub struct ContentHashHit {
    pub content_hash: String,
    pub video_id: String,
    pub marks_rev: i64,
    pub duration_ms: i64,
    pub creation_date_ms: i64,
}

#[derive(Debug, Clone)]
pub struct SmartCollectionEntry {
    pub name: String,
    pub filter_json: String,
}

#[derive(Debug, Clone)]
pub struct VideoCatalogData {
    pub marks_rev: i64,
    pub tags: Vec<String>,
    pub tag_colors: Vec<String>,
    pub collections: Vec<String>,
    pub smart_collections: Vec<SmartCollectionEntry>,
    pub rating: i32,
    pub color_label: String,
    pub notes: String,
    pub creation_date_str: String,
    pub gps_lat: f64,
    pub gps_lon: f64,
    pub has_gps: bool,
    /// Group name to assign this video to (empty = no group assignment).
    pub group_name: String,
    /// Local video id that this video is a proxy/derived copy of (empty = no proxy link).
    pub proxy_of_id: String,
}

#[derive(Debug, Clone)]
pub struct SyncManifestRow {
    pub video_id: String,
    pub content_hash: Option<String>,
    pub marks_rev: i64,
    pub size_bytes: i64,
    pub duration_ms: i64,
    pub filename: String,
    pub width: i32,
    pub height: i32,
    pub codec_video: String,
    pub is_derived: bool,
    pub proxy_of: Option<String>,
    pub has_streamable_proxy: bool,
    pub deleted_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct SyncProfile {
    pub id: String,
    pub name: String,
    pub peer_key: String,
    pub direction: String,
    pub filter_json: String,
    pub target_height: i32,
    pub collection_resolutions: String,
    pub device_label: String,
    pub last_run_ms: Option<i64>,
    pub created_ms: Option<i64>,
    pub updated_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct SyncRun {
    pub id: String,
    pub profile_id: String,
    pub peer_key: String,
    pub direction: String,
    pub started_ms: i64,
    pub finished_ms: Option<i64>,
    pub state: String,
    pub total: i64,
    pub completed: i64,
    pub failed: i64,
    pub conflicts: i64,
}

#[derive(Debug, Clone)]
pub struct SyncRunItem {
    pub run_id: String,
    pub source_video_id: String,
    pub action: String,
    pub status: String,
    pub content_hash: Option<String>,
    pub bytes_done: i64,
    pub last_error: Option<String>,
}

/// Current schema version stored in `PRAGMA user_version`. 1 = baseline
/// schema + column/index/trigger migrations; 2 = one-time backfills;
/// 3 = index changes; 4 = embedded ICC profile name; 5 = production reel and shot.
const SCHEMA_VERSION: i64 = 5;

impl Database {
    /// Build a `Database` that already points at `path`. Callers should still
    /// invoke [`Database::initialize`] before serving traffic so the schema
    /// is created.
    pub fn new(path: &Path) -> Result<Self> {
        Ok(Database {
            pool: RwLock::new(Some(Arc::new(ConnPool::new(path.to_path_buf())))),
            paired: Mutex::new(PairedCache::default()),
            counts: Mutex::new(CountCache::default()),
        })
    }

    /// Build a `Database` with no catalog selected yet. The first call to
    /// [`Database::set_path`] will pick one and initialize its schema.
    pub fn new_empty() -> Self {
        Database {
            pool: RwLock::new(None),
            paired: Mutex::new(PairedCache::default()),
            counts: Mutex::new(CountCache::default()),
        }
    }

    /// Switch to a different SQLite file. The new file is created if it
    /// doesn't exist and the schema/migrations run synchronously. On success
    /// the internal pool is swapped atomically; connections still on loan
    /// against the old catalog drain back into the old pool and close with it.
    pub fn set_path(&self, new_path: &Path) -> Result<()> {
        // Ensure parent directory exists.
        if let Some(parent) = new_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        // Open + initialize before we swap so a bad path doesn't leave the
        // daemon in a half-broken state.
        let conn = open_configured(new_path)?;
        Self::initialize_conn(&conn)?;
        drop(conn);

        let mut guard = self.pool.write().map_err(|_| {
            ReelVaultError::DatabaseError("Database pool lock poisoned".to_string())
        })?;
        *guard = Some(Arc::new(ConnPool::new(new_path.to_path_buf())));
        self.reset_paired_cache();
        tracing::info!("Catalog opened: {}", new_path.display());
        Ok(())
    }

    /// Drop the current catalog so future SQL calls fail until a new
    /// `set_path` succeeds.
    pub fn clear_path(&self) {
        if let Ok(mut guard) = self.pool.write() {
            if let Some(p) = guard.take() {
                tracing::info!("Catalog closed: {}", p.path.display());
            }
        }
        self.reset_paired_cache();
    }

    /// The path currently backing this database, if any.
    pub fn current_path(&self) -> Option<PathBuf> {
        self.pool
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|p| p.path.clone()))
    }

    /// Initialize the schema (and run migrations) for the currently selected
    /// catalog. Kept async for API compatibility with [`main.rs`]; the actual
    /// work is synchronous.
    pub async fn initialize(&self) -> Result<()> {
        let conn = self.get_connection()?;
        Self::initialize_conn(&conn)?;
        tracing::info!("Database schema initialized");
        Ok(())
    }

    // FROZEN BASELINE (schema v1): runs only for `user_version < 1`.
    // Add an `if current < N` step in `initialize_conn` and bump
    // `SCHEMA_VERSION` for every new schema change.
    fn v1_migrations() -> &'static [(&'static str, &'static str)] {
        &[
            ("videos.group_id", "ALTER TABLE videos ADD COLUMN group_id TEXT"),
            // Per-member order within a stack (drag-to-reorder). 0 for every
            // pre-existing row, so members fall back to filename order until
            // the user reorders.
            ("videos.group_position", "ALTER TABLE videos ADD COLUMN group_position INTEGER NOT NULL DEFAULT 0"),
            ("metadata.frame_count", "ALTER TABLE metadata ADD COLUMN frame_count INTEGER DEFAULT 0"),
            // Proxy relation. `proxy_of` is the video this row is a
            // lower-resolution stand-in for; `proxy_confidence` is the
            // thumbnail-similarity score (0..=1) we used when
            // auto-detecting; `proxy_auto_detected` is true if ReelVault
            // inferred the link (false if the user marked it manually
            // or ReelVault *generated* the proxy file via
            // `GenerateProxy`). Indexed for fast "list proxies of X"
            // lookups.
            ("videos.proxy_of", "ALTER TABLE videos ADD COLUMN proxy_of TEXT"),
            ("videos.proxy_confidence", "ALTER TABLE videos ADD COLUMN proxy_confidence REAL"),
            ("videos.proxy_auto_detected", "ALTER TABLE videos ADD COLUMN proxy_auto_detected INTEGER DEFAULT 0"),
            ("idx_videos_proxy_of", "CREATE INDEX IF NOT EXISTS idx_videos_proxy_of ON videos(proxy_of)"),
            // Junction table for the proxy ↔ master many-to-many
            // relationship. Each row links one proxy video to one
            // master video; a proxy can show up under multiple masters
            // (and vice versa) which is needed for clusters of nearly-
            // identical processed variants that all share the same
            // low-res preview.
            //
            // `videos.proxy_of` is kept as a denormalized "any master"
            // pointer to keep existing `WHERE proxy_of IS NULL` filters
            // cheap and to give the simple "is this row a proxy" check
            // a fast O(1) answer.
            ("proxy_links table", "CREATE TABLE IF NOT EXISTS proxy_links (
                master_id TEXT NOT NULL,
                proxy_id TEXT NOT NULL,
                confidence REAL,
                auto_detected INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(master_id, proxy_id),
                FOREIGN KEY(master_id) REFERENCES videos(id) ON DELETE CASCADE,
                FOREIGN KEY(proxy_id) REFERENCES videos(id) ON DELETE CASCADE
            )"),
            ("idx_proxy_links_proxy", "CREATE INDEX IF NOT EXISTS idx_proxy_links_proxy ON proxy_links(proxy_id)"),
            ("idx_proxy_links_master", "CREATE INDEX IF NOT EXISTS idx_proxy_links_master ON proxy_links(master_id)"),
            // Lightroom-style star rating + color label. Stored in a
            // separate table from `metadata` (machine-extracted) so user
            // marks remain visually and operationally distinct from
            // ffprobe data. Old catalogs gain the table on first open.
            ("video_user_marks table", "CREATE TABLE IF NOT EXISTS video_user_marks (
                video_id     TEXT PRIMARY KEY,
                rating       INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN 0 AND 5),
                color_label  TEXT NOT NULL DEFAULT '',
                updated_at   TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(video_id) REFERENCES videos(id) ON DELETE CASCADE
            )"),
            ("idx_video_user_marks_rating", "CREATE INDEX IF NOT EXISTS idx_video_user_marks_rating ON video_user_marks(rating)"),
            ("idx_video_user_marks_color",  "CREATE INDEX IF NOT EXISTS idx_video_user_marks_color ON video_user_marks(color_label)"),
            // Photo-EXIF columns sourced from embedded XMP packets. These
            // are NULL on older catalogs and on videos that don't carry
            // XMP; populated by xmp::read_xmp during indexing.
            ("metadata.iso",              "ALTER TABLE metadata ADD COLUMN iso INTEGER"),
            ("metadata.aperture",         "ALTER TABLE metadata ADD COLUMN aperture REAL"),
            ("metadata.exposure_time_s",  "ALTER TABLE metadata ADD COLUMN exposure_time_s REAL"),
            ("metadata.focal_length_mm",  "ALTER TABLE metadata ADD COLUMN focal_length_mm REAL"),
            ("metadata.exposure_mode",    "ALTER TABLE metadata ADD COLUMN exposure_mode TEXT"),
            ("metadata.exposure_program", "ALTER TABLE metadata ADD COLUMN exposure_program TEXT"),
            ("metadata.white_balance",    "ALTER TABLE metadata ADD COLUMN white_balance TEXT"),
            // Color/HDR + timecode + slow-motion. NULL on older catalogs until
            // re-indexed; hdr keeps its 0 default, recomputed from color_transfer.
            ("metadata.color_transfer",   "ALTER TABLE metadata ADD COLUMN color_transfer TEXT"),
            ("metadata.color_primaries",  "ALTER TABLE metadata ADD COLUMN color_primaries TEXT"),
            ("metadata.dynamic_range",    "ALTER TABLE metadata ADD COLUMN dynamic_range TEXT"),
            ("metadata.bit_depth",        "ALTER TABLE metadata ADD COLUMN bit_depth INTEGER"),
            ("metadata.spatial",          "ALTER TABLE metadata ADD COLUMN spatial INTEGER DEFAULT 0"),
            ("metadata.projection",       "ALTER TABLE metadata ADD COLUMN projection TEXT"),
            ("metadata.gps_track",        "ALTER TABLE metadata ADD COLUMN gps_track TEXT"),
            ("metadata.gps_track_distance_m", "ALTER TABLE metadata ADD COLUMN gps_track_distance_m REAL"),
            ("metadata.audio_bit_depth",  "ALTER TABLE metadata ADD COLUMN audio_bit_depth INTEGER"),
            ("metadata.audio_language",   "ALTER TABLE metadata ADD COLUMN audio_language TEXT"),
            ("metadata.audio_track_count","ALTER TABLE metadata ADD COLUMN audio_track_count INTEGER"),
            ("metadata.capture_fps",      "ALTER TABLE metadata ADD COLUMN capture_fps REAL"),
            ("metadata.timecode_start",   "ALTER TABLE metadata ADD COLUMN timecode_start TEXT"),
            ("idx_metadata_iso",          "CREATE INDEX IF NOT EXISTS idx_metadata_iso ON metadata(iso)"),
            ("idx_metadata_aperture",     "CREATE INDEX IF NOT EXISTS idx_metadata_aperture ON metadata(aperture)"),
            ("idx_metadata_exposure_time","CREATE INDEX IF NOT EXISTS idx_metadata_exposure_time ON metadata(exposure_time_s)"),
            ("idx_metadata_focal_length", "CREATE INDEX IF NOT EXISTS idx_metadata_focal_length ON metadata(focal_length_mm)"),
            // Runtime sensor-resolution cache. Populated by
            // sensor_cache.rs when the indexer encounters a
            // camera_model not present in the built-in
            // sensor_resolutions.json. `native_resolutions` is a JSON
            // array of [w, h] pairs (NULL = "we asked the upstream
            // source and got nothing"). `source` records what produced
            // the entry ("wikidata", "user", "pending") so we can
            // refetch selectively in the future. `fetched_at` is unix
            // seconds; entries expire per the TTLs in sensor_cache.rs.
            ("camera_sensor_cache table", "CREATE TABLE IF NOT EXISTS camera_sensor_cache (
                camera_key TEXT PRIMARY KEY,
                native_resolutions TEXT,
                fetched_at INTEGER NOT NULL,
                source TEXT NOT NULL
            )"),
            // Memory of tags ReelVault auto-applied to each video.
            // We never auto-apply the same (video_id, tag_name) twice —
            // which means a user who removes an auto-applied tag keeps
            // it removed even when the same heuristic re-fires on a
            // later scan. `source` records which feature added the row
            // (e.g. "timelapse_heuristic"); `applied_at` is unix
            // seconds. Composite primary key gives the idempotency
            // and a fast existence check.
            ("auto_tag_history table", "CREATE TABLE IF NOT EXISTS auto_tag_history (
                video_id TEXT NOT NULL,
                tag_name TEXT NOT NULL,
                applied_at INTEGER NOT NULL,
                source TEXT NOT NULL,
                PRIMARY KEY (video_id, tag_name),
                FOREIGN KEY(video_id) REFERENCES videos(id) ON DELETE CASCADE
            )"),
            // Devices that completed the one-time LAN pairing handshake. We
            // store only the SHA-256 of the bearer token, never the token
            // itself. `last_seen` is bumped on each authenticated request.
            ("paired_devices table", "CREATE TABLE IF NOT EXISTS paired_devices (
                token_hash TEXT PRIMARY KEY,
                device_name TEXT NOT NULL,
                paired_at INTEGER NOT NULL,
                last_seen INTEGER NOT NULL
            )"),
            // Backend-specific source identity (docs/IOS_CORE_PORT.md D6). NULL
            // on desktop rows, which are implicitly `kind=path` with identity =
            // the `path` column. On iOS, on-device rows set
            // source_kind IN ('photo','bookmark') and source_id to the
            // PHAsset.localIdentifier / base64 bookmark; `path` still holds a
            // synthetic unique string (e.g. `photos://<localIdentifier>`) so the
            // UNIQUE constraint and all path-keyed queries keep working.
            ("videos.source_kind", "ALTER TABLE videos ADD COLUMN source_kind TEXT"),
            ("videos.source_id",   "ALTER TABLE videos ADD COLUMN source_id TEXT"),
            // Cached audio loudness-over-time series for the detail view's volume
            // graph (little-endian f32 samples, 0..1). Computing it is a full-file
            // audio decode via ffmpeg — far too slow to redo on every detail open
            // over a networked library — so the first request caches the blob here
            // and later opens read it back. NULL = not yet computed; an empty blob
            // = computed and the video has no usable audio (don't recompute).
            ("metadata.audio_loudness", "ALTER TABLE metadata ADD COLUMN audio_loudness BLOB"),
            // GoPro GPMF inertial data: accelerometer and gyroscope magnitude series.
            // Each is a little-endian f32 array of 480 points downsampled from the
            // full telemetry stream. NULL when no GPMF or no ACCL/GYRO stream.
            ("metadata.accel_magnitude", "ALTER TABLE metadata ADD COLUMN accel_magnitude BLOB"),
            ("metadata.gyro_magnitude",  "ALTER TABLE metadata ADD COLUMN gyro_magnitude BLOB"),
            // IPTC Core / Editorial metadata from the XMP packet (Dublin Core +
            // Photoshop namespaces). description, creator, rights, headline are
            // single strings; keywords is a JSON array of strings extracted from
            // dc:subject.
            ("metadata.description",    "ALTER TABLE metadata ADD COLUMN description TEXT"),
            ("metadata.creator",        "ALTER TABLE metadata ADD COLUMN creator TEXT"),
            ("metadata.rights",         "ALTER TABLE metadata ADD COLUMN rights TEXT"),
            ("metadata.keywords",       "ALTER TABLE metadata ADD COLUMN keywords TEXT"),
            ("metadata.headline",       "ALTER TABLE metadata ADD COLUMN headline TEXT"),
            // Chapter and subtitle track metadata. chapter_count is the number of
            // chapters (0 when none); chapters_json is a JSON array of
            // {title, start_ms, end_ms} objects (empty when none). subtitle_tracks
            // is the count of subtitle streams (0 when none).
            ("metadata.chapter_count",  "ALTER TABLE metadata ADD COLUMN chapter_count INTEGER DEFAULT 0"),
            ("metadata.chapters_json",  "ALTER TABLE metadata ADD COLUMN chapters_json TEXT"),
            ("metadata.subtitle_tracks", "ALTER TABLE metadata ADD COLUMN subtitle_tracks INTEGER DEFAULT 0"),
            // Dolby Vision profile number (0–9), or NULL when not present.
            ("metadata.dolby_vision_profile", "ALTER TABLE metadata ADD COLUMN dolby_vision_profile INTEGER"),
            // Sony Professional XML sidecar metadata: clip name, scene/take for
            // production tracking, ND filter position, iris F-number, and LUT name.
            ("metadata.production_scene",  "ALTER TABLE metadata ADD COLUMN production_scene TEXT"),
            ("metadata.production_take",   "ALTER TABLE metadata ADD COLUMN production_take TEXT"),
            ("metadata.nd_filter",         "ALTER TABLE metadata ADD COLUMN nd_filter TEXT"),
            ("metadata.iris_f_number",     "ALTER TABLE metadata ADD COLUMN iris_f_number REAL"),
            ("metadata.lut_name",          "ALTER TABLE metadata ADD COLUMN lut_name TEXT"),
            // Extended 360° / spatial audio parameters: initial viewer orientation
            // (heading/pitch/roll), stereo mode (top-bottom, left-right, mono), and
            // ambisonics channel ordering convention.
            ("metadata.spatial_initial_heading", "ALTER TABLE metadata ADD COLUMN spatial_initial_heading REAL"),
            ("metadata.spatial_initial_pitch",   "ALTER TABLE metadata ADD COLUMN spatial_initial_pitch REAL"),
            ("metadata.spatial_initial_roll",    "ALTER TABLE metadata ADD COLUMN spatial_initial_roll REAL"),
            ("metadata.stereo_mode",             "ALTER TABLE metadata ADD COLUMN stereo_mode TEXT"),
            ("metadata.ambisonics_channel_order", "ALTER TABLE metadata ADD COLUMN ambisonics_channel_order TEXT"),
            // Multi-location tracking: one logical video may exist as copies in
            // multiple watched directories. `video_locations` records every
            // filesystem path for a video_id; tags/metadata/collections are
            // preserved when a file is added at a new location or removed from one.
            ("video_locations table", "CREATE TABLE IF NOT EXISTS video_locations (
                id TEXT PRIMARY KEY,
                video_id TEXT NOT NULL,
                path TEXT UNIQUE NOT NULL,
                filename TEXT NOT NULL,
                file_size_bytes INTEGER,
                is_online INTEGER NOT NULL DEFAULT 1,
                indexed_at INTEGER NOT NULL DEFAULT 0,
                FOREIGN KEY(video_id) REFERENCES videos(id) ON DELETE CASCADE
            )"),
            ("idx_video_locations_video_id", "CREATE INDEX IF NOT EXISTS idx_video_locations_video_id ON video_locations(video_id)"),
            ("idx_video_locations_filename_size", "CREATE INDEX IF NOT EXISTS idx_video_locations_filename_size ON video_locations(filename, file_size_bytes)"),
            // ── Catalog Sync (Phase 0-5) ──────────────────────────────────────
            // Sparse blake3 hash for content-based identity across peers.
            ("videos.content_hash", "ALTER TABLE videos ADD COLUMN content_hash TEXT"),
            ("idx_videos_content_hash", "CREATE INDEX IF NOT EXISTS idx_videos_content_hash ON videos(content_hash)"),
            // origin_hash: the content_hash of the canonical original this row was
            // derived from (NULL on originals; set by ingest_synced on derived copies).
            ("videos.origin_hash", "ALTER TABLE videos ADD COLUMN origin_hash TEXT"),
            // is_derived = 1 when this row is a derived/downscaled copy imported from
            // a peer; 0 for all originals.
            ("videos.is_derived", "ALTER TABLE videos ADD COLUMN is_derived INTEGER NOT NULL DEFAULT 0"),
            // deleted_at: Unix milliseconds when this video was soft-deleted
            // (tombstone). NULL means the video is live.
            ("videos.deleted_at", "ALTER TABLE videos ADD COLUMN deleted_at INTEGER"),
            // marks_rev: monotonic counter bumped by triggers whenever any of the
            // user-editable marks (tags, collections, rating, color, notes) change.
            // Lets the sync engine detect mark-only changes without diffing every field.
            ("videos.marks_rev", "ALTER TABLE videos ADD COLUMN marks_rev INTEGER NOT NULL DEFAULT 0"),
            // sync_links: remembers which local video corresponds to which remote
            // video on a given peer, to avoid duplicate downloads on re-sync.
            ("sync_links table", "CREATE TABLE IF NOT EXISTS sync_links (
  id TEXT PRIMARY KEY,
  local_video_id TEXT NOT NULL,
  peer_key TEXT NOT NULL,
  remote_video_id TEXT NOT NULL,
  origin_hash TEXT,
  is_derived INTEGER NOT NULL DEFAULT 0,
  derived_height INTEGER,
  last_synced_ms INTEGER NOT NULL,
  local_rev_at_sync INTEGER NOT NULL DEFAULT 0,
  remote_rev_at_sync INTEGER NOT NULL DEFAULT 0,
  UNIQUE(peer_key, remote_video_id),
  UNIQUE(local_video_id, peer_key)
)"),
            ("idx_sync_links_origin", "CREATE INDEX IF NOT EXISTS idx_sync_links_origin ON sync_links(origin_hash)"),
            ("idx_sync_links_peer", "CREATE INDEX IF NOT EXISTS idx_sync_links_peer ON sync_links(peer_key)"),
            // sync_profiles: saved sync configurations (push/pull/mirror, peer, filter).
            ("sync_profiles table", "CREATE TABLE IF NOT EXISTS sync_profiles (
  id TEXT PRIMARY KEY,
  name TEXT,
  peer_key TEXT,
  direction TEXT,
  filter_json TEXT,
  target_height INTEGER DEFAULT 1080,
  collection_resolutions TEXT,
  device_label TEXT,
  last_run_ms INTEGER,
  created_ms INTEGER,
  updated_ms INTEGER
)"),
            // sync_runs: one row per sync execution.
            ("sync_runs table", "CREATE TABLE IF NOT EXISTS sync_runs (
  id TEXT PRIMARY KEY,
  profile_id TEXT,
  peer_key TEXT,
  direction TEXT,
  started_ms INTEGER,
  finished_ms INTEGER,
  state TEXT,
  total INTEGER DEFAULT 0,
  completed INTEGER DEFAULT 0,
  failed INTEGER DEFAULT 0,
  conflicts INTEGER DEFAULT 0
)"),
            // sync_run_items: per-video progress within a sync run.
            ("sync_run_items table", "CREATE TABLE IF NOT EXISTS sync_run_items (
  run_id TEXT,
  source_video_id TEXT,
  action TEXT,
  status TEXT,
  content_hash TEXT,
  bytes_done INTEGER DEFAULT 0,
  last_error TEXT,
  PRIMARY KEY(run_id, source_video_id)
)"),
            // marks_rev triggers: bump marks_rev whenever user-editable marks change.
            ("marks_rev trigger: video_tags insert", "CREATE TRIGGER IF NOT EXISTS trg_marks_rev_video_tags_ins
  AFTER INSERT ON video_tags BEGIN
    UPDATE videos SET marks_rev = marks_rev + 1 WHERE id = NEW.video_id;
  END"),
            ("marks_rev trigger: video_tags delete", "CREATE TRIGGER IF NOT EXISTS trg_marks_rev_video_tags_del
  AFTER DELETE ON video_tags BEGIN
    UPDATE videos SET marks_rev = marks_rev + 1 WHERE id = OLD.video_id;
  END"),
            ("marks_rev trigger: video_user_marks insert", "CREATE TRIGGER IF NOT EXISTS trg_marks_rev_marks_ins
  AFTER INSERT ON video_user_marks BEGIN
    UPDATE videos SET marks_rev = marks_rev + 1 WHERE id = NEW.video_id;
  END"),
            ("marks_rev trigger: video_user_marks update", "CREATE TRIGGER IF NOT EXISTS trg_marks_rev_marks_upd
  AFTER UPDATE ON video_user_marks BEGIN
    UPDATE videos SET marks_rev = marks_rev + 1 WHERE id = NEW.video_id;
  END"),
            ("marks_rev trigger: video_notes insert", "CREATE TRIGGER IF NOT EXISTS trg_marks_rev_notes_ins
  AFTER INSERT ON video_notes BEGIN
    UPDATE videos SET marks_rev = marks_rev + 1 WHERE id = NEW.video_id;
  END"),
            ("marks_rev trigger: video_notes update", "CREATE TRIGGER IF NOT EXISTS trg_marks_rev_notes_upd
  AFTER UPDATE ON video_notes BEGIN
    UPDATE videos SET marks_rev = marks_rev + 1 WHERE id = NEW.video_id;
  END"),
            ("marks_rev trigger: collection_members insert", "CREATE TRIGGER IF NOT EXISTS trg_marks_rev_colmem_ins
  AFTER INSERT ON collection_members BEGIN
    UPDATE videos SET marks_rev = marks_rev + 1 WHERE id = NEW.video_id;
  END"),
            ("marks_rev trigger: collection_members delete", "CREATE TRIGGER IF NOT EXISTS trg_marks_rev_colmem_del
  AFTER DELETE ON collection_members BEGIN
    UPDATE videos SET marks_rev = marks_rev + 1 WHERE id = OLD.video_id;
  END"),
        ]
    }

    /// Schema setup + migrations on an already-open [`Connection`]. Used both
    /// by [`Database::set_path`] (where we need this to run before swapping
    /// paths) and by [`Database::initialize`].
    fn initialize_conn(conn: &Connection) -> Result<()> {
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        let _ = conn.pragma_update(None, "foreign_keys", "ON");

        let backfills: &[(&str, &str)] = &[
            // Backfill: for catalogs whose single-column relation
            // pre-dates the junction table, mirror every (proxy,
            // master) pair into proxy_links. INSERT OR IGNORE keeps
            // this idempotent across re-runs of `initialize`.
            ("proxy_links backfill", "INSERT OR IGNORE INTO proxy_links (master_id, proxy_id, confidence, auto_detected)
                SELECT proxy_of, id, proxy_confidence, COALESCE(proxy_auto_detected, 0)
                FROM videos
                WHERE proxy_of IS NOT NULL"),
            // Backfill: mirror every existing videos row into video_locations so
            // the new lookup path works for pre-existing catalog entries. The
            // synthetic id (`<video_id>_p`) is stable across re-runs thanks to
            // INSERT OR IGNORE.
            ("video_locations backfill", "INSERT OR IGNORE INTO video_locations (id, video_id, path, filename, file_size_bytes, is_online, indexed_at)
                SELECT id || '_p', id, path, filename, COALESCE(file_size_bytes, 0), COALESCE(is_online, 1), COALESCE(indexed_at, 0)
                FROM videos"),
        ];

        // One transaction: any failure rolls everything back and fails the
        // open, so a catalog is never left half-migrated.
        let fail = |what: &str, e: rusqlite::Error| {
            ReelVaultError::DatabaseError(format!("Migration failed ({}): {}", what, e))
        };
        // Fast path: an up-to-date catalog needs no write lock at all, so a
        // busy writer (e.g. a scan) can't block opening it.
        let peek: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|e| fail("read schema version", e))?;
        if peek == SCHEMA_VERSION {
            return Ok(());
        }
        // IMMEDIATE takes the write lock up front, and the version is re-read
        // inside it, so a concurrent opener can't also see an old version and
        // re-run the backfills.
        let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| fail("begin", e))?;
        let current: i64 = tx
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|e| fail("read schema version", e))?;
        if current > SCHEMA_VERSION {
            return Err(ReelVaultError::DatabaseError(format!(
                "Catalog schema version {} is newer than this build supports ({})",
                current, SCHEMA_VERSION
            )));
        }
        if current == SCHEMA_VERSION {
            return Ok(());
        }
        let apply_migrations = |migrations: &[(&str, &str)]| -> Result<()> {
            for (label, sql) in migrations {
                match tx.execute(sql, []) {
                    Ok(_) => {}
                    // SQLite has no ADD COLUMN IF NOT EXISTS.
                    Err(e) if e.to_string().contains("duplicate column") => {}
                    Err(e) => return Err(fail(label, e)),
                }
            }
            Ok(())
        };
        if current < 1 {
            tx.execute_batch(include_str!("../schema.sql"))
                .map_err(|e| fail("schema.sql", e))?;
            apply_migrations(Self::v1_migrations())?;
        }
        if current < 2 {
            // Whole-table backfills: run once, not on every open.
            for (label, sql) in backfills {
                tx.execute(sql, []).map_err(|e| fail(label, e))?;
            }
        }
        if current < 3 {
            // `path` and `hash` are UNIQUE, so SQLite already keeps an
            // autoindex for each; the explicit indexes were pure write cost.
            // `idx_videos_rep` covers every column of REPRESENTATIVE_FILTER's
            // outer test so the grid / facet counts scan a narrow index
            // instead of the wide `videos` rows.
            tx.execute_batch(
                "DROP INDEX IF EXISTS idx_videos_path; DROP INDEX IF EXISTS idx_videos_hash;
                 CREATE INDEX IF NOT EXISTS idx_videos_rep
                   ON videos(proxy_of, deleted_at, group_id, id);",
            )
            .map_err(|e| fail("drop duplicate indexes", e))?;
        }
        if current < 4 {
            tx.execute("ALTER TABLE metadata ADD COLUMN icc_profile_name TEXT", [])
                .map_err(|e| fail("metadata.icc_profile_name", e))?;
        }
        if current < 5 {
            // Catalogs created after #2607 already received these via v1.
            apply_migrations(&[
                (
                    "metadata.production_reel",
                    "ALTER TABLE metadata ADD COLUMN production_reel TEXT",
                ),
                (
                    "metadata.production_shot",
                    "ALTER TABLE metadata ADD COLUMN production_shot TEXT",
                ),
            ])?;
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(|e| fail("user_version", e))?;
        tx.commit().map_err(|e| fail("commit", e))?;
        tracing::info!("Catalog schema migrated from v{} to v{}", current, SCHEMA_VERSION);
        Ok(())
    }

    // ----- Device pairing (LAN auth) -----

    /// Record a paired device, storing only the token hash.
    pub fn add_paired_device(&self, token_hash: &str, device_name: &str) -> Result<()> {
        let conn = self.get_connection()?;
        let now = now_secs();
        conn.execute(
            "INSERT OR REPLACE INTO paired_devices (token_hash, device_name, paired_at, last_seen)
             VALUES (?1, ?2, ?3, ?3)",
            params![token_hash, device_name, now],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        if let Ok(mut c) = self.paired.lock() {
            if c.loaded {
                c.hashes.insert(token_hash.to_string());
            }
        }
        Ok(())
    }

    fn reset_paired_cache(&self) {
        if let Ok(mut c) = self.paired.lock() {
            *c = PairedCache::default();
        }
    }

    /// True iff `token_hash` belongs to a paired device. Answered from memory
    /// (loaded from SQLite with a read the first time, or after the catalog
    /// changes) — no SQLite write on this path. `last_seen` is recorded in
    /// memory and written by [`Database::flush_last_seen`]. Returns `Err` when
    /// the database can't be read, so callers can answer UNAVAILABLE rather than
    /// "not paired".
    pub fn is_paired_token(&self, token_hash: &str) -> Result<bool> {
        let mut c = self
            .paired
            .lock()
            .map_err(|_| ReelVaultError::DatabaseError("paired cache poisoned".to_string()))?;
        if !c.loaded {
            let conn = self.get_connection()?;
            let mut stmt = conn
                .prepare("SELECT token_hash FROM paired_devices")
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            let mut set = HashSet::new();
            for r in rows {
                set.insert(r.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?);
            }
            c.hashes = set;
            c.loaded = true;
        }
        if c.hashes.contains(token_hash) {
            c.seen.insert(token_hash.to_string());
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Write the `last_seen` of every token used since the last flush. Meant to
    /// run every few minutes off the request path.
    pub fn flush_last_seen(&self) -> Result<usize> {
        let seen: Vec<String> = {
            let mut c = self
                .paired
                .lock()
                .map_err(|_| ReelVaultError::DatabaseError("paired cache poisoned".to_string()))?;
            c.seen.drain().collect()
        };
        if seen.is_empty() {
            return Ok(0);
        }
        let conn = self.get_connection()?;
        let now = now_secs();
        for h in &seen {
            conn.execute(
                "UPDATE paired_devices SET last_seen = ?2 WHERE token_hash = ?1",
                params![h, now],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }
        Ok(seen.len())
    }

    /// List paired devices as `(device_name, paired_at, last_seen)`.
    pub fn list_paired_devices(&self) -> Result<Vec<(String, i64, i64)>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare("SELECT device_name, paired_at, last_seen FROM paired_devices ORDER BY last_seen DESC")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Revoke a paired device by token hash. Returns true if one was removed.
    pub fn revoke_paired_device(&self, token_hash: &str) -> Result<bool> {
        let conn = self.get_connection()?;
        let n = conn
            .execute(
                "DELETE FROM paired_devices WHERE token_hash = ?1",
                params![token_hash],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        if let Ok(mut c) = self.paired.lock() {
            c.hashes.remove(token_hash);
            c.seen.remove(token_hash);
        }
        Ok(n > 0)
    }

    pub fn get_connection(&self) -> Result<PooledConnection> {
        let pool = self
            .pool
            .read()
            .map_err(|_| ReelVaultError::DatabaseError("Database pool lock poisoned".to_string()))?
            .clone()
            .ok_or_else(|| {
                ReelVaultError::DatabaseError("No catalog is currently open".to_string())
            })?;
        pool.get()
    }

    // VIDEO OPERATIONS

    pub fn add_video(
        &self,
        path: &str,
        filename: &str,
        volume_id: Option<&str>,
        hash: Option<&str>,
        file_size_bytes: Option<i64>,
    ) -> Result<String> {
        let conn = self.get_connection()?;
        let video_id = Uuid::new_v4().to_string();
        let now = now_ms();

        conn.execute(
            "INSERT INTO videos (id, path, filename, volume_id, hash, file_size_bytes, indexed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                &video_id,
                path,
                filename,
                volume_id,
                hash,
                file_size_bytes,
                now
            ],
        )
        .map_err(|e| {
            if e.to_string().contains("UNIQUE constraint failed") {
                ReelVaultError::DuplicateEntry("Video already exists".to_string())
            } else {
                ReelVaultError::DatabaseError(e.to_string())
            }
        })?;

        Ok(video_id)
    }

    /// Refresh the cached on-disk size for an existing video row, and
    /// re-assert that it's online (a file we just re-read is clearly
    /// present). Called on re-index so the watcher's poll-fallback — which
    /// re-queues any file whose stored `file_size_bytes` differs from the
    /// size on disk — converges instead of looping forever after an
    /// off-FSEvents write (e.g. embedding XMP grows the file).
    pub fn update_video_file_size(&self, video_id: &str, file_size_bytes: i64) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "UPDATE videos SET file_size_bytes = ?, is_online = 1 WHERE id = ?",
            params![file_size_bytes, video_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    // ----- Multi-location tracking -----

    /// Look up a `video_locations` row by its exact filesystem path.
    /// Returns `None` when this path has never been recorded as a location.
    pub fn get_location_by_path(&self, path: &str) -> Result<Option<VideoLocation>> {
        let conn = self.get_connection()?;
        let result = conn
            .query_row(
                "SELECT id, video_id, path, filename, file_size_bytes, is_online, indexed_at \
                 FROM video_locations WHERE path = ?",
                [path],
                |row| {
                    Ok(VideoLocation {
                        id: row.get(0)?,
                        video_id: row.get(1)?,
                        path: row.get(2)?,
                        filename: row.get(3)?,
                        file_size_bytes: row.get(4)?,
                        is_online: row.get::<_, i64>(5)? != 0,
                        indexed_at: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(result)
    }

    /// Record a new filesystem location for an existing video. Generates a UUID
    /// for the location row. Uses `INSERT OR IGNORE` so calling it twice for the
    /// same path is safe (idempotent). Returns the location id.
    pub fn add_video_location(
        &self,
        video_id: &str,
        path: &str,
        filename: &str,
        file_size: Option<i64>,
    ) -> Result<String> {
        let conn = self.get_connection()?;
        let loc_id = Uuid::new_v4().to_string();
        let now = now_ms();
        conn.execute(
            "INSERT OR IGNORE INTO video_locations (id, video_id, path, filename, file_size_bytes, is_online, indexed_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
            params![loc_id, video_id, path, filename, file_size, now],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        // If the INSERT was ignored (row already existed), return its actual id.
        let actual_id: String = conn
            .query_row(
                "SELECT id FROM video_locations WHERE path = ?",
                [path],
                |row| row.get(0),
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(actual_id)
    }

    /// Update the recorded file size for a location row and mark it online.
    pub fn update_location_size(&self, location_id: &str, file_size: i64) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "UPDATE video_locations SET file_size_bytes = ?, is_online = 1 WHERE id = ?",
            params![file_size, location_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    /// Find the `video_id` of an existing catalog entry that has a location with
    /// `filename` and `file_size_bytes` equal to the given values, excluding
    /// `exclude_path`. Prefers online locations. Returns the first match or None.
    ///
    /// Used to detect copies: a new file whose name + size match an already-
    /// catalogued location is almost certainly the same content, so we record
    /// it as a second location for that video rather than a new one.
    pub fn find_location_by_filename_size(
        &self,
        filename: &str,
        file_size: i64,
        exclude_path: &str,
    ) -> Result<Option<String>> {
        let conn = self.get_connection()?;
        let result = conn
            .query_row(
                "SELECT vl.video_id FROM video_locations vl \
                 JOIN videos v ON v.id = vl.video_id AND v.deleted_at IS NULL \
                 WHERE vl.filename = ?1 AND vl.file_size_bytes = ?2 AND vl.path != ?3 \
                 ORDER BY vl.is_online DESC \
                 LIMIT 1",
                params![filename, file_size, exclude_path],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(result)
    }

    /// All `(video_id, path)` pairs of live videos with a location matching
    /// `filename` + `file_size`, excluding `exclude_path`. Online first.
    /// Candidates only: callers must verify content before merging.
    pub fn find_locations_by_filename_size(
        &self,
        filename: &str,
        file_size: i64,
        exclude_path: &str,
    ) -> Result<Vec<(String, String)>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT vl.video_id, vl.path FROM video_locations vl \
                 JOIN videos v ON v.id = vl.video_id AND v.deleted_at IS NULL \
                 WHERE vl.filename = ?1 AND vl.file_size_bytes = ?2 AND vl.path != ?3 \
                 ORDER BY vl.is_online DESC",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map(params![filename, file_size, exclude_path], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?);
        }
        Ok(out)
    }

    /// The stored sparse content hash of a video, if computed.
    pub fn get_content_hash(&self, video_id: &str) -> Result<Option<String>> {
        let conn = self.get_connection()?;
        let r: Option<Option<String>> = conn
            .query_row(
                "SELECT content_hash FROM videos WHERE id = ?1",
                params![video_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(r.flatten())
    }

    /// Mark the location at `path` offline, then update `videos.is_online` and
    /// the canonical path accordingly.
    ///
    /// Returns `Ok(Some((video_id, fully_offline)))` where `fully_offline` is
    /// `true` when no other location for the same video is still online.
    /// Returns `Ok(None)` if `path` wasn't recorded as a location.
    pub fn mark_location_offline(&self, path: &str) -> Result<Option<(String, bool)>> {
        let conn = self.get_connection()?;
        // Find the location row.
        let loc: Option<(String, String)> = conn
            .query_row(
                "SELECT id, video_id FROM video_locations WHERE path = ?",
                [path],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let Some((loc_id, video_id)) = loc else {
            return Ok(None);
        };

        // Mark this location offline.
        conn.execute(
            "UPDATE video_locations SET is_online = 0 WHERE id = ?",
            params![loc_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        // Check whether any other location for this video is still online.
        let still_online: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM video_locations WHERE video_id = ? AND is_online = 1)",
                [&video_id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        if still_online {
            self.refresh_canonical_path(&video_id)?;
        } else {
            conn.execute(
                "UPDATE videos SET is_online = 0 WHERE id = ?",
                params![video_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        Ok(Some((video_id, !still_online)))
    }

    /// Update `videos.path` and `videos.filename` to reflect the most-recently-
    /// indexed online location for the given video. Called when one location goes
    /// offline but others survive, so the canonical path always points to a
    /// reachable file.
    pub fn refresh_canonical_path(&self, video_id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        let best: Option<String> = conn
            .query_row(
                "SELECT path FROM video_locations \
                 WHERE video_id = ?1 AND is_online = 1 \
                 ORDER BY indexed_at DESC \
                 LIMIT 1",
                [video_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        if let Some(path) = best {
            let filename = std::path::Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            conn.execute(
                "UPDATE videos SET path = ?1, filename = ?2, is_online = 1 WHERE id = ?3",
                params![path, filename, video_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }
        Ok(())
    }

    /// Location-aware offline sweep. Marks `video_locations` rows offline when
    /// their path is under `dir`, was online, and is not in `present`. When a
    /// video loses its last online location the `videos` row is also marked
    /// offline; when some locations remain the canonical path is refreshed.
    ///
    /// Returns `(video_id, fully_offline)` pairs for every location that
    /// transitioned offline. Keeps the old [`mark_missing_offline`] function
    /// alongside this one for backward compatibility with callers that don't
    /// need location-awareness.
    pub fn mark_missing_locations_offline(
        &self,
        dir: &std::path::Path,
        recursive: bool,
        present: &std::collections::HashSet<std::path::PathBuf>,
    ) -> Result<Vec<(String, bool)>> {
        let conn = self.get_connection()?;

        // Build the LIKE pattern for the directory (same escaping as mark_missing_offline).
        let mut prefix = dir.to_string_lossy().to_string();
        if !prefix.ends_with(std::path::MAIN_SEPARATOR) {
            prefix.push(std::path::MAIN_SEPARATOR);
        }
        let mut like = String::with_capacity(prefix.len() + 1);
        for ch in prefix.chars() {
            if matches!(ch, '\\' | '%' | '_') {
                like.push('\\');
            }
            like.push(ch);
        }
        like.push('%');

        // Collect candidates: online locations under this directory.
        let candidates: Vec<(String, String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT id, video_id, path FROM video_locations \
                     WHERE is_online = 1 AND path LIKE ?1 ESCAPE '\\'",
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            let rows = stmt
                .query_map(params![like], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            rows.filter_map(|r| r.ok()).collect()
        };

        let mut results: Vec<(String, bool)> = Vec::new();
        for (loc_id, video_id, path) in candidates {
            let p = std::path::PathBuf::from(&path);
            let in_scope = if recursive {
                true
            } else {
                p.parent().map(|par| par == dir).unwrap_or(false)
            };
            if !in_scope || present.contains(&p) {
                continue;
            }
            // Mark this location offline.
            conn.execute(
                "UPDATE video_locations SET is_online = 0 WHERE id = ?",
                params![loc_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

            // Check whether any other location for this video is still online.
            let still_online: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM video_locations WHERE video_id = ? AND is_online = 1)",
                    [&video_id],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

            if still_online {
                self.refresh_canonical_path(&video_id)?;
            } else {
                conn.execute(
                    "UPDATE videos SET is_online = 0 WHERE id = ?",
                    params![video_id],
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            }

            results.push((video_id, !still_online));
        }

        Ok(results)
    }

    /// Soft-delete (`is_online = 0`) every currently-online video under `dir`
    /// whose path was NOT seen in `present`. With `recursive == false` only
    /// direct children of `dir` are considered, matching a non-recursive scan.
    /// Returns the ids that flipped offline. Called at the end of a scan so
    /// entries whose files were moved, renamed, or unmounted since the last
    /// index get flagged offline instead of silently failing on playback.
    pub fn mark_missing_offline(
        &self,
        dir: &std::path::Path,
        recursive: bool,
        present: &std::collections::HashSet<std::path::PathBuf>,
    ) -> Result<Vec<String>> {
        let conn = self.get_connection()?;

        // Restrict to the scanned subtree with a prefix match so we don't walk
        // the whole catalog; the path's own LIKE metacharacters are escaped,
        // and the exact direct-child vs descendant rule is applied in Rust.
        let mut prefix = dir.to_string_lossy().to_string();
        if !prefix.ends_with(std::path::MAIN_SEPARATOR) {
            prefix.push(std::path::MAIN_SEPARATOR);
        }
        let mut like = String::with_capacity(prefix.len() + 1);
        for ch in prefix.chars() {
            if matches!(ch, '\\' | '%' | '_') {
                like.push('\\');
            }
            like.push(ch);
        }
        like.push('%');

        let candidates: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT id, path FROM videos \
                     WHERE is_online = 1 AND path LIKE ?1 ESCAPE '\\'",
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            let rows = stmt
                .query_map(params![like], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            rows.filter_map(|r| r.ok()).collect()
        };

        let mut offlined = Vec::new();
        for (id, path) in candidates {
            let p = std::path::PathBuf::from(&path);
            // A non-recursive scan only "saw" the directory's direct children,
            // so it must not retire deeper entries it never looked at.
            let in_scope = if recursive {
                true
            } else {
                p.parent().map(|par| par == dir).unwrap_or(false)
            };
            if in_scope && !present.contains(&p) {
                offlined.push(id);
            }
        }

        for id in &offlined {
            conn.execute("UPDATE videos SET is_online = 0 WHERE id = ?1", params![id])
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        Ok(offlined)
    }

    /// Record the backend source identity on a row (iOS ingest). `kind` is
    /// `'photo'` / `'bookmark'`; `source_id` is the PHAsset localIdentifier or
    /// bookmark. Desktop rows leave these NULL (implicit `path`).
    pub fn set_video_source(&self, video_id: &str, kind: &str, source_id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "UPDATE videos SET source_kind = ?1, source_id = ?2 WHERE id = ?3",
            params![kind, source_id, video_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    /// The [`crate::media_backend::MediaSource`] a video row should be read
    /// through: a Photos asset for iOS-ingested rows (`source_kind = 'photo'`),
    /// otherwise its filesystem path. Lets the on-demand thumbnail/metadata
    /// paths work for Photos-backed videos without a real file path.
    pub fn media_source_for(&self, video_id: &str) -> Result<crate::media_backend::MediaSource> {
        use crate::media_backend::MediaSource;
        let conn = self.get_connection()?;
        let row = conn
            .query_row(
                "SELECT path, source_kind, source_id FROM videos WHERE id = ?1",
                [video_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        match row {
            Some((_, Some(kind), Some(sid))) if kind == "photo" => Ok(MediaSource::PhotoAsset(sid)),
            // Files-app / security-scoped bookmark rows store the bookmark blob
            // hex-encoded in source_id; decode it back to bytes so the native
            // backend can re-resolve the scoped URL (Files ingest, D7).
            Some((_, Some(kind), Some(sid))) if kind == "bookmark" => {
                let bytes = hex::decode(&sid).map_err(|e| {
                    ReelVaultError::DatabaseError(format!("bad bookmark hex for {video_id}: {e}"))
                })?;
                Ok(MediaSource::Bookmark(bytes))
            }
            Some((path, _, _)) => Ok(MediaSource::Path(std::path::PathBuf::from(path))),
            None => Err(ReelVaultError::InternalError(format!("video {video_id} not found"))),
        }
    }

    pub fn get_video(&self, video_id: &str) -> Result<Option<VideoRecord>> {
        let conn = self.get_connection()?;

        let result = conn
            .query_row(
                "SELECT id, path, filename, volume_id, hash, file_size_bytes, indexed_at, is_online, is_derived
                 FROM videos WHERE id = ?",
                [video_id],
                |row| {
                    Ok(VideoRecord {
                        id: row.get(0)?,
                        path: row.get(1)?,
                        filename: row.get(2)?,
                        volume_id: row.get(3)?,
                        hash: row.get(4)?,
                        file_size_bytes: row.get(5)?,
                        indexed_at: row.get(6)?,
                        is_online: row.get(7)?,
                        is_derived: row.get::<_, i32>(8)? != 0,
                    })
                },
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(result)
    }

    pub fn get_video_frame_count(&self, video_id: &str) -> i64 {
        let conn = match self.get_connection() {
            Ok(c) => c,
            Err(_) => return 0,
        };
        conn.query_row(
            "SELECT COALESCE(frame_count, 0) FROM metadata WHERE video_id = ?",
            [video_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(0)
    }

    /// Snapshot of every known filesystem path → `(stored file size, is_online)`.
    /// Used by the watcher's poll fallback so each cycle costs one query instead
    /// of a per-file lookup across the whole library walk. A `None` size means
    /// the row has no recorded size.
    ///
    /// Sourced from `video_locations`, *not* `videos`: one logical video can live
    /// at several paths (copies detected by filename+size), and only one of them
    /// is mirrored into `videos.path`. Snapshotting `videos` alone made every
    /// secondary location look like a brand-new file on every poll cycle, so the
    /// watcher re-indexed — and re-post-indexed — them forever. `video_locations`
    /// holds a row for every path including the canonical one, so it is a strict
    /// superset.
    pub fn list_location_path_sizes(
        &self,
    ) -> Result<std::collections::HashMap<String, (Option<i64>, bool)>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare("SELECT path, file_size_bytes, is_online FROM video_locations")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let map = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, Option<i64>>(1)?, row.get::<_, i64>(2)? != 0),
                ))
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<std::collections::HashMap<_, _>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(map)
    }

    pub fn get_video_by_path(&self, path: &str) -> Result<Option<VideoRecord>> {
        let conn = self.get_connection()?;

        let result = conn
            .query_row(
                "SELECT id, path, filename, volume_id, hash, file_size_bytes, indexed_at, is_online, is_derived
                 FROM videos WHERE path = ?",
                [path],
                |row| {
                    Ok(VideoRecord {
                        id: row.get(0)?,
                        path: row.get(1)?,
                        filename: row.get(2)?,
                        volume_id: row.get(3)?,
                        hash: row.get(4)?,
                        file_size_bytes: row.get(5)?,
                        indexed_at: row.get(6)?,
                        is_online: row.get(7)?,
                        is_derived: row.get::<_, i32>(8)? != 0,
                    })
                },
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(result)
    }

    /// True if `path` has a video row WITH metadata stored. The iOS incremental
    /// ingest uses this (not bare row existence) so a row that was inserted but
    /// never got metadata — e.g. `store_metadata` failed after `add_video` — is
    /// re-ingested next time rather than skipped and left stranded.
    pub fn is_fully_indexed(&self, path: &str) -> Result<bool> {
        let conn = self.get_connection()?;
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM videos v JOIN metadata m ON m.video_id = v.id WHERE v.path = ?1 AND v.deleted_at IS NULL)",
                [path],
                |r| r.get(0),
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(exists)
    }

    pub fn list_videos(&self, limit: i64, offset: i64) -> Result<(Vec<VideoRecord>, i64)> {
        self.list_videos_sorted(limit, offset, "indexed_at", false)
    }

    /// List videos with sorting by a specified field.
    /// Accepts: name|filename, indexed_at|date_added, duration, size|size_bytes,
    /// resolution|width|height, fps, codec|codec_video, bitrate, camera|camera_model
    pub fn list_videos_sorted(
        &self,
        limit: i64,
        offset: i64,
        sort_by: &str,
        ascending: bool,
    ) -> Result<(Vec<VideoRecord>, i64)> {
        let conn = self.get_connection()?;

        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM videos WHERE deleted_at IS NULL", [], |row| row.get(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let direction = if ascending { "ASC" } else { "DESC" };
        // Whitelist sort columns to avoid SQL injection
        let order_by = match sort_by.to_lowercase().as_str() {
            "name" | "filename" => format!("v.filename {}", direction),
            "date_added" | "indexed_at" | "" => format!("v.indexed_at {}", direction),
            "duration" | "duration_ms" => format!("COALESCE(m.duration_ms, 0) {}", direction),
            "size" | "size_bytes" | "file_size_bytes" => format!("COALESCE(v.file_size_bytes, 0) {}", direction),
            "resolution" | "width" | "height" => {
                // Sort by total pixels
                format!("(COALESCE(m.width, 0) * COALESCE(m.height, 0)) {}", direction)
            }
            "fps" => format!("COALESCE(m.fps, 0) {}", direction),
            "codec" | "codec_video" => format!("COALESCE(m.codec_video, '') {}", direction),
            "bitrate" => format!("COALESCE(m.bitrate, 0) {}", direction),
            "camera" | "camera_model" => format!("COALESCE(m.camera_model, '') {}", direction),
            "lens" | "lens_model" => format!("COALESCE(m.lens_model, '') {}", direction),
            "creation_date" | "shot_date" => format!("COALESCE(m.creation_date, 0) {}", direction),
            "iso" => format!("COALESCE(m.iso, 0) {}", direction),
            "aperture" | "fnumber" => format!("COALESCE(m.aperture, 0) {}", direction),
            "exposure_time" | "exposure" | "shutter" => {
                format!("COALESCE(m.exposure_time_s, 0) {}", direction)
            }
            "focal_length" | "focal" => format!("COALESCE(m.focal_length_mm, 0) {}", direction),
            _ => format!("v.filename {}", direction),
        };

        let sql = format!(
            "SELECT v.id, v.path, v.filename, v.volume_id, v.hash, v.file_size_bytes, v.indexed_at, v.is_online, v.is_derived
             FROM videos v LEFT JOIN metadata m ON v.id = m.video_id
             WHERE v.deleted_at IS NULL
             ORDER BY {}, v.id LIMIT ? OFFSET ?",
            order_by
        );

        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let videos = stmt
            .query_map(params![limit, offset], |row| {
                Ok(VideoRecord {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    filename: row.get(2)?,
                    volume_id: row.get(3)?,
                    hash: row.get(4)?,
                    file_size_bytes: row.get(5)?,
                    indexed_at: row.get(6)?,
                    is_online: row.get(7)?,
                    is_derived: row.get::<_, i32>(8)? != 0,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok((videos, total))
    }

    pub fn delete_video(&self, video_id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        let now_ms = now_ms();
        conn.execute(
            "UPDATE videos SET deleted_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            rusqlite::params![now_ms, video_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    /// True when the video row exists and is soft-deleted.
    pub fn is_video_deleted(&self, video_id: &str) -> bool {
        self.get_connection()
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "SELECT deleted_at IS NOT NULL FROM videos WHERE id = ?1",
                    [video_id],
                    |r| r.get::<_, bool>(0),
                )
                .ok()
            })
            .unwrap_or(false)
    }

    /// Clear the soft-delete mark (e.g. a Photos asset restored from Recently
    /// Deleted that is being re-ingested).
    pub fn undelete_video(&self, video_id: &str) -> Result<bool> {
        let conn = self.get_connection()?;
        let n = conn
            .execute(
                "UPDATE videos SET deleted_at = NULL WHERE id = ?1 AND deleted_at IS NOT NULL",
                rusqlite::params![video_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(n > 0)
    }

    /// Soft-delete a video that was deleted on the sync source: marks it
    /// offline but keeps the catalog row so history and sync_links remain intact.
    pub fn soft_delete_synced_video(&self, video_id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute("UPDATE videos SET is_online = 0 WHERE id = ?1", rusqlite::params![video_id])
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    // TAG OPERATIONS

    pub fn create_tag(&self, name: &str, color: Option<&str>) -> Result<String> {
        let conn = self.get_connection()?;
        let tag_id = Uuid::new_v4().to_string();

        conn.execute(
            "INSERT INTO tags (id, name, color) VALUES (?, ?, ?)",
            params![&tag_id, name, color],
        )
        .map_err(|e| {
            if e.to_string().contains("UNIQUE constraint failed") {
                ReelVaultError::DuplicateEntry(format!("Tag '{}' already exists", name))
            } else {
                ReelVaultError::DatabaseError(e.to_string())
            }
        })?;

        Ok(tag_id)
    }

    pub fn get_tag(&self, tag_id: &str) -> Result<Option<TagRecord>> {
        let conn = self.get_connection()?;

        let result = conn
            .query_row(
                "SELECT id, name, color FROM tags WHERE id = ?",
                [tag_id],
                |row| {
                    Ok(TagRecord {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        color: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(result)
    }

    pub fn list_tags(&self) -> Result<Vec<TagRecord>> {
        let conn = self.get_connection()?;

        let mut stmt = conn
            .prepare("SELECT id, name, color FROM tags ORDER BY name")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let tags = stmt
            .query_map([], |row| {
                Ok(TagRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    color: row.get(2)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(tags)
    }

    pub fn delete_tag(&self, tag_id: &str) -> Result<()> {
        let conn = self.get_connection()?;

        conn.execute("DELETE FROM tags WHERE id = ?", [tag_id])
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(())
    }

    pub fn tag_video(&self, video_id: &str, tag_id: &str) -> Result<()> {
        let conn = self.get_connection()?;

        conn.execute(
            "INSERT OR IGNORE INTO video_tags (video_id, tag_id) VALUES (?, ?)",
            params![video_id, tag_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(())
    }

    /// Apply `tag_name` to `video_id`, but only once in the history of
    /// the catalog — even if the user later removes the tag manually,
    /// this method will *not* re-apply it on a subsequent scan.
    /// Returns `true` if the tag was applied now, `false` if the
    /// auto_tag_history already records a previous application.
    ///
    /// The tag itself is created lazily (with no colour) if it
    /// doesn't exist yet, so callers don't need to pre-provision
    /// "timelapse" / "auto-detected" / etc. tags.
    ///
    /// `source` is recorded on the history row so we can later filter
    /// or wipe auto-tags by feature (e.g. "if the timelapse heuristic
    /// improves and we want to retry, clear `source = 'timelapse_heuristic'`").
    pub fn auto_tag_if_unseen(
        &self,
        video_id: &str,
        tag_name: &str,
        source: &str,
    ) -> Result<bool> {
        let conn = self.get_connection()?;

        // Check history first — cheap PK lookup.
        let already: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM auto_tag_history WHERE video_id = ? AND tag_name = ?",
                params![video_id, tag_name],
                |r| r.get(0),
            )
            .ok();
        if already.is_some() {
            return Ok(false);
        }

        // Find-or-create the tag itself.
        let tag_id: String = match conn
            .query_row(
                "SELECT id FROM tags WHERE name = ?",
                [tag_name],
                |r| r.get::<_, String>(0),
            )
            .ok()
        {
            Some(id) => id,
            None => {
                let id = Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT OR IGNORE INTO tags (id, name, color) VALUES (?, ?, NULL)",
                    params![&id, tag_name],
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                // Re-query in case another worker raced and inserted first.
                conn.query_row(
                    "SELECT id FROM tags WHERE name = ?",
                    [tag_name],
                    |r| r.get::<_, String>(0),
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            }
        };

        // Apply tag + record history in one transaction.
        let now = now_secs();
        conn.execute(
            "INSERT OR IGNORE INTO video_tags (video_id, tag_id) VALUES (?, ?)",
            params![video_id, &tag_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        conn.execute(
            "INSERT OR IGNORE INTO auto_tag_history (video_id, tag_name, applied_at, source)
             VALUES (?, ?, ?, ?)",
            params![video_id, tag_name, now, source],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(true)
    }

    /// Tag every video in `video_ids` in ONE transaction: all or nothing.
    pub fn tag_videos(&self, tag_id: &str, video_ids: &[String]) -> Result<()> {
        let mut conn = self.get_connection()?;
        let tx = conn
            .transaction()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        {
            let mut stmt = tx
                .prepare_cached("INSERT OR IGNORE INTO video_tags (tag_id, video_id) VALUES (?, ?)")
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            for video_id in video_ids {
                stmt.execute(params![tag_id, video_id])
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            }
        }
        tx.commit()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))
    }

    /// Untag every video in `video_ids` in one transaction.
    pub fn untag_videos(&self, tag_id: &str, video_ids: &[String]) -> Result<()> {
        let mut conn = self.get_connection()?;
        let tx = conn
            .transaction()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        {
            let mut stmt = tx
                .prepare_cached("DELETE FROM video_tags WHERE tag_id = ? AND video_id = ?")
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            for video_id in video_ids {
                stmt.execute(params![tag_id, video_id])
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            }
        }
        tx.commit()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))
    }

    pub fn untag_video(&self, video_id: &str, tag_id: &str) -> Result<()> {
        let conn = self.get_connection()?;

        conn.execute(
            "DELETE FROM video_tags WHERE video_id = ? AND tag_id = ?",
            params![video_id, tag_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(())
    }

    /// Return the *names* of tags applied to a video (joined through video_tags).
    /// Used to populate the `tags` field on VideoSummary / VideoMetadata.
    pub fn get_video_tags(&self, video_id: &str) -> Result<Vec<String>> {
        let conn = self.get_connection()?;

        let mut stmt = conn
            .prepare(
                "SELECT t.name FROM video_tags vt
                 JOIN tags t ON t.id = vt.tag_id
                 WHERE vt.video_id = ?
                 ORDER BY t.name",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let tags = stmt
            .query_map([video_id], |row| row.get(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(tags)
    }

    /// Look up a tag by name (case-sensitive). Returns None if no such tag.
    pub fn get_tag_by_name(&self, name: &str) -> Result<Option<TagRecord>> {
        let conn = self.get_connection()?;
        let result = conn
            .query_row(
                "SELECT id, name, color FROM tags WHERE name = ?",
                [name],
                |row| {
                    Ok(TagRecord {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        color: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(result)
    }

    /// Count how many videos currently have the given tag.
    pub fn count_videos_for_tag(&self, tag_id: &str) -> Result<i64> {
        let conn = self.get_connection()?;
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM video_tags vt JOIN videos v ON v.id = vt.video_id \
                 WHERE vt.tag_id = ? AND v.deleted_at IS NULL",
                [tag_id],
                |row| row.get(0),
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(count)
    }

    // COLLECTION OPERATIONS

    pub fn create_collection(&self, name: &str, is_smart: bool, filter_json: Option<&str>) -> Result<String> {
        let conn = self.get_connection()?;
        let collection_id = Uuid::new_v4().to_string();

        conn.execute(
            "INSERT INTO collections (id, name, is_smart, filter_json) VALUES (?, ?, ?, ?)",
            params![&collection_id, name, is_smart as i32, filter_json],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(collection_id)
    }

    pub fn list_collections(&self) -> Result<Vec<CollectionRecord>> {
        let conn = self.get_connection()?;

        // LEFT JOIN + COUNT so manual collections report their real member
        // count in one query (was hardcoded to 0 in the service layer).
        let mut stmt = conn
            .prepare(
                "SELECT c.id, c.name, c.is_smart, c.filter_json, COUNT(cm.video_id) \
                 FROM collections c \
                 LEFT JOIN collection_members cm ON cm.collection_id = c.id \
                 AND cm.video_id IN (SELECT id FROM videos WHERE deleted_at IS NULL) \
                 GROUP BY c.id \
                 ORDER BY c.name",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let collections = stmt
            .query_map([], |row| {
                Ok(CollectionRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    is_smart: row.get::<_, i32>(2)? != 0,
                    filter_json: row.get(3)?,
                    video_count: row.get(4)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(collections)
    }

    pub fn delete_collection(&self, collection_id: &str) -> Result<()> {
        let conn = self.get_connection()?;

        conn.execute("DELETE FROM collections WHERE id = ?", [collection_id])
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(())
    }

    pub fn add_to_collection(&self, collection_id: &str, video_id: &str) -> Result<()> {
        let conn = self.get_connection()?;

        conn.execute(
            "INSERT OR IGNORE INTO collection_members (collection_id, video_id) VALUES (?, ?)",
            params![collection_id, video_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(())
    }

    /// Add every video to the collection in one transaction.
    pub fn add_videos_to_collection(&self, collection_id: &str, video_ids: &[String]) -> Result<()> {
        let mut conn = self.get_connection()?;
        let tx = conn
            .transaction()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        {
            let mut stmt = tx
                .prepare_cached("INSERT OR IGNORE INTO collection_members (collection_id, video_id) VALUES (?, ?)")
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            for video_id in video_ids {
                stmt.execute(params![collection_id, video_id])
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            }
        }
        tx.commit()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))
    }

    /// Remove every video from the collection in one transaction.
    pub fn remove_videos_from_collection(&self, collection_id: &str, video_ids: &[String]) -> Result<()> {
        let mut conn = self.get_connection()?;
        let tx = conn
            .transaction()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        {
            let mut stmt = tx
                .prepare_cached("DELETE FROM collection_members WHERE collection_id = ? AND video_id = ?")
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            for video_id in video_ids {
                stmt.execute(params![collection_id, video_id])
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            }
        }
        tx.commit()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))
    }

    pub fn remove_from_collection(&self, collection_id: &str, video_id: &str) -> Result<()> {
        let conn = self.get_connection()?;

        conn.execute(
            "DELETE FROM collection_members WHERE collection_id = ? AND video_id = ?",
            params![collection_id, video_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(())
    }

    pub fn get_collection_videos(&self, collection_id: &str) -> Result<Vec<String>> {
        let conn = self.get_connection()?;

        let mut stmt = conn
            .prepare("SELECT video_id FROM collection_members WHERE collection_id = ?")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let videos = stmt
            .query_map([collection_id], |row| row.get(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(videos)
    }

    // NOTES OPERATIONS

    pub fn update_notes(&self, video_id: &str, notes: &str) -> Result<()> {
        let conn = self.get_connection()?;

        conn.execute(
            "INSERT INTO video_notes (video_id, notes, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(video_id) DO UPDATE SET notes = ?, updated_at = ?",
            params![video_id, notes, now_ms(), notes, now_ms()],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(())
    }

    pub fn get_notes(&self, video_id: &str) -> Result<Option<String>> {
        let conn = self.get_connection()?;

        let result = conn
            .query_row(
                "SELECT notes FROM video_notes WHERE video_id = ?",
                [video_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(result)
    }

    /// `(video_id, source_id)` for every row with the given backend
    /// `source_kind` ('photo' | 'bookmark' | 'path'). The iOS ingest uses this to
    /// reconcile the catalog against the Photos library (prune deleted assets).
    pub fn list_videos_by_source_kind(&self, kind: &str) -> Result<Vec<(String, String)>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare("SELECT id, source_id FROM videos WHERE source_kind = ?1 AND source_id IS NOT NULL AND deleted_at IS NULL")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map([kind], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .flatten()
            .collect();
        Ok(rows)
    }

    /// The ids of the (manual) collections this video belongs to. Used to
    /// populate VideoMetadata.collections so clients can show/edit membership.
    pub fn get_video_collections(&self, video_id: &str) -> Result<Vec<String>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare("SELECT collection_id FROM collection_members WHERE video_id = ?")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let ids = stmt
            .query_map([video_id], |row| row.get::<_, String>(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .flatten()
            .collect();
        Ok(ids)
    }

    // GPS / GEOLOCATION OPERATIONS

    /// Write GPS coordinates onto a video's metadata row. Inserts a metadata
    /// row if one doesn't exist (defensive — the indexer should have created
    /// it already but we don't want a missing metadata row to silently drop
    /// the user-supplied location). `altitude` of 0 means "unknown" but is
    /// stored as 0 so we can distinguish "geotagged at sea level" from
    /// "geotagged with no altitude info" using a separate column policy if
    /// we ever want to.
    pub fn update_gps_coordinates(
        &self,
        video_id: &str,
        latitude: f64,
        longitude: f64,
        altitude: f64,
    ) -> Result<()> {
        let conn = self.get_connection()?;
        let affected = conn
            .execute(
                "UPDATE metadata SET gps_latitude = ?, gps_longitude = ?, gps_altitude = ? \
                 WHERE video_id = ?",
                params![latitude, longitude, altitude, video_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        if affected == 0 {
            // No metadata row yet — insert a sparse one so the GPS sticks.
            conn.execute(
                "INSERT INTO metadata (video_id, gps_latitude, gps_longitude, gps_altitude) \
                 VALUES (?, ?, ?, ?)",
                params![video_id, latitude, longitude, altitude],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }
        Ok(())
    }

    /// Set the capture timestamp on a video's metadata row. Same insert-if-
    /// missing semantics as [`update_gps_coordinates`] so a video with no
    /// metadata row yet (rare but possible) still picks up the user-supplied
    /// timestamp. `timestamp_ms` is Unix millis, UTC.
    pub fn update_capture_date(&self, video_id: &str, timestamp_ms: i64) -> Result<()> {
        let conn = self.get_connection()?;
        let affected = conn
            .execute(
                "UPDATE metadata SET creation_date = ? WHERE video_id = ?",
                params![timestamp_ms, video_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        if affected == 0 {
            conn.execute(
                "INSERT INTO metadata (video_id, creation_date) VALUES (?, ?)",
                params![video_id, timestamp_ms],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }
        Ok(())
    }

    // USER MARKS (RATING / COLOR LABEL) OPERATIONS

    /// Set the 0..5 star rating on a video. Mirrors the [`update_notes`] upsert
    /// pattern: insert if no marks row yet, otherwise update in place. Rating
    /// is clamped here (0 = unrated) — the SQL CHECK constraint guarantees
    /// only valid values reach disk even if a caller bypasses the clamp.
    pub fn update_video_rating(&self, video_id: &str, rating: i32) -> Result<()> {
        let rating = rating.clamp(0, 5);
        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO video_user_marks (video_id, rating, color_label, updated_at)
             VALUES (?, ?, COALESCE((SELECT color_label FROM video_user_marks WHERE video_id = ?), ''), CURRENT_TIMESTAMP)
             ON CONFLICT(video_id) DO UPDATE SET rating = excluded.rating, updated_at = CURRENT_TIMESTAMP",
            params![video_id, rating, video_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    /// Set the color label on a video. `label` must be one of '', 'red',
    /// 'yellow', 'green', 'blue', 'purple'. The empty string clears the label.
    /// Caller is expected to validate before reaching here.
    pub fn update_video_color_label(&self, video_id: &str, label: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO video_user_marks (video_id, rating, color_label, updated_at)
             VALUES (?, COALESCE((SELECT rating FROM video_user_marks WHERE video_id = ?), 0), ?, CURRENT_TIMESTAMP)
             ON CONFLICT(video_id) DO UPDATE SET color_label = excluded.color_label, updated_at = CURRENT_TIMESTAMP",
            params![video_id, video_id, label],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    /// Set the rating on every video in `video_ids` in ONE transaction:
    /// all or nothing (an unknown id fails the FK and rolls everything back).
    pub fn update_videos_rating(&self, video_ids: &[String], rating: i32) -> Result<()> {
        let rating = rating.clamp(0, 5);
        let mut conn = self.get_connection()?;
        let tx = conn
            .transaction()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO video_user_marks (video_id, rating, color_label, updated_at)
                     VALUES (?1, ?2, COALESCE((SELECT color_label FROM video_user_marks WHERE video_id = ?1), ''), CURRENT_TIMESTAMP)
                     ON CONFLICT(video_id) DO UPDATE SET rating = excluded.rating, updated_at = CURRENT_TIMESTAMP",
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            for id in video_ids {
                stmt.execute(params![id, rating])
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            }
        }
        tx.commit()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))
    }

    /// Set the color label on every video in `video_ids` in ONE transaction.
    pub fn update_videos_color_label(&self, video_ids: &[String], label: &str) -> Result<()> {
        let mut conn = self.get_connection()?;
        let tx = conn
            .transaction()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO video_user_marks (video_id, rating, color_label, updated_at)
                     VALUES (?1, COALESCE((SELECT rating FROM video_user_marks WHERE video_id = ?1), 0), ?2, CURRENT_TIMESTAMP)
                     ON CONFLICT(video_id) DO UPDATE SET color_label = excluded.color_label, updated_at = CURRENT_TIMESTAMP",
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            for id in video_ids {
                stmt.execute(params![id, label])
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            }
        }
        tx.commit()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))
    }

    /// Read the (rating, color_label) tuple for a single video. Returns
    /// (0, "") when no marks row exists — the natural "unset" default.
    pub fn get_video_user_marks(&self, video_id: &str) -> Result<(i32, String)> {
        let conn = self.get_connection()?;
        match conn.query_row(
            "SELECT rating, color_label FROM video_user_marks WHERE video_id = ?",
            [video_id],
            |row| Ok((row.get::<_, i32>(0)?, row.get::<_, String>(1)?)),
        ) {
            Ok(pair) => Ok(pair),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok((0, String::new())),
            Err(e) => Err(ReelVaultError::DatabaseError(e.to_string())),
        }
    }

    /// Catalog-scoped key/value preferences (reuses the existing `config`
    /// table). Used by the clients to persist UI choices like the grid's
    /// 4 top-stat-slot selections so both clients see the same configuration
    /// when they open the same catalog.
    pub fn get_catalog_setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.get_connection()?;
        let row = conn
            .query_row(
                "SELECT value FROM config WHERE key = ?",
                [key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(row)
    }

    pub fn set_catalog_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO config (key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = CURRENT_TIMESTAMP",
            params![key, value],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    /// Enumerate every video that has known GPS coordinates. Used by the
    /// global-map view in both clients to render pins.
    pub fn list_videos_with_locations(&self) -> Result<Vec<VideoLocationRecord>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT v.id, v.filename, v.path, \
                        m.gps_latitude, m.gps_longitude, \
                        COALESCE(m.gps_altitude, 0), \
                        EXISTS(SELECT 1 FROM thumbnails t WHERE t.video_id = v.id) \
                 FROM videos v \
                 JOIN metadata m ON m.video_id = v.id \
                 WHERE m.gps_latitude IS NOT NULL \
                   AND m.gps_longitude IS NOT NULL \
                   AND NOT (m.gps_latitude = 0 AND m.gps_longitude = 0) \
                   AND v.deleted_at IS NULL",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let rows = stmt
            .query_map([], |row| {
                Ok(VideoLocationRecord {
                    id: row.get(0)?,
                    filename: row.get(1)?,
                    path: row.get(2)?,
                    latitude: row.get(3)?,
                    longitude: row.get(4)?,
                    altitude: row.get(5)?,
                    has_thumbnail: row.get::<_, i64>(6)? != 0,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?);
        }
        Ok(out)
    }

    // NAMED-LOCATION OPERATIONS

    /// List every named location in the catalog, ordered by name. The
    /// clients fetch this once per dialog open and resolve each video's
    /// GPS into a name client-side — the list is small (a few hundred at
    /// most for typical libraries) so we don't bother with server-side
    /// proximity queries.
    pub fn list_named_locations(&self) -> Result<Vec<NamedLocationRecord>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, name, latitude, longitude, radius_m, \
                        COALESCE(strftime('%s', created_at) * 1000, 0), \
                        COALESCE(strftime('%s', updated_at) * 1000, 0) \
                 FROM named_locations \
                 ORDER BY name COLLATE NOCASE",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let rows = stmt
            .query_map([], |row| {
                Ok(NamedLocationRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    latitude: row.get(2)?,
                    longitude: row.get(3)?,
                    radius_m: row.get(4)?,
                    created_at_ms: row.get::<_, i64>(5)?,
                    updated_at_ms: row.get::<_, i64>(6)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?);
        }
        Ok(out)
    }

    /// Insert or update a named location. Pass an empty `id` to create a
    /// new row (a UUID will be assigned); pass an existing `id` to update.
    /// `radius_m <= 0` falls back to the default 250 m.
    ///
    /// Returns the persisted row so the caller can echo it back to the
    /// client (clients need the assigned id and timestamps).
    pub fn upsert_named_location(
        &self,
        id: &str,
        name: &str,
        latitude: f64,
        longitude: f64,
        radius_m: f64,
    ) -> Result<NamedLocationRecord> {
        if name.trim().is_empty() {
            return Err(ReelVaultError::DatabaseError(
                "name must not be empty".into(),
            ));
        }
        let conn = self.get_connection()?;
        let effective_radius = if radius_m > 0.0 { radius_m } else { 250.0 };
        let resolved_id = if id.is_empty() {
            let new_id = Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO named_locations \
                    (id, name, latitude, longitude, radius_m) \
                 VALUES (?, ?, ?, ?, ?)",
                params![&new_id, name.trim(), latitude, longitude, effective_radius],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            new_id
        } else {
            let affected = conn
                .execute(
                    "UPDATE named_locations \
                        SET name = ?, latitude = ?, longitude = ?, \
                            radius_m = ?, updated_at = CURRENT_TIMESTAMP \
                        WHERE id = ?",
                    params![name.trim(), latitude, longitude, effective_radius, id],
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            if affected == 0 {
                // No existing row — treat as an insert with the caller-
                // supplied id so the client's local cache stays consistent.
                conn.execute(
                    "INSERT INTO named_locations \
                        (id, name, latitude, longitude, radius_m) \
                     VALUES (?, ?, ?, ?, ?)",
                    params![id, name.trim(), latitude, longitude, effective_radius],
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            }
            id.to_string()
        };

        // Re-read the row so the response carries the canonical timestamps
        // the DB picked.
        conn.query_row(
            "SELECT id, name, latitude, longitude, radius_m, \
                    COALESCE(strftime('%s', created_at) * 1000, 0), \
                    COALESCE(strftime('%s', updated_at) * 1000, 0) \
             FROM named_locations WHERE id = ?",
            [&resolved_id],
            |row| {
                Ok(NamedLocationRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    latitude: row.get(2)?,
                    longitude: row.get(3)?,
                    radius_m: row.get(4)?,
                    created_at_ms: row.get::<_, i64>(5)?,
                    updated_at_ms: row.get::<_, i64>(6)?,
                })
            },
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))
    }

    /// Delete a named location. Idempotent — deleting a missing id is a
    /// no-op rather than an error, matching `delete_tag`'s behavior.
    pub fn delete_named_location(&self, id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute("DELETE FROM named_locations WHERE id = ?", [id])
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    // LIBRARY LOCATION OPERATIONS

    pub fn add_library_location(&self, path: &str, recursive: bool) -> Result<String> {
        let conn = self.get_connection()?;
        let location_id = Uuid::new_v4().to_string();

        // UPSERT — if the path already exists, update its recursive flag.
        // This lets the user re-add the same library with a different setting.
        conn.execute(
            "INSERT INTO library_locations (id, path, recursive) VALUES (?, ?, ?)
             ON CONFLICT(path) DO UPDATE SET recursive = excluded.recursive",
            params![&location_id, path, recursive as i32],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        // Return the actual ID (may be the existing one if we just updated).
        let id: String = conn
            .query_row(
                "SELECT id FROM library_locations WHERE path = ?",
                [path],
                |row| row.get(0),
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(id)
    }

    pub fn list_library_locations(&self) -> Result<Vec<LibraryLocationRecord>> {
        let conn = self.get_connection()?;

        let mut stmt = conn
            .prepare("SELECT id, path, recursive, enabled, last_scanned FROM library_locations ORDER BY path")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let locations = stmt
            .query_map([], |row| {
                Ok(LibraryLocationRecord {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    recursive: row.get::<_, i32>(2)? != 0,
                    enabled: row.get::<_, i32>(3)? != 0,
                    last_scanned: row.get(4)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(locations)
    }

    /// Ids of every video row under a library root (same prefix rule as
    /// [`remove_library_location`](Self::remove_library_location)).
    pub fn video_ids_under(&self, path: &str) -> Result<Vec<String>> {
        let conn = self.get_connection()?;
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let (lo, hi) = path_prefix_range(&prefix);
        let mut stmt = conn
            .prepare("SELECT id FROM videos WHERE path >= ?1 AND path < ?2")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let ids = stmt
            .query_map(params![lo, hi], |r| r.get::<_, String>(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(ids)
    }

    pub fn remove_library_location(&self, path: &str) -> Result<usize> {
        let conn = self.get_connection()?;

        // Delete all videos whose path lives inside this library root.
        // Use a path prefix with a trailing slash so "/home/user/Videos"
        // doesn't accidentally match "/home/user/Videos2". A byte range is
        // used instead of LIKE: LIKE treats `_`/`%` in the root as wildcards
        // and is ASCII case-insensitive, which would over-delete.
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let (lo, hi) = path_prefix_range(&prefix);
        let deleted = conn.execute(
            "DELETE FROM videos WHERE path >= ?1 AND path < ?2",
            params![lo, hi],
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        conn.execute("DELETE FROM library_locations WHERE path = ?", [path])
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(deleted)
    }

    // VIDEO GROUPS (Lightroom-style "stacks")

    /// Create a new group from `video_ids`, returning the new group's ID.
    ///
    /// This is also how two existing stacks are *combined*: when an input video
    /// already belongs to a stack, the **entire** stack is absorbed into the new
    /// group, not just the one id that was passed. (Combining two collapsed
    /// stacks in the UI only sends their two representative ids; without this
    /// expansion the other members would be left behind in half-emptied groups
    /// whose `preferred_video_id` now dangles.) Each source stack that is fully
    /// drained is deleted, so no orphaned `video_groups` rows accumulate. The
    /// whole reshuffle runs in one transaction.
    ///
    /// Returns [`ReelVaultError::InvalidRequest`] if any of the supplied
    /// `video_ids` are proxy videos (i.e. have a non-null `proxy_of`). A proxy
    /// is a derived, lower-resolution stand-in for its master; including it in a
    /// stack would create a confusing double-identity where the same file shows
    /// up both as a stack member and as a proxy badge on its master's card.
    /// (Proxies are never pulled in as absorbed stack members either.)
    pub fn create_group(
        &self,
        name: Option<&str>,
        base_name: Option<&str>,
        video_ids: &[String],
        preferred_video_id: Option<&str>,
    ) -> Result<String> {
        if video_ids.is_empty() {
            return Err(ReelVaultError::InvalidRequest("Group must contain at least one video".to_string()));
        }
        tracing::info!(
            count = video_ids.len(),
            ?video_ids,
            ?preferred_video_id,
            "combine/create_group: request received in db layer"
        );
        let mut conn = self.get_connection()?;

        // Reject any explicitly-supplied video that is already a proxy.
        for vid in video_ids {
            let proxy_of: Option<String> = conn
                .query_row(
                    "SELECT proxy_of FROM videos WHERE id = ?",
                    params![vid],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
                .flatten();

            if proxy_of.is_some() {
                return Err(ReelVaultError::InvalidRequest(format!(
                    "Video {vid} is a proxy and cannot be added to a stack"
                )));
            }
        }

        let tx = conn
            .transaction()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        // Expand the selection to the full membership of any stacks the inputs
        // already belong to, and record those source stacks so we can delete
        // them once drained. Proxies are never absorbed.
        let mut members: BTreeSet<String> = BTreeSet::new();
        let mut source_groups: BTreeSet<String> = BTreeSet::new();
        for vid in video_ids {
            members.insert(vid.clone());
            let existing_group: Option<String> = tx
                .query_row(
                    "SELECT group_id FROM videos WHERE id = ?",
                    params![vid],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
                .flatten();
            if let Some(gid) = existing_group {
                source_groups.insert(gid.clone());
                let mut stmt = tx
                    .prepare("SELECT id FROM videos WHERE group_id = ? AND proxy_of IS NULL")
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                let rows = stmt
                    .query_map(params![gid], |row| row.get::<_, String>(0))
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                for row in rows {
                    members.insert(row.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?);
                }
            }
        }

        tracing::info!(
            inputs = video_ids.len(),
            ?source_groups,
            expanded_members = members.len(),
            ?members,
            "combine/create_group: expanded selection to full stack membership"
        );

        // Pure reorder: the caller passed exactly the current membership of a
        // single existing stack (no new videos, no merge). Update member order
        // (and the preferred) in place rather than minting a new group — this
        // keeps the group id, name and base_name stable for drag-to-reorder.
        if source_groups.len() == 1 {
            let gid = source_groups.iter().next().unwrap().clone();
            let current: BTreeSet<String> = {
                let mut stmt = tx
                    .prepare("SELECT id FROM videos WHERE group_id = ? AND proxy_of IS NULL")
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                let rows = stmt
                    .query_map(params![gid], |row| row.get::<_, String>(0))
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                let mut s = BTreeSet::new();
                for row in rows {
                    s.insert(row.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?);
                }
                s
            };
            if current == members {
                // Position by the requested order; append any member the caller
                // somehow omitted so every row still gets a stable position.
                let mut ordered: Vec<&String> = Vec::new();
                for vid in video_ids {
                    if members.contains(vid) && !ordered.contains(&vid) {
                        ordered.push(vid);
                    }
                }
                for vid in &members {
                    if !ordered.iter().any(|v| **v == *vid) {
                        ordered.push(vid);
                    }
                }
                for (pos, vid) in ordered.iter().enumerate() {
                    tx.execute(
                        "UPDATE videos SET group_position = ? WHERE id = ?",
                        params![pos as i64, vid],
                    )
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                }
                if let Some(p) = preferred_video_id.filter(|p| members.contains(*p)) {
                    tx.execute(
                        "UPDATE video_groups SET preferred_video_id = ? WHERE id = ?",
                        params![p, gid],
                    )
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                }
                tx.commit()
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                tracing::info!(group = %gid, "create_group: pure reorder — updated positions in place");
                return Ok(gid);
            }
        }

        let group_id = Uuid::new_v4().to_string();

        // Honour the requested preferred only if it ended up in the merged
        // stack; otherwise fall back to the first explicit input.
        let preferred = preferred_video_id
            .filter(|p| members.contains(*p))
            .unwrap_or(video_ids[0].as_str());
        tracing::info!(new_group = %group_id, preferred, "combine/create_group: creating merged group");

        tx.execute(
            "INSERT INTO video_groups (id, name, base_name, preferred_video_id) VALUES (?, ?, ?, ?)",
            params![group_id, name, base_name, preferred],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        // Move every member (explicit + absorbed) into the new group.
        let mut moved = 0usize;
        for vid in &members {
            moved += tx
                .execute(
                    "UPDATE videos SET group_id = ? WHERE id = ?",
                    params![group_id, vid],
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        // Assign stack order: explicit selection first (in request order), then
        // any absorbed members, so a freshly combined stack has a deterministic
        // order the user can then drag to refine.
        let mut ordered: Vec<&String> = Vec::new();
        for vid in video_ids {
            if members.contains(vid) && !ordered.contains(&vid) {
                ordered.push(vid);
            }
        }
        for vid in &members {
            if !ordered.iter().any(|v| **v == *vid) {
                ordered.push(vid);
            }
        }
        for (pos, vid) in ordered.iter().enumerate() {
            tx.execute(
                "UPDATE videos SET group_position = ? WHERE id = ?",
                params![pos as i64, vid],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        // Delete each source stack that no longer has any members. The new
        // group's id is freshly generated, so it can never be in this set.
        let mut dissolved: Vec<&String> = Vec::new();
        for gid in &source_groups {
            let n = tx
                .execute(
                    "DELETE FROM video_groups WHERE id = ? \
                     AND NOT EXISTS (SELECT 1 FROM videos WHERE group_id = ?)",
                    params![gid, gid],
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            if n > 0 {
                dissolved.push(gid);
            }
        }

        tx.commit()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        tracing::info!(
            new_group = %group_id,
            moved,
            ?dissolved,
            kept_sources = source_groups.len() - dissolved.len(),
            "combine/create_group: committed merged stack"
        );

        Ok(group_id)
    }

    /// Remove a video from its group. If the group becomes empty (or has one remaining member),
    /// the group is deleted entirely.
    pub fn ungroup_video(&self, video_id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        let group_id: Option<String> = conn
            .query_row(
                "SELECT group_id FROM videos WHERE id = ?",
                [video_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .flatten();

        let Some(group_id) = group_id else {
            return Ok(()); // Not in a group, nothing to do
        };

        conn.execute("UPDATE videos SET group_id = NULL WHERE id = ?", [video_id])
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        // Count remaining members
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM videos WHERE group_id = ? AND deleted_at IS NULL",
                [&group_id],
                |row| row.get(0),
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        // If only one or zero members remain, dissolve the group entirely
        if remaining <= 1 {
            conn.execute("UPDATE videos SET group_id = NULL WHERE group_id = ?", [&group_id])
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            conn.execute("DELETE FROM video_groups WHERE id = ?", [&group_id])
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        Ok(())
    }

    pub fn set_group_preferred(&self, group_id: &str, video_id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "UPDATE video_groups SET preferred_video_id = ? WHERE id = ?",
            params![video_id, group_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    pub fn get_group(&self, group_id: &str) -> Result<Option<VideoGroupRecord>> {
        let conn = self.get_connection()?;
        let result = conn
            .query_row(
                "SELECT id, name, base_name, preferred_video_id FROM video_groups WHERE id = ?",
                [group_id],
                |row| {
                    Ok(VideoGroupRecord {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        base_name: row.get(2)?,
                        preferred_video_id: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(result)
    }

    /// Get all member video IDs for a group, in the user's chosen stack order
    /// (drag-to-reorder writes `group_position`); filename breaks ties and is
    /// the order for stacks never manually reordered (all positions 0).
    pub fn list_group_member_ids(&self, group_id: &str) -> Result<Vec<String>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare("SELECT id FROM videos WHERE group_id = ? AND deleted_at IS NULL ORDER BY group_position, filename")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let ids = stmt
            .query_map([group_id], |row| row.get::<_, String>(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(ids)
    }

    pub fn count_group_members(&self, group_id: &str) -> Result<i64> {
        let conn = self.get_connection()?;
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM videos WHERE group_id = ? AND deleted_at IS NULL",
                [group_id],
                |row| row.get(0),
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(count)
    }

    /// List videos as group representatives only. For each group, returns the
    /// preferred video (if set) or the first by filename. Ungrouped videos are
    /// returned individually.
    ///
    /// All filters AND together — a video must pass every non-empty filter to
    /// be included. `filter_capture_year == 0` means "no year filter".
    #[allow(clippy::too_many_arguments)]
    pub fn list_videos_grouped(
        &self,
        limit: i64,
        offset: i64,
        sort_by: &str,
        ascending: bool,
        spec: &FilterSpec,
    ) -> Result<(Vec<VideoRecord>, i64)> {
        let conn = self.get_connection()?;

        // Build the ORDER BY clause (same logic as list_videos_sorted)
        let direction = if ascending { "ASC" } else { "DESC" };
        let order_by = match sort_by.to_lowercase().as_str() {
            "name" | "filename" => format!("v.filename {}", direction),
            "date_added" | "indexed_at" | "" => format!("v.indexed_at {}", direction),
            "duration" | "duration_ms" => format!("COALESCE(m.duration_ms, 0) {}", direction),
            "size" | "size_bytes" | "file_size_bytes" => format!("COALESCE(v.file_size_bytes, 0) {}", direction),
            "resolution" | "width" | "height" => {
                format!("(COALESCE(m.width, 0) * COALESCE(m.height, 0)) {}", direction)
            }
            "fps" => format!("COALESCE(m.fps, 0) {}", direction),
            "codec" | "codec_video" => format!("COALESCE(m.codec_video, '') {}", direction),
            "bitrate" => format!("COALESCE(m.bitrate, 0) {}", direction),
            "camera" | "camera_model" => format!("COALESCE(m.camera_model, '') {}", direction),
            "lens" | "lens_model" => format!("COALESCE(m.lens_model, '') {}", direction),
            "creation_date" | "shot_date" | "capture_date" => format!("COALESCE(m.creation_date, 0) {}", direction),
            // Sort by alphabetically-first keyword attached to the video.
            "keyword" | "tag" => format!(
                "COALESCE((SELECT MIN(t.name) FROM video_tags vt \
                            JOIN tags t ON t.id = vt.tag_id \
                            WHERE vt.video_id = v.id), '') {}",
                direction
            ),
            // Lightroom-style user-mark sorts. Unrated / unlabelled rows
            // sort as 0 / '' respectively.
            "rating" | "stars" => format!("COALESCE(um.rating, 0) {}", direction),
            "color" | "color_label" | "label" => format!("COALESCE(um.color_label, '') {}", direction),
            // Photo-EXIF sorts. Sourced from the XMP packet embedded in
            // the video (parsed by xmp.rs at index time). Videos without
            // XMP sort as 0 — i.e. they cluster at the ascending end of
            // any numeric EXIF sort, which is the same way "missing"
            // tags / labels / ratings already sort.
            "iso" => format!("COALESCE(m.iso, 0) {}", direction),
            "aperture" | "fnumber" => format!("COALESCE(m.aperture, 0) {}", direction),
            "exposure_time" | "exposure" | "shutter" => {
                format!("COALESCE(m.exposure_time_s, 0) {}", direction)
            }
            "focal_length" | "focal" => format!("COALESCE(m.focal_length_mm, 0) {}", direction),
            _ => format!("v.filename {}", direction),
        };

        // All WHERE clauses (everything after the representative filter) plus
        // their ordered binds are assembled once, shared with the facet
        // queries.
        let (filter_sql, bind) = self.build_filter_clauses(spec);
        let rep = REPRESENTATIVE_FILTER;

        // ---- COUNT(*) ---- (memoised per filter spec until the catalog
        // files change, so pages after the first don't re-run it)
        let cache_key = format!("{spec:?}");
        let fingerprint = self.catalog_fingerprint();
        // No fingerprint (catalog unreadable): never look up or store, so a
        // total can't outlive writes made through an open connection.
        let cached = match &fingerprint {
            None => None,
            Some(_) => {
                let mut cc = self.counts.lock().unwrap_or_else(|e| e.into_inner());
                if cc.fingerprint != fingerprint {
                    cc.totals.clear();
                    cc.fingerprint = fingerprint.clone();
                }
                cc.totals.get(&cache_key).copied()
            }
        };
        let total: i64 = match cached {
            Some(t) => t,
            None => {
                let count_where = format!("({rep}){filter_sql} AND v.deleted_at IS NULL");
                let count_sql = format!(
                    "SELECT COUNT(*) FROM videos v{} WHERE {count_where}",
                    optional_joins(&count_where)
                );
                let count_params: Vec<&dyn rusqlite::ToSql> =
                    bind.iter().map(|b| b.as_ref() as &dyn rusqlite::ToSql).collect();
                let t: i64 = conn
                    .query_row(&count_sql, count_params.as_slice(), |row| row.get(0))
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                let mut cc = self.counts.lock().unwrap_or_else(|e| e.into_inner());
                cc.queries_run += 1;
                if fingerprint.is_some() && cc.fingerprint == fingerprint {
                    if cc.totals.len() >= 32 {
                        cc.totals.clear();
                    }
                    cc.totals.insert(cache_key, t);
                }
                t
            }
        };

        // ---- SELECT page ----
        let page_where = format!("({rep}){filter_sql} AND v.deleted_at IS NULL");
        let joins = optional_joins(&format!("{page_where} {order_by}"));
        let sql = format!(
            "SELECT v.id, v.path, v.filename, v.volume_id, v.hash, v.file_size_bytes, v.indexed_at, v.is_online, v.is_derived
             FROM videos v{joins}
             WHERE {page_where}
             ORDER BY {order_by}, v.id LIMIT ? OFFSET ?"
        );

        let mut bind_with_limit: Vec<Box<dyn rusqlite::ToSql>> = bind;
        bind_with_limit.push(Box::new(limit));
        bind_with_limit.push(Box::new(offset));
        let query_params: Vec<&dyn rusqlite::ToSql> =
            bind_with_limit.iter().map(|b| b.as_ref() as &dyn rusqlite::ToSql).collect();

        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let videos = stmt
            .query_map(query_params.as_slice(), |row| {
                Ok(VideoRecord {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    filename: row.get(2)?,
                    volume_id: row.get(3)?,
                    hash: row.get(4)?,
                    file_size_bytes: row.get(5)?,
                    indexed_at: row.get(6)?,
                    is_online: row.get(7)?,
                    is_derived: row.get::<_, i32>(8)? != 0,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok((videos, total))
    }

    /// Cheap change detector for the catalog: size + mtime of the main file
    /// and its WAL (every commit appends to / rewrites one of them). `None`
    /// when no catalog is open or it can't be stat'ed; Callers
    /// must neither look up nor store a total under `None`, so an unreadable
    /// catalog just recounts.
    fn catalog_fingerprint(&self) -> Option<CatalogFingerprint> {
        let path = self.current_path()?;
        let stat = |p: &Path| {
            std::fs::metadata(p)
                .ok()
                .and_then(|m| m.modified().ok().map(|t| (m.len(), t)))
        };
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        let main = stat(&path);
        main.as_ref()?;
        let wal = stat(Path::new(&wal));
        Some((path, vec![main, wal]))
    }

    /// Number of grid COUNT queries actually executed (cache misses).
    #[cfg(test)]
    fn count_queries_run(&self) -> u64 {
        self.counts.lock().unwrap().queries_run
    }

    /// Build the AND-fragment (everything after `WHERE (<representative>)`)
    /// plus its ordered bind values for `spec`. The query's FROM must alias
    /// `videos` as `v`, `metadata` as `m`, and `video_user_marks` as `um`
    /// (`list_videos_grouped` and the facet queries all do). Bind order
    /// matches the order clauses are appended, so callers append the limit /
    /// offset (if any) after these binds.
    fn build_filter_clauses(&self, spec: &FilterSpec) -> (String, Vec<Box<dyn rusqlite::ToSql>>) {
        let mut sql = String::new();
        let mut bind: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

        // Location prefix — match the directory plus a trailing slash so
        // `/foo/bar` doesn't also match `/foo/barbaz/...`. `location_filter`
        // may hold several directories joined by '\n' (the library panel's
        // multi-select); a video matches if it's under ANY of them. A single
        // directory has no '\n' → one LIKE, exactly as before.
        if !spec.location_filter.is_empty() {
            // Exact byte-range prefix (not LIKE): `_`/`%` in folder names are
            // literal and matching is case-sensitive.
            let ranges: Vec<(String, String)> = spec
                .location_filter
                .split('\n')
                .filter(|p| !p.is_empty())
                .map(|p| {
                    let mut prefix = p.to_string();
                    if !prefix.ends_with('/') {
                        prefix.push('/');
                    }
                    path_prefix_range(&prefix)
                })
                .collect();
            if !ranges.is_empty() {
                let ors = std::iter::repeat_n("(v.path >= ? AND v.path < ?)", ranges.len())
                    .collect::<Vec<_>>()
                    .join(" OR ");
                sql.push_str(&format!(" AND ({ors})"));
                for (lo, hi) in ranges {
                    bind.push(Box::new(lo));
                    bind.push(Box::new(hi));
                }
            }
        }

        // Tags — a video must carry ALL of the requested (deduped) ids.
        let tag_ids: Vec<String> = {
            let mut seen = std::collections::HashSet::new();
            spec.tag_ids
                .iter()
                .filter(|id| !id.is_empty() && seen.insert((*id).clone()))
                .cloned()
                .collect()
        };
        if !tag_ids.is_empty() {
            let placeholders = std::iter::repeat_n("?", tag_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            sql.push_str(&format!(
                " AND (SELECT COUNT(DISTINCT vt.tag_id) FROM video_tags vt \
                   WHERE vt.video_id = v.id AND vt.tag_id IN ({placeholders})) = ?"
            ));
            for id in &tag_ids {
                bind.push(Box::new(id.clone()));
            }
            bind.push(Box::new(tag_ids.len() as i64));
        }

        // Generic metadata filters (camera / lens / codec / year / iso / … and
        // keyword), resolved through the metadata-key registry. A single
        // filter's `value` may carry several selected tokens joined by the
        // ASCII Unit Separator (0x1F) — the Library Filter's per-column
        // multi-select. Tokens within one filter are OR-ed; distinct keys stay
        // AND-ed. A plain single value (no separator) splits to a one-element
        // list, so the legacy single-select path is unchanged.
        for (key, raw_value) in &spec.metadata_filters {
            // A leading negate marker flips "is" → "is not" for this column.
            let (negate, value) = match raw_value.strip_prefix(METADATA_NEGATE_PREFIX) {
                Some(stripped) => (true, stripped),
                None => (false, raw_value.as_str()),
            };
            let values: Vec<&str> = value.split(METADATA_VALUE_SEPARATOR).filter(|s| !s.is_empty()).collect();
            if values.is_empty() {
                continue;
            }
            if key == "keyword" {
                // Match (or, when negated, exclude) videos carrying ANY of the
                // selected keyword tags. NOT IN naturally keeps untagged videos.
                let placeholders = std::iter::repeat_n("?", values.len()).collect::<Vec<_>>().join(", ");
                let op = if negate { "NOT IN" } else { "IN" };
                sql.push_str(&format!(
                    " AND v.id {op} (SELECT video_id FROM video_tags WHERE tag_id IN ({placeholders}))"
                ));
                for v in &values {
                    bind.push(Box::new(v.to_string()));
                }
                continue;
            }
            if key == "has_audio" {
                // Presence of an audio track, derived from codec_audio. The
                // client encodes the choice in the value ("yes" / "no"); the
                // negate marker, if ever set, flips it. A LEFT-joined NULL (no
                // metadata row) counts as "no audio".
                let want_audio = (value != "no") ^ negate;
                if want_audio {
                    sql.push_str(" AND m.codec_audio IS NOT NULL AND m.codec_audio != ''");
                } else {
                    sql.push_str(" AND (m.codec_audio IS NULL OR m.codec_audio = '')");
                }
                continue;
            }
            if key == "orientation" {
                // Portrait = taller than wide; landscape = at least as wide as
                // tall (square counts as landscape). Videos with no real
                // dimensions are excluded from both buckets.
                let want_portrait = (value == "portrait") ^ negate;
                if want_portrait {
                    sql.push_str(" AND COALESCE(m.height, 0) > COALESCE(m.width, 0)");
                } else {
                    sql.push_str(
                        " AND COALESCE(m.width, 0) > 0 AND COALESCE(m.width, 0) >= COALESCE(m.height, 0)",
                    );
                }
                continue;
            }
            if let Some(mk) = metadata_keys::lookup(key) {
                if let Some(pred) = mk.predicate_sql() {
                    // Build (pred OR pred OR …) over the values that parse for
                    // this key, binding each in the order the OR terms appear.
                    let mut terms: Vec<String> = Vec::new();
                    let mut vals: Vec<SqlVal> = Vec::new();
                    for v in &values {
                        if let Some(parsed) = mk.parse_value(v) {
                            terms.push(pred.clone());
                            vals.push(parsed);
                        }
                    }
                    if !terms.is_empty() {
                        let inner = terms.join(" OR ");
                        if negate {
                            // "is not": keep rows that match none of the values.
                            // COALESCE folds NULL (absent metadata) to false so a
                            // NOT wraps it to true — videos lacking the field count
                            // as "not present", which is what the user expects.
                            sql.push_str(&format!(" AND NOT COALESCE(({inner}), 0)"));
                        } else {
                            sql.push_str(&format!(" AND ({inner})"));
                        }
                        for parsed in vals {
                            match parsed {
                                SqlVal::Text(s) => bind.push(Box::new(s)),
                                SqlVal::Int(i) => bind.push(Box::new(i)),
                                SqlVal::Real(f) => bind.push(Box::new(f)),
                            }
                        }
                    }
                }
            }
        }

        // Geo proximity bounding box. 1° latitude ≈ 111 km everywhere; 1°
        // longitude ≈ 111·cos(lat) km. We clamp cos at 0.01 near the poles.
        if let Some((lat, lon, radius_km)) = spec.geo {
            let lat_delta = (radius_km / 111.0).abs();
            let cos_lat = lat.to_radians().cos().abs().max(0.01);
            let lon_delta = (radius_km / (111.0 * cos_lat)).abs();
            sql.push_str(
                " AND m.gps_latitude IS NOT NULL AND m.gps_longitude IS NOT NULL \
                 AND m.gps_latitude BETWEEN ? AND ? AND m.gps_longitude BETWEEN ? AND ?",
            );
            bind.push(Box::new(lat - lat_delta));
            bind.push(Box::new(lat + lat_delta));
            bind.push(Box::new(lon - lon_delta));
            bind.push(Box::new(lon + lon_delta));
        }

        // Lightroom user marks. COALESCE so unmarked rows default to 0 / '',
        // which makes "≥ 1" naturally exclude unrated videos.
        if spec.min_rating > 0 {
            sql.push_str(" AND COALESCE(um.rating, 0) >= ?");
            bind.push(Box::new(spec.min_rating));
        }
        if !spec.color_label.is_empty() {
            sql.push_str(" AND COALESCE(um.color_label, '') = ?");
            bind.push(Box::new(spec.color_label.clone()));
        }

        // Tri-state presence filters from the Library Filter's "attribute"
        // mode. Each `Some(false)` clause is the exact negation of its
        // `Some(true)` form, so YES ∪ NO covers every representative video.
        if let Some(has) = spec.has_location {
            // A "known location" is a non-null, non-(0,0) GPS pair — the same
            // test the global map uses (see list_videos_with_locations).
            if has {
                sql.push_str(
                    " AND m.gps_latitude IS NOT NULL AND m.gps_longitude IS NOT NULL \
                     AND NOT (m.gps_latitude = 0 AND m.gps_longitude = 0)",
                );
            } else {
                sql.push_str(
                    " AND (m.gps_latitude IS NULL OR m.gps_longitude IS NULL \
                     OR (m.gps_latitude = 0 AND m.gps_longitude = 0))",
                );
            }
        }
        if let Some(has) = spec.has_keywords {
            let exists = "EXISTS (SELECT 1 FROM video_tags vt WHERE vt.video_id = v.id)";
            sql.push_str(if has { " AND " } else { " AND NOT " });
            sql.push_str(exists);
        }
        if let Some(has) = spec.has_proxies {
            // "Has proxies" mirrors the grid's proxy badge: a representative
            // (master) row with at least one linked proxy (see list_proxies).
            let exists = "EXISTS (SELECT 1 FROM proxy_links pl WHERE pl.master_id = v.id)";
            sql.push_str(if has { " AND " } else { " AND NOT " });
            sql.push_str(exists);
        }
        if let Some(fr) = &spec.full_resolution {
            if fr.full_tuples.is_empty() {
                // No catalog video classifies as full resolution. "Is full"
                // then matches nothing; "is not full" matches everything (no
                // clause needed).
                if fr.want_full {
                    sql.push_str(" AND 0");
                }
            } else {
                // (camera, width, height) membership over the precomputed FULL
                // tuples. COALESCE keeps each term NULL-free so the negated
                // ("is not full") form stays exact for rows with no camera /
                // dimensions.
                let one = "(COALESCE(m.camera_model, '') = ? \
                    AND COALESCE(m.width, 0) = ? AND COALESCE(m.height, 0) = ?)";
                let chain = std::iter::repeat_n(one, fr.full_tuples.len())
                    .collect::<Vec<_>>()
                    .join(" OR ");
                if fr.want_full {
                    sql.push_str(&format!(" AND ({chain})"));
                } else {
                    sql.push_str(&format!(" AND NOT ({chain})"));
                }
                for (cam, w, h) in &fr.full_tuples {
                    bind.push(Box::new(cam.clone()));
                    bind.push(Box::new(*w));
                    bind.push(Box::new(*h));
                }
            }
        }

        // Manual collection membership.
        if let Some(cid) = spec.collection_id.as_deref().filter(|c| !c.is_empty()) {
            sql.push_str(" AND v.id IN (SELECT video_id FROM collection_members WHERE collection_id = ?)");
            bind.push(Box::new(cid.to_string()));
        }

        // Full-text query over filename / notes — mirrors SearchEngine::search
        // (a LIKE over both) so folding search into the listing keeps the same
        // matching semantics while letting it compose with every other filter.
        if !spec.search_query.is_empty() {
            let escaped = spec
                .search_query
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let like = format!("%{escaped}%");
            sql.push_str(
                " AND (v.filename LIKE ? ESCAPE '\\' OR EXISTS \
                 (SELECT 1 FROM video_notes vn WHERE vn.video_id = v.id AND vn.notes LIKE ? ESCAPE '\\'))",
            );
            bind.push(Box::new(like.clone()));
            bind.push(Box::new(like));
        }

        (sql, bind)
    }

    /// Distinct values (with representative-video counts) for facet `key`,
    /// computed within the set `spec` selects. The left→right cascade is the
    /// caller's job: it puts the columns to the left of `key` into
    /// `spec.metadata_filters`. Returns an empty vec for an unknown key.
    pub fn distinct_facet_values(&self, key: &str, spec: &FilterSpec) -> Result<Vec<FacetCount>> {
        let conn = self.get_connection()?;
        let rep = REPRESENTATIVE_FILTER;
        let (filter_sql, bind) = self.build_filter_clauses(spec);
        let params: Vec<&dyn rusqlite::ToSql> =
            bind.iter().map(|b| b.as_ref() as &dyn rusqlite::ToSql).collect();

        // Keyword is tag-backed: token = tag id, display = tag name.
        if key == "keyword" {
            let joins = optional_joins(&format!("({rep}){filter_sql}"));
            let sql = format!(
                "SELECT t.id, t.name, COUNT(DISTINCT v.id) AS c
                 FROM videos v{joins}
                 JOIN video_tags vt ON vt.video_id = v.id
                 JOIN tags t ON t.id = vt.tag_id
                 WHERE ({rep}){filter_sql}
                 GROUP BY t.id, t.name
                 ORDER BY t.name COLLATE NOCASE"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            let rows = stmt
                .query_map(params.as_slice(), |row| {
                    Ok(FacetCount {
                        token: row.get::<_, String>(0)?,
                        display: Some(row.get::<_, String>(1)?),
                        count: row.get::<_, i64>(2)?,
                    })
                })
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            return Ok(rows);
        }

        let Some(mk) = metadata_keys::lookup(key) else {
            return Ok(Vec::new());
        };
        let (Some(expr), Some(guard)) = (mk.distinct_expr(), mk.distinct_guard()) else {
            return Ok(Vec::new());
        };
        let order = mk.distinct_order();
        let joins = optional_joins(&format!("{expr} ({rep}) AND {guard}{filter_sql}"));
        let sql = format!(
            "SELECT {expr} AS val, COUNT(*) AS c
             FROM videos v{joins}
             WHERE ({rep}) AND {guard}{filter_sql}
             GROUP BY val
             ORDER BY val {order}"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map(params.as_slice(), |row| {
                // The raw value's SQLite type depends on the column; stringify
                // it into a round-trippable token (Rust's `{}` for f64 emits
                // the shortest decimal that parses back to the same value).
                let token = match row.get::<_, rusqlite::types::Value>(0)? {
                    rusqlite::types::Value::Integer(i) => i.to_string(),
                    rusqlite::types::Value::Real(f) => format!("{f}"),
                    rusqlite::types::Value::Text(s) => s,
                    _ => String::new(),
                };
                Ok(FacetCount { token, display: None, count: row.get::<_, i64>(1)? })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows.into_iter().filter(|fc| !fc.token.is_empty()).collect())
    }

    /// Which registry keys have at least one value in the set `spec` selects —
    /// i.e. which columns are worth offering in the facet key picker. Returned
    /// in registry order.
    pub fn metadata_keys_with_data(&self, spec: &FilterSpec) -> Result<Vec<String>> {
        let conn = self.get_connection()?;
        let rep = REPRESENTATIVE_FILTER;
        let (filter_sql, bind) = self.build_filter_clauses(spec);

        let mut out = Vec::new();
        for mk in metadata_keys::KEYS {
            let sql = if mk.token == "keyword" {
                format!(
                    "SELECT EXISTS(SELECT 1 FROM videos v
                       LEFT JOIN metadata m ON v.id = m.video_id
                       LEFT JOIN video_user_marks um ON v.id = um.video_id
                       JOIN video_tags vt ON vt.video_id = v.id
                       WHERE ({rep}){filter_sql})"
                )
            } else {
                let Some(guard) = mk.distinct_guard() else {
                    continue;
                };
                format!(
                    "SELECT EXISTS(SELECT 1 FROM videos v
                       LEFT JOIN metadata m ON v.id = m.video_id
                       LEFT JOIN video_user_marks um ON v.id = um.video_id
                       WHERE ({rep}) AND {guard}{filter_sql})"
                )
            };
            let params: Vec<&dyn rusqlite::ToSql> =
                bind.iter().map(|b| b.as_ref() as &dyn rusqlite::ToSql).collect();
            let exists: i64 = conn
                .query_row(&sql, params.as_slice(), |row| row.get(0))
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            if exists == 1 {
                out.push(mk.token.to_string());
            }
        }
        Ok(out)
    }

    /// Distinct non-empty values for a single metadata column.
    /// Used to populate the top-bar filter dropdowns.
    fn list_distinct_metadata_strings(&self, column: &str) -> Result<Vec<String>> {
        // The column name is hard-coded by callers (not user-supplied), so the
        // format!-into-SQL here is safe.
        let conn = self.get_connection()?;
        let sql = format!(
            "SELECT DISTINCT {col} FROM metadata
             WHERE {col} IS NOT NULL AND {col} != ''
             ORDER BY {col}",
            col = column
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows)
    }

    pub fn list_distinct_cameras(&self) -> Result<Vec<String>> {
        self.list_distinct_metadata_strings("camera_model")
    }

    pub fn list_distinct_lenses(&self) -> Result<Vec<String>> {
        self.list_distinct_metadata_strings("lens_model")
    }

    pub fn list_distinct_codecs(&self) -> Result<Vec<String>> {
        self.list_distinct_metadata_strings("codec_video")
    }

    /// Distinct years (4-digit Gregorian) that any video was captured in.
    /// Returned in descending order so the dropdown shows recent years first.
    pub fn list_distinct_capture_years(&self) -> Result<Vec<i32>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT CAST(strftime('%Y', creation_date / 1000, 'unixepoch') AS INTEGER) AS y
                 FROM metadata
                 WHERE creation_date IS NOT NULL AND creation_date > 0
                 ORDER BY y DESC",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, i32>(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows)
    }

    /// Grid-visible video count and "has nested subdirectory" flag for every
    /// library location, computed in ONE grouped query (replaces a count +
    /// probe query per location). Keyed by location path.
    pub fn library_location_stats(&self) -> Result<std::collections::HashMap<String, (i64, bool)>> {
        let conn = self.get_connection()?;
        // `lo` is the location path with a trailing '/'; the exclusive upper
        // bound swaps that '/' for the next byte, '0'.
        let sql = format!(
            "WITH loc AS (SELECT path, \
                CASE WHEN substr(path, -1) = '/' THEN path ELSE path || '/' END AS lo \
                FROM library_locations) \
             SELECT loc.path, COUNT(v.id), \
                    COALESCE(SUM(instr(substr(v.path, length(loc.lo) + 1), '/') > 0), 0) \
             FROM loc LEFT JOIN videos v \
               ON v.path >= loc.lo \
              AND v.path < substr(loc.lo, 1, length(loc.lo) - 1) || '0' \
              AND ({REPRESENTATIVE_FILTER}) \
             GROUP BY loc.path"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows.into_iter().map(|(p, c, n)| (p, (c, n > 0))).collect())
    }

    /// Count videos whose path starts with the given directory (recursive).
    pub fn count_videos_in_path(&self, path: &str) -> Result<i64> {
        let conn = self.get_connection()?;
        let mut prefix = path.to_string();
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        let (lo, hi) = path_prefix_range(&prefix);
        // Reuse the exact representative_filter used by list_videos_grouped so
        // the count reflects the same set of items the grid actually shows:
        //   • Proxies are excluded — they surface only through the "P×N" badge.
        //   • Each stack counts as one video (the group representative).
        let count_sql = format!(
            "SELECT COUNT(*) FROM videos v WHERE v.path >= ? AND v.path < ? AND ({REPRESENTATIVE_FILTER})"
        );
        let count: i64 = conn
            .query_row(&count_sql, params![lo, hi], |row| row.get(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(count)
    }

    /// Whether `path` contains at least one grid-visible video nested inside a
    /// subdirectory (deeper than its immediate level). Drives the library
    /// panel's disclosure chevron. DB-only — derived from indexed paths, no
    /// filesystem access (the library may live on a slow NAS).
    pub fn location_has_subdirectories(&self, path: &str) -> Result<bool> {
        let conn = self.get_connection()?;
        let mut prefix = path.to_string();
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        let (lower, upper) = path_prefix_range(&prefix);
        let prefix_len = prefix.len() as i64;
        // A video lives in a subdirectory when the path remainder after the
        // prefix still contains a '/'. The half-open [lower, upper) range lets
        // SQLite seek the path UNIQUE autoindex instead of scanning.
        let sql = format!(
            "SELECT EXISTS(\
               SELECT 1 FROM videos v \
               WHERE v.path >= ? AND v.path < ? \
                 AND instr(substr(v.path, ? + 1), '/') > 0 \
                 AND ({REPRESENTATIVE_FILTER}))"
        );
        let exists: i64 = conn
            .query_row(&sql, params![lower, upper, prefix_len], |row| row.get(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(exists != 0)
    }

    /// List the immediate child directories of `path` that contain grid-visible
    /// videos (recursively), each with a recursive video count and a flag for
    /// whether it is itself expandable. Derived from indexed video paths — no
    /// filesystem access. Returned sorted by path.
    ///
    /// Counts/visibility use [`REPRESENTATIVE_FILTER`] so the tree matches the
    /// grid exactly: a child appears here iff selecting it would show at least
    /// one video, and its badge equals that video count.
    pub fn list_subdirectories(&self, path: &str) -> Result<Vec<SubdirRecord>> {
        let conn = self.get_connection()?;
        let mut prefix = path.to_string();
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        let (lower, upper) = path_prefix_range(&prefix);
        let prefix_len = prefix.len() as i64;
        // For each grid-visible video under `prefix`, `rel` is the path with the
        // prefix stripped. Videos with a '/' in `rel` live in a subdirectory;
        // the segment before that first '/' is the immediate child, and the
        // video is deeper still when the part after the first '/' also contains
        // a '/'. Group by child for a recursive count + "is expandable" flag.
        let sql = format!(
            "SELECT child, COUNT(*) AS video_count, MAX(deeper) AS has_subdirs FROM (\
               SELECT \
                 substr(rel, 1, instr(rel, '/') - 1) AS child, \
                 CASE WHEN instr(substr(rel, instr(rel, '/') + 1), '/') > 0 THEN 1 ELSE 0 END AS deeper \
               FROM (\
                 SELECT substr(v.path, ? + 1) AS rel \
                 FROM videos v \
                 WHERE v.path >= ? AND v.path < ? AND ({REPRESENTATIVE_FILTER})\
               ) \
               WHERE instr(rel, '/') > 0\
             ) GROUP BY child ORDER BY child"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map(params![prefix_len, lower, upper], |row| {
                let child: String = row.get(0)?;
                let video_count: i64 = row.get(1)?;
                let has_subdirs: i64 = row.get(2)?;
                Ok(SubdirRecord {
                    path: format!("{prefix}{child}"),
                    video_count,
                    has_subdirectories: has_subdirs != 0,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows)
    }

    /// Get the group_id for a video (None if ungrouped).
    pub fn get_video_group_id(&self, video_id: &str) -> Result<Option<String>> {
        let conn = self.get_connection()?;
        let result: Option<String> = conn
            .query_row(
                "SELECT group_id FROM videos WHERE id = ?",
                [video_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .flatten();
        Ok(result)
    }

    // --- Proxy relationships ---

    /// Link `proxy_id` to `original_id` in the proxy_links junction
    /// table. `confidence` is the thumb-similarity score (or 1.0 for
    /// ReelVault-generated / user-marked proxies). `auto_detected`
    /// distinguishes scanner inferences from user/system marks so the
    /// UI can render them differently.
    ///
    /// Additive: a proxy can be linked to many masters. Re-calling
    /// with the same pair updates the confidence + auto_detected flag
    /// in place (`INSERT OR REPLACE`).
    ///
    /// Also writes a denormalized pointer into `videos.proxy_of` so
    /// `WHERE proxy_of IS NULL` (the cheap "is this row a proxy" gate
    /// used by detection filters) keeps working. The denormalized
    /// pointer reflects whichever master was most recently linked —
    /// callers that need the full master set should query the
    /// junction table directly via [`Self::list_masters_for_proxy`].
    pub fn set_proxy_of(
        &self,
        proxy_id: &str,
        original_id: &str,
        confidence: f64,
        auto_detected: bool,
    ) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "INSERT OR REPLACE INTO proxy_links (master_id, proxy_id, confidence, auto_detected)
             VALUES (?, ?, ?, ?)",
            params![original_id, proxy_id, confidence, auto_detected as i32],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        conn.execute(
            "UPDATE videos
             SET proxy_of = ?, proxy_confidence = ?, proxy_auto_detected = ?
             WHERE id = ?",
            params![original_id, confidence, auto_detected as i32, proxy_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        // A proxy must not also belong to a stack. If this video is currently
        // in a group, evict it now. If the group collapses to a single member
        // after the eviction, dissolve the group entirely so the last remaining
        // member becomes a standalone card.
        let group_id: Option<String> = conn
            .query_row(
                "SELECT group_id FROM videos WHERE id = ?",
                [proxy_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .flatten();

        if let Some(gid) = group_id {
            conn.execute(
                "UPDATE videos SET group_id = NULL WHERE id = ?",
                [proxy_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

            let remaining: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM videos WHERE group_id = ? AND deleted_at IS NULL",
                    [&gid],
                    |row| row.get(0),
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

            if remaining <= 1 {
                conn.execute(
                    "UPDATE videos SET group_id = NULL WHERE group_id = ?",
                    [&gid],
                )
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                conn.execute("DELETE FROM video_groups WHERE id = ?", [&gid])
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            }
        }

        Ok(())
    }

    /// Manually attach proxies — the proxy-world analogue of
    /// [`Self::create_group`] ("combine into stack"). From `video_ids`,
    /// choose the highest-resolution member as the master (ties broken by
    /// larger file on disk, then by the caller's order) and link every other
    /// id as a *manual* proxy of it (confidence 1.0, auto_detected = false).
    /// Returns `(master_id, proxies_attached)`.
    ///
    /// This is the same master/proxy relationship the auto-detector
    /// ([`crate::proxies`]) infers — "lower-resolution stand-in for the
    /// higher-resolution original" — applied by hand to mop up the pairs it
    /// missed. The master-picking rule mirrors the detector's bucket sort
    /// (descending pixels, then descending file size; see
    /// [`crate::proxies::is_master_of`]). Like [`Self::set_proxy_of`], each
    /// attached proxy is evicted from any stack it belonged to (a video can't
    /// be both a stack member and a proxy).
    ///
    /// Errors with [`ReelVaultError::InvalidRequest`] when fewer than two
    /// distinct videos are supplied, when an id isn't in the catalog, or when
    /// the chosen master is itself a proxy — attaching proxies *to* a proxy
    /// would create a confusing proxy-of-a-proxy chain, so the user should
    /// target the real original instead.
    pub fn attach_proxies(&self, video_ids: &[String]) -> Result<(String, usize)> {
        // De-dup while preserving the caller's order so the first-listed id
        // wins any full pixel+size tie deterministically (mirrors
        // create_group's "fall back to the first explicit input").
        let mut seen = std::collections::HashSet::new();
        let ids: Vec<&String> = video_ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .collect();
        if ids.len() < 2 {
            return Err(ReelVaultError::InvalidRequest(
                "Attaching proxies needs at least 2 videos".to_string(),
            ));
        }

        // Resolution + size + proxy status for each selection. Scope the read
        // connection so it's released before the set_proxy_of writes below.
        struct AttachRow {
            id: String,
            pixels: i64,
            file_size: i64,
            is_proxy: bool,
        }
        let rows: Vec<AttachRow> = {
            let conn = self.get_connection()?;
            let mut rows = Vec::with_capacity(ids.len());
            for id in &ids {
                let row = conn
                    .query_row(
                        "SELECT COALESCE(m.width, 0), COALESCE(m.height, 0),
                                COALESCE(v.file_size_bytes, 0), v.proxy_of
                         FROM videos v
                         LEFT JOIN metadata m ON v.id = m.video_id
                         WHERE v.id = ?",
                        params![id],
                        |r| {
                            let w: i64 = r.get(0)?;
                            let h: i64 = r.get(1)?;
                            Ok(AttachRow {
                                id: (*id).clone(),
                                pixels: w * h,
                                file_size: r.get(2)?,
                                is_proxy: r.get::<_, Option<String>>(3)?.is_some(),
                            })
                        },
                    )
                    .optional()
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                match row {
                    Some(r) => rows.push(r),
                    None => {
                        return Err(ReelVaultError::InvalidRequest(format!(
                            "Video {id} not found"
                        )))
                    }
                }
            }
            rows
        };

        // Master = most pixels, then largest file. Only replace on a strict
        // win so the earliest-listed id keeps a full tie.
        let mut master_idx = 0usize;
        for i in 1..rows.len() {
            if (rows[i].pixels, rows[i].file_size)
                > (rows[master_idx].pixels, rows[master_idx].file_size)
            {
                master_idx = i;
            }
        }
        if rows[master_idx].is_proxy {
            return Err(ReelVaultError::InvalidRequest(
                "The highest-resolution selected video is itself a proxy; \
                 attach to its original instead"
                    .to_string(),
            ));
        }
        let master_id = rows[master_idx].id.clone();
        tracing::info!(
            count = rows.len(),
            master = %master_id,
            "attach/attach_proxies: chose master, linking remaining as proxies"
        );

        // Link every non-master selection under the master. set_proxy_of opens
        // its own connection and handles stack-eviction per proxy.
        let mut attached = 0usize;
        for (i, r) in rows.iter().enumerate() {
            if i == master_idx {
                continue;
            }
            self.set_proxy_of(&r.id, &master_id, 1.0, false)?;
            attached += 1;
        }
        tracing::info!(
            master = %master_id,
            attached,
            "attach/attach_proxies: complete"
        );
        Ok((master_id, attached))
    }

    /// Remove one specific master/proxy pair from the junction table.
    /// If no links remain for `proxy_id` afterwards, the denormalized
    /// `videos.proxy_of` columns are cleared as well so the row stops
    /// reading as a proxy. When some links remain, `videos.proxy_of`
    /// is re-pointed to any remaining master (lexicographically
    /// smallest, for determinism).
    pub fn remove_proxy_link(&self, master_id: &str, proxy_id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "DELETE FROM proxy_links WHERE master_id = ? AND proxy_id = ?",
            params![master_id, proxy_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        // Find a remaining master (if any) to keep the denormalized
        // pointer in sync.  The MIN() picks deterministically so
        // multiple clients see the same primary.
        let remaining: Option<(String, Option<f64>, i32)> = conn
            .query_row(
                "SELECT master_id, confidence, auto_detected
                 FROM proxy_links
                 WHERE proxy_id = ?
                 ORDER BY master_id
                 LIMIT 1",
                [proxy_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        if let Some((m, conf, auto)) = remaining {
            conn.execute(
                "UPDATE videos
                 SET proxy_of = ?, proxy_confidence = ?, proxy_auto_detected = ?
                 WHERE id = ?",
                params![m, conf, auto, proxy_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        } else {
            conn.execute(
                "UPDATE videos
                 SET proxy_of = NULL, proxy_confidence = NULL, proxy_auto_detected = 0
                 WHERE id = ?",
                [proxy_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }
        Ok(())
    }

    /// List every proxy linked to `video_id` via the proxy_links
    /// junction table. Returns the proxy rows + the link's confidence
    /// + auto-detected flag, sorted by descending pixel count so the
    ///
    /// highest-res proxy comes first.
    pub fn list_proxies(&self, video_id: &str) -> Result<Vec<ProxyRecord>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT v.id, v.filename, v.path, v.file_size_bytes,
                        COALESCE(m.width, 0), COALESCE(m.height, 0),
                        pl.confidence, pl.auto_detected, COALESCE(m.codec_video, '')
                 FROM proxy_links pl
                 JOIN videos v ON pl.proxy_id = v.id
                 LEFT JOIN metadata m ON v.id = m.video_id
                 WHERE pl.master_id = ? AND v.deleted_at IS NULL
                 ORDER BY (COALESCE(m.width,0) * COALESCE(m.height,0)) DESC",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map([video_id], |row| {
                Ok(ProxyRecord {
                    id: row.get(0)?,
                    filename: row.get(1)?,
                    path: row.get(2)?,
                    file_size_bytes: row.get(3)?,
                    width: row.get(4)?,
                    height: row.get(5)?,
                    proxy_confidence: row.get::<_, Option<f64>>(6)?.unwrap_or(0.0),
                    auto_detected: row.get::<_, i32>(7)? != 0,
                    codec_video: row.get(8)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows)
    }

    /// List every master that `proxy_video_id` is linked to. The
    /// inverse of [`Self::list_proxies`]. Sorted by descending pixel
    /// count so the highest-res master comes first.
    pub fn list_masters_for_proxy(&self, proxy_video_id: &str) -> Result<Vec<ProxyRecord>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT v.id, v.filename, v.path, v.file_size_bytes,
                        COALESCE(m.width, 0), COALESCE(m.height, 0),
                        pl.confidence, pl.auto_detected, COALESCE(m.codec_video, '')
                 FROM proxy_links pl
                 JOIN videos v ON pl.master_id = v.id
                 LEFT JOIN metadata m ON v.id = m.video_id
                 WHERE pl.proxy_id = ? AND v.deleted_at IS NULL
                 ORDER BY (COALESCE(m.width,0) * COALESCE(m.height,0)) DESC",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map([proxy_video_id], |row| {
                Ok(ProxyRecord {
                    id: row.get(0)?,
                    filename: row.get(1)?,
                    path: row.get(2)?,
                    file_size_bytes: row.get(3)?,
                    width: row.get(4)?,
                    height: row.get(5)?,
                    proxy_confidence: row.get::<_, Option<f64>>(6)?.unwrap_or(0.0),
                    auto_detected: row.get::<_, i32>(7)? != 0,
                    codec_video: row.get(8)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows)
    }

    /// Ids of every video already joined to `video_id` by a proxy edge, in
    /// either direction — its masters *and* its proxies.
    ///
    /// The incremental detector uses this to skip pairs it has already
    /// decided: on a re-scan every file is re-probed and re-submitted, so a
    /// master with five attached proxies would otherwise re-decode eleven
    /// JPEGs per side to re-confirm five links that already exist. Both
    /// columns are indexed (`idx_proxy_links_master` /
    /// `idx_proxy_links_proxy`), so this is two index probes.
    pub fn proxy_link_partners(&self, video_id: &str) -> Result<HashSet<String>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT proxy_id FROM proxy_links WHERE master_id = ?1
                 UNION
                 SELECT master_id FROM proxy_links WHERE proxy_id = ?1",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let ids = stmt
            .query_map([video_id], |row| row.get::<_, String>(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<HashSet<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(ids)
    }

    /// What is this video a proxy for, if anything?
    pub fn get_proxy_target(&self, video_id: &str) -> Result<Option<String>> {
        let conn = self.get_connection()?;
        let result: Option<String> = conn
            .query_row(
                "SELECT proxy_of FROM videos WHERE id = ?",
                [video_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .flatten();
        Ok(result)
    }

    /// Clear *all* proxy links for `video_id` (the row stops being a
    /// proxy of anything). Used when the user fully un-marks a proxy
    /// — for breaking just one specific master/proxy pair see
    /// [`Self::remove_proxy_link`].
    pub fn clear_proxy_of(&self, video_id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "DELETE FROM proxy_links WHERE proxy_id = ?",
            [video_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        conn.execute(
            "UPDATE videos
             SET proxy_of = NULL, proxy_confidence = NULL, proxy_auto_detected = 0
             WHERE id = ?",
            [video_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    /// Candidate rows used by the proxy auto-detector. Returns every
    /// video in the catalog regardless of existing proxy_links: with
    /// many-to-many proxy relationships, a video that's already a
    /// proxy of one master can still be linked to additional masters
    /// that arrive later, and a master can pick up more proxies as
    /// new lower-resolution variants appear. The detection algorithm
    /// itself decides masters vs proxies from pixel counts.
    pub fn list_for_proxy_detection(&self) -> Result<Vec<ProxyDetectCandidate>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT v.id, v.filename, v.path, v.group_id,
                        COALESCE(m.width, 0), COALESCE(m.height, 0),
                        COALESCE(m.fps, 0), COALESCE(m.frame_count, 0),
                        COALESCE(m.camera_model, ''),
                        COALESCE(v.file_size_bytes, 0),
                        COALESCE(m.audio_channels, 0),
                        v.proxy_of IS NOT NULL
                 FROM videos v LEFT JOIN metadata m ON v.id = m.video_id
                 WHERE v.deleted_at IS NULL",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let path: String = row.get(2)?;
                let parent_dir = std::path::Path::new(&path)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("")
                    .to_string();
                Ok(ProxyDetectCandidate {
                    id: row.get(0)?,
                    filename: row.get(1)?,
                    path,
                    parent_dir,
                    group_id: row.get(3)?,
                    width: row.get(4)?,
                    height: row.get(5)?,
                    fps: row.get(6)?,
                    frame_count: row.get(7)?,
                    camera_model: row.get(8)?,
                    file_size_bytes: row.get(9)?,
                    audio_channels: row.get(10)?,
                    already_proxy: row.get(11)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows)
    }

    /// Proxy-detection candidates restricted to a subtree of the catalog.
    ///
    /// Used by per-directory refreshes so we don't redo the whole library's
    /// pairwise comparisons just because one location was rescanned. Returns
    /// every video whose `v.path` lives under `base_path/`, **plus** every
    /// video that shares a `group_id` with one of those — group buckets span
    /// directories, so a freshly-rescanned member needs its grouped siblings
    /// (which may live elsewhere on disk) loaded as candidates too.
    ///
    /// Uses the same half-open prefix range trick as
    /// [`Self::list_proxy_candidates_in_dir`] so SQLite can use
    /// the `path` UNIQUE autoindex instead of scanning the table.
    pub fn list_for_proxy_detection_under_path(
        &self,
        base_path: &str,
    ) -> Result<Vec<ProxyDetectCandidate>> {
        let conn = self.get_connection()?;
        let (lower, upper) = path_prefix_range(&(base_path.trim_end_matches('/').to_string() + "/"));
        let mut stmt = conn
            .prepare(
                "SELECT v.id, v.filename, v.path, v.group_id,
                        COALESCE(m.width, 0), COALESCE(m.height, 0),
                        COALESCE(m.fps, 0), COALESCE(m.frame_count, 0),
                        COALESCE(m.camera_model, ''),
                        COALESCE(v.file_size_bytes, 0),
                        COALESCE(m.audio_channels, 0),
                        v.proxy_of IS NOT NULL
                 FROM videos v LEFT JOIN metadata m ON v.id = m.video_id
                 WHERE v.deleted_at IS NULL
                   AND ((v.path >= ?1 AND v.path < ?2)
                    OR (v.group_id IS NOT NULL
                        AND v.group_id IN (
                            SELECT DISTINCT v2.group_id
                            FROM videos v2
                            WHERE v2.group_id IS NOT NULL
                              AND v2.deleted_at IS NULL
                              AND v2.path >= ?1 AND v2.path < ?2
                        )))",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map(params![lower, upper], |row| {
                let path: String = row.get(2)?;
                let parent_dir = std::path::Path::new(&path)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("")
                    .to_string();
                Ok(ProxyDetectCandidate {
                    id: row.get(0)?,
                    filename: row.get(1)?,
                    path,
                    parent_dir,
                    group_id: row.get(3)?,
                    width: row.get(4)?,
                    height: row.get(5)?,
                    fps: row.get(6)?,
                    frame_count: row.get(7)?,
                    camera_model: row.get(8)?,
                    file_size_bytes: row.get(9)?,
                    audio_channels: row.get(10)?,
                    already_proxy: row.get(11)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows)
    }

    /// Fetch the proxy-detection candidate row for a single video — the
    /// per-video equivalent of [`Self::list_for_proxy_detection`].
    /// Returns `None` when the row is missing entirely. Already-linked
    /// proxies still come back so the incremental worker can consider
    /// them as candidates for new master pairings.
    pub fn get_proxy_candidate(&self, video_id: &str) -> Result<Option<ProxyDetectCandidate>> {
        let conn = self.get_connection()?;
        let result = conn
            .query_row(
                "SELECT v.id, v.filename, v.path, v.group_id,
                        COALESCE(m.width, 0), COALESCE(m.height, 0),
                        COALESCE(m.fps, 0), COALESCE(m.frame_count, 0),
                        COALESCE(m.camera_model, ''),
                        COALESCE(v.file_size_bytes, 0),
                        COALESCE(m.audio_channels, 0),
                        v.proxy_of IS NOT NULL
                 FROM videos v LEFT JOIN metadata m ON v.id = m.video_id
                 WHERE v.id = ?",
                [video_id],
                |row| {
                    let path: String = row.get(2)?;
                    let parent_dir = std::path::Path::new(&path)
                        .parent()
                        .and_then(|p| p.to_str())
                        .unwrap_or("")
                        .to_string();
                    Ok(ProxyDetectCandidate {
                        id: row.get(0)?,
                        filename: row.get(1)?,
                        path,
                        parent_dir,
                        group_id: row.get(3)?,
                        width: row.get(4)?,
                        height: row.get(5)?,
                        fps: row.get(6)?,
                        frame_count: row.get(7)?,
                        camera_model: row.get(8)?,
                        file_size_bytes: row.get(9)?,
                        audio_channels: row.get(10)?,
                        already_proxy: row.get(11)?,
                    })
                },
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(result)
    }

    /// Proxy-detection candidates that share a parent directory with
    /// the given path. Used by the incremental post-index worker to
    /// find a new video's bucket-mates without re-loading the entire
    /// catalog. Excludes the video itself; *includes* rows already
    /// linked as proxies so the worker can attach a freshly-indexed
    /// master to existing proxies it matches.
    ///
    /// Uses a half-open range query on `v.path` so SQLite can use
    /// the `path` UNIQUE autoindex rather than a full table scan — important
    /// when this is called per-video during a scan. The Rust-side
    /// post-filter eliminates rows in *nested* subdirectories that
    /// share the same prefix.
    pub fn list_proxy_candidates_in_dir(
        &self,
        parent_dir: &str,
        exclude_id: &str,
    ) -> Result<Vec<ProxyDetectCandidate>> {
        let conn = self.get_connection()?;
        let (lower, upper) = path_prefix_range(&(parent_dir.to_string() + "/"));
        let mut stmt = conn
            .prepare(
                "SELECT v.id, v.filename, v.path, v.group_id,
                        COALESCE(m.width, 0), COALESCE(m.height, 0),
                        COALESCE(m.fps, 0), COALESCE(m.frame_count, 0),
                        COALESCE(m.camera_model, ''),
                        COALESCE(v.file_size_bytes, 0),
                        COALESCE(m.audio_channels, 0),
                        v.proxy_of IS NOT NULL
                 FROM videos v LEFT JOIN metadata m ON v.id = m.video_id
                 WHERE v.id != ?
                   AND v.deleted_at IS NULL
                   AND v.path >= ? AND v.path < ?",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map(params![exclude_id, lower, upper], |row| {
                let path: String = row.get(2)?;
                let parent_dir = std::path::Path::new(&path)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("")
                    .to_string();
                Ok(ProxyDetectCandidate {
                    id: row.get(0)?,
                    filename: row.get(1)?,
                    path,
                    parent_dir,
                    group_id: row.get(3)?,
                    width: row.get(4)?,
                    height: row.get(5)?,
                    fps: row.get(6)?,
                    frame_count: row.get(7)?,
                    camera_model: row.get(8)?,
                    file_size_bytes: row.get(9)?,
                    audio_channels: row.get(10)?,
                    already_proxy: row.get(11)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        // The range query also matches nested subdirectories — keep
        // only rows whose computed parent_dir matches exactly.
        let rows = rows
            .into_iter()
            .filter(|c| c.parent_dir == parent_dir)
            .collect();
        Ok(rows)
    }

    /// Proxy-detection candidates that belong to a given group.
    /// Excludes the video itself; includes already-linked proxies so
    /// the worker can attach additional masters where appropriate.
    pub fn list_proxy_candidates_in_group(
        &self,
        group_id: &str,
        exclude_id: &str,
    ) -> Result<Vec<ProxyDetectCandidate>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT v.id, v.filename, v.path, v.group_id,
                        COALESCE(m.width, 0), COALESCE(m.height, 0),
                        COALESCE(m.fps, 0), COALESCE(m.frame_count, 0),
                        COALESCE(m.camera_model, ''),
                        COALESCE(v.file_size_bytes, 0),
                        COALESCE(m.audio_channels, 0),
                        v.proxy_of IS NOT NULL
                 FROM videos v LEFT JOIN metadata m ON v.id = m.video_id
                 WHERE v.group_id = ?
                   AND v.deleted_at IS NULL
                   AND v.id != ?",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map(params![group_id, exclude_id], |row| {
                let path: String = row.get(2)?;
                let parent_dir = std::path::Path::new(&path)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("")
                    .to_string();
                Ok(ProxyDetectCandidate {
                    id: row.get(0)?,
                    filename: row.get(1)?,
                    path,
                    parent_dir,
                    group_id: row.get(3)?,
                    width: row.get(4)?,
                    height: row.get(5)?,
                    fps: row.get(6)?,
                    frame_count: row.get(7)?,
                    camera_model: row.get(8)?,
                    file_size_bytes: row.get(9)?,
                    audio_channels: row.get(10)?,
                    already_proxy: row.get(11)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(rows)
    }

    /// Fetch the auto-grouping candidate row for a single video — the
    /// per-video equivalent of [`Self::list_for_auto_grouping`].
    pub fn get_group_candidate(&self, video_id: &str) -> Result<Option<AutoGroupCandidate>> {
        let conn = self.get_connection()?;
        let result = conn
            .query_row(
                "SELECT v.id, v.filename, v.path, v.group_id,
                        COALESCE(m.duration_ms, 0), COALESCE(m.frame_count, 0),
                        COALESCE(m.width, 0), COALESCE(m.height, 0),
                        COALESCE(m.fps, 0),
                        COALESCE(m.camera_model, ''),
                        COALESCE(strftime('%s', v.modified_at) * 1000, 0)
                 FROM videos v LEFT JOIN metadata m ON v.id = m.video_id
                 WHERE v.id = ? AND v.proxy_of IS NULL AND v.deleted_at IS NULL",
                [video_id],
                |row| {
                    let path: String = row.get(2)?;
                    let parent_dir = std::path::Path::new(&path)
                        .parent()
                        .and_then(|p| p.to_str())
                        .unwrap_or("")
                        .to_string();
                    Ok(AutoGroupCandidate {
                        id: row.get(0)?,
                        filename: row.get(1)?,
                        parent_dir,
                        group_id: row.get(3)?,
                        duration_ms: row.get(4)?,
                        frame_count: row.get(5)?,
                        width: row.get(6)?,
                        height: row.get(7)?,
                        fps: row.get(8)?,
                        camera_model: row.get(9)?,
                        modified_at_ms: row.get(10)?,
                    })
                },
            )
            .optional()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(result)
    }

    /// Auto-grouping candidates that share a parent directory — used by
    /// the post-index worker to evaluate a single new video against its
    /// potential siblings without scanning the whole catalog.
    /// Excludes the video itself; includes already-grouped videos (so
    /// the worker can choose to join an existing group).
    ///
    /// Uses the same half-open range query on `v.path` as
    /// [`Self::list_proxy_candidates_in_dir`] so SQLite can use
    /// the `path` UNIQUE autoindex and the call is cheap per-video.
    pub fn list_group_candidates_in_dir(
        &self,
        parent_dir: &str,
        exclude_id: &str,
    ) -> Result<Vec<AutoGroupCandidate>> {
        let conn = self.get_connection()?;
        let (lower, upper) = path_prefix_range(&(parent_dir.to_string() + "/"));
        let mut stmt = conn
            .prepare(
                "SELECT v.id, v.filename, v.path, v.group_id,
                        COALESCE(m.duration_ms, 0), COALESCE(m.frame_count, 0),
                        COALESCE(m.width, 0), COALESCE(m.height, 0),
                        COALESCE(m.fps, 0),
                        COALESCE(m.camera_model, ''),
                        COALESCE(strftime('%s', v.modified_at) * 1000, 0)
                 FROM videos v LEFT JOIN metadata m ON v.id = m.video_id
                 WHERE v.proxy_of IS NULL
                   AND v.deleted_at IS NULL
                   AND v.id != ?
                   AND v.path >= ? AND v.path < ?",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map(params![exclude_id, lower, upper], |row| {
                let path: String = row.get(2)?;
                let parent_dir = std::path::Path::new(&path)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("")
                    .to_string();
                Ok(AutoGroupCandidate {
                    id: row.get(0)?,
                    filename: row.get(1)?,
                    parent_dir,
                    group_id: row.get(3)?,
                    duration_ms: row.get(4)?,
                    frame_count: row.get(5)?,
                    width: row.get(6)?,
                    height: row.get(7)?,
                    fps: row.get(8)?,
                    camera_model: row.get(9)?,
                    modified_at_ms: row.get(10)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = rows
            .into_iter()
            .filter(|c| c.parent_dir == parent_dir)
            .collect();
        Ok(rows)
    }

    /// Add a video to an existing group. No-op if the video is already
    /// a member. Used by the incremental post-index worker when a new
    /// video matches an existing group instead of forming a fresh one.
    pub fn add_video_to_group(&self, group_id: &str, video_id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "UPDATE videos SET group_id = ? WHERE id = ?",
            params![group_id, video_id],
        )
        .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    /// Re-point every proxy currently linked to `old_anchor_id` so
    /// that it's *also* linked to `new_anchor_id`. Used when the
    /// incremental post-index worker promotes a freshly-indexed
    /// higher-resolution sibling above an existing anchor.
    ///
    /// Additive semantics now that proxies can have many masters:
    /// existing `(old_anchor, proxy)` rows are preserved, and new
    /// `(new_anchor, proxy)` rows are inserted alongside them. The
    /// denormalized `videos.proxy_of` field still gets rewritten so
    /// callers who only look at the single-master pointer see the new
    /// anchor.
    ///
    /// Returns the number of new junction rows inserted (i.e. the
    /// number of old proxies that didn't already have a link to the
    /// new anchor).
    pub fn repoint_proxies(&self, old_anchor_id: &str, new_anchor_id: &str) -> Result<usize> {
        let conn = self.get_connection()?;
        let n = conn
            .execute(
                "INSERT OR IGNORE INTO proxy_links (master_id, proxy_id, confidence, auto_detected)
                 SELECT ?, proxy_id, confidence, auto_detected
                 FROM proxy_links
                 WHERE master_id = ?",
                params![new_anchor_id, old_anchor_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        conn.execute(
                "UPDATE videos SET proxy_of = ? WHERE proxy_of = ?",
                params![new_anchor_id, old_anchor_id],
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(n)
    }

    /// Fetch all (video_id, filename, base_name_candidate, duration_ms, width, height, fps,
    /// parent_dir, group_id) tuples — used by auto-grouping.
    pub fn list_for_auto_grouping(&self) -> Result<Vec<AutoGroupCandidate>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT v.id, v.filename, v.path, v.group_id,
                        COALESCE(m.duration_ms, 0), COALESCE(m.frame_count, 0),
                        COALESCE(m.width, 0), COALESCE(m.height, 0),
                        COALESCE(m.fps, 0),
                        COALESCE(m.camera_model, ''),
                        COALESCE(strftime('%s', v.modified_at) * 1000, 0)
                 FROM videos v LEFT JOIN metadata m ON v.id = m.video_id
                 WHERE v.proxy_of IS NULL AND v.deleted_at IS NULL",
            )
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        let rows = stmt
            .query_map([], |row| {
                let path: String = row.get(2)?;
                let parent_dir = std::path::Path::new(&path)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("")
                    .to_string();
                Ok(AutoGroupCandidate {
                    id: row.get(0)?,
                    filename: row.get(1)?,
                    parent_dir,
                    group_id: row.get(3)?,
                    duration_ms: row.get(4)?,
                    frame_count: row.get(5)?,
                    width: row.get(6)?,
                    height: row.get(7)?,
                    fps: row.get(8)?,
                    camera_model: row.get(9)?,
                    modified_at_ms: row.get(10)?,
                })
            })
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;

        Ok(rows)
    }

    // ── Catalog Sync helpers ──────────────────────────────────────────────────

    /// Record (or update) a sync link between a local video and a remote peer video.
    pub fn add_sync_link(&self, params: &SyncLinkParams) -> Result<()> {
        let conn = self.get_connection()?;
        let id = uuid::Uuid::new_v4().to_string();
        let now_ms = now_ms();
        conn.execute(
            "INSERT INTO sync_links (id, local_video_id, peer_key, remote_video_id, origin_hash, is_derived, derived_height, last_synced_ms, local_rev_at_sync, remote_rev_at_sync)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(peer_key, remote_video_id) DO UPDATE SET
               local_video_id = excluded.local_video_id,
               origin_hash = COALESCE(excluded.origin_hash, sync_links.origin_hash),
               is_derived = excluded.is_derived,
               derived_height = excluded.derived_height,
               last_synced_ms = excluded.last_synced_ms,
               local_rev_at_sync = excluded.local_rev_at_sync,
               remote_rev_at_sync = excluded.remote_rev_at_sync",
            rusqlite::params![
                id,
                &params.local_video_id,
                &params.peer_key,
                &params.remote_video_id,
                &params.origin_hash,
                params.is_derived as i32,
                params.derived_height,
                now_ms,
                params.local_rev,
                params.remote_rev
            ],
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    pub fn find_sync_link_by_remote(&self, peer_key: &str, remote_video_id: &str) -> Result<Option<SyncLink>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, local_video_id, peer_key, remote_video_id, origin_hash, is_derived, derived_height, last_synced_ms, local_rev_at_sync, remote_rev_at_sync
             FROM sync_links WHERE peer_key = ?1 AND remote_video_id = ?2 LIMIT 1"
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        stmt.query_row(rusqlite::params![peer_key, remote_video_id], |row| {
            Ok(SyncLink {
                id: row.get(0)?,
                local_video_id: row.get(1)?,
                peer_key: row.get(2)?,
                remote_video_id: row.get(3)?,
                origin_hash: row.get(4)?,
                is_derived: row.get::<_, i32>(5)? != 0,
                derived_height: row.get(6)?,
                last_synced_ms: row.get(7)?,
                local_rev_at_sync: row.get(8)?,
                remote_rev_at_sync: row.get(9)?,
            })
        }).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))
    }

    pub fn find_sync_link_by_local(&self, local_video_id: &str, peer_key: &str) -> Result<Option<SyncLink>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, local_video_id, peer_key, remote_video_id, origin_hash, is_derived, derived_height, last_synced_ms, local_rev_at_sync, remote_rev_at_sync
             FROM sync_links WHERE local_video_id = ?1 AND peer_key = ?2 LIMIT 1"
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        stmt.query_row(rusqlite::params![local_video_id, peer_key], |row| {
            Ok(SyncLink {
                id: row.get(0)?,
                local_video_id: row.get(1)?,
                peer_key: row.get(2)?,
                remote_video_id: row.get(3)?,
                origin_hash: row.get(4)?,
                is_derived: row.get::<_, i32>(5)? != 0,
                derived_height: row.get(6)?,
                last_synced_ms: row.get(7)?,
                local_rev_at_sync: row.get(8)?,
                remote_rev_at_sync: row.get(9)?,
            })
        }).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))
    }

    pub fn lookup_by_content_hash(&self, hashes: &[String]) -> Result<Vec<ContentHashHit>> {
        if hashes.is_empty() { return Ok(vec![]); }
        let conn = self.get_connection()?;
        let placeholders: Vec<_> = (1..=hashes.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "SELECT v.content_hash, v.id, v.marks_rev, m.duration_ms, m.creation_date
             FROM videos v
             LEFT JOIN metadata m ON m.video_id = v.id
             WHERE v.content_hash IN ({}) AND v.is_derived = 0 AND v.proxy_of IS NULL AND v.deleted_at IS NULL",
            placeholders.join(",")
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let params: Vec<&dyn rusqlite::types::ToSql> = hashes.iter().map(|h| h as &dyn rusqlite::types::ToSql).collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok(ContentHashHit {
                content_hash: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                video_id: row.get(1)?,
                marks_rev: row.get(2)?,
                duration_ms: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                creation_date_ms: 0, // parse from TEXT later if needed
            })
        }).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let mut results = Vec::new();
        for row in rows { results.push(row.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?); }
        Ok(results)
    }

    pub fn set_content_hash(&self, video_id: &str, hash: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute("UPDATE videos SET content_hash = ?1 WHERE id = ?2", rusqlite::params![hash, video_id])
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    pub fn get_unhashed_originals(&self, limit: usize) -> Result<Vec<(String, String)>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, path FROM videos WHERE content_hash IS NULL AND is_derived = 0 AND proxy_of IS NULL LIMIT ?1"
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt.query_map(rusqlite::params![limit as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows { out.push(row.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?); }
        Ok(out)
    }

    pub fn get_video_catalog_data(&self, video_id: &str) -> Result<Option<VideoCatalogData>> {
        let conn = self.get_connection()?;
        let marks_rev: Option<i64> = conn.query_row(
            "SELECT marks_rev FROM videos WHERE id = ?1", rusqlite::params![video_id],
            |r| r.get(0)
        ).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let Some(marks_rev) = marks_rev else { return Ok(None); };

        // Tags
        let mut stmt = conn.prepare(
            "SELECT t.name, t.color FROM tags t JOIN video_tags vt ON vt.tag_id = t.id WHERE vt.video_id = ?1"
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let tag_rows: Vec<(String, Option<String>)> = stmt.query_map(rusqlite::params![video_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        }).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?.filter_map(|r| r.ok()).collect();

        // Manual collections
        let mut stmt2 = conn.prepare(
            "SELECT c.name FROM collections c JOIN collection_members cm ON cm.collection_id = c.id WHERE cm.video_id = ?1 AND c.is_smart = 0"
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let collections: Vec<String> = stmt2.query_map(rusqlite::params![video_id], |r| r.get(0))
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?.filter_map(|r| r.ok()).collect();

        // Smart collections containing this video
        let mut stmt3 = conn.prepare(
            "SELECT c.name, c.filter_json FROM collections c JOIN collection_members cm ON cm.collection_id = c.id WHERE cm.video_id = ?1 AND c.is_smart = 1"
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let smart: Vec<(String, String)> = stmt3.query_map(rusqlite::params![video_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default()))
        }).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?.filter_map(|r| r.ok()).collect();

        // User marks
        let marks = conn.query_row(
            "SELECT rating, color_label FROM video_user_marks WHERE video_id = ?1",
            rusqlite::params![video_id],
            |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1)?))
        ).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let (rating, color_label) = marks.unwrap_or((0, String::new()));

        // Notes
        let notes: Option<String> = conn.query_row(
            "SELECT notes FROM video_notes WHERE video_id = ?1", rusqlite::params![video_id],
            |r| r.get(0)
        ).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?.flatten();

        // GPS + creation_date from metadata
        let meta_row = conn.query_row(
            "SELECT gps_latitude, gps_longitude, creation_date FROM metadata WHERE video_id = ?1",
            rusqlite::params![video_id],
            |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<f64>>(1)?, r.get::<_, Option<i64>>(2)?.map(|ms| ms.to_string())))
        ).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let (gps_lat, gps_lon, creation_date) = meta_row.unwrap_or((None, None, None));
        let has_gps = gps_lat.is_some() && gps_lon.is_some();

        // Group name + proxy_of
        let group_name: Option<String> = conn.query_row(
            "SELECT vg.name FROM videos v JOIN video_groups vg ON vg.id = v.group_id WHERE v.id = ?1",
            rusqlite::params![video_id],
            |r| r.get(0)
        ).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?.flatten();
        let proxy_of_id: Option<String> = conn.query_row(
            "SELECT proxy_of FROM videos WHERE id = ?1",
            rusqlite::params![video_id],
            |r| r.get(0)
        ).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?.flatten();

        Ok(Some(VideoCatalogData {
            marks_rev,
            tags: tag_rows.iter().map(|(n, _)| n.clone()).collect(),
            tag_colors: tag_rows.iter().map(|(_, c)| c.clone().unwrap_or_default()).collect(),
            collections,
            smart_collections: smart.into_iter().map(|(n, f)| SmartCollectionEntry { name: n, filter_json: f }).collect(),
            rating,
            color_label,
            notes: notes.unwrap_or_default(),
            creation_date_str: creation_date.unwrap_or_default(),
            gps_lat: gps_lat.unwrap_or(0.0),
            gps_lon: gps_lon.unwrap_or(0.0),
            has_gps,
            group_name: group_name.unwrap_or_default(),
            proxy_of_id: proxy_of_id.unwrap_or_default(),
        }))
    }

    pub fn apply_video_catalog_data(&self, video_id: &str, data: &VideoCatalogData) -> Result<()> {
        let conn = self.get_connection()?;

        // Tags — match by name, create if missing
        for (i, tag_name) in data.tags.iter().enumerate() {
            let color = data.tag_colors.get(i).and_then(|c| if c.is_empty() { None } else { Some(c.as_str()) });
            let tag_id: Option<String> = conn.query_row(
                "SELECT id FROM tags WHERE name = ?1", rusqlite::params![tag_name], |r| r.get(0)
            ).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            let tag_id = if let Some(id) = tag_id {
                id
            } else {
                let new_id = uuid::Uuid::new_v4().to_string();
                conn.execute("INSERT OR IGNORE INTO tags (id, name, color) VALUES (?1, ?2, ?3)",
                    rusqlite::params![new_id, tag_name, color])
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                conn.query_row("SELECT id FROM tags WHERE name = ?1", rusqlite::params![tag_name], |r| r.get(0))
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?
            };
            conn.execute("INSERT OR IGNORE INTO video_tags (video_id, tag_id) VALUES (?1, ?2)",
                rusqlite::params![video_id, tag_id])
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        // Manual collection membership
        for coll_name in &data.collections {
            let coll_id: Option<String> = conn.query_row(
                "SELECT id FROM collections WHERE name = ?1 AND is_smart = 0 LIMIT 1",
                rusqlite::params![coll_name], |r| r.get(0)
            ).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            let coll_id = if let Some(id) = coll_id {
                id
            } else {
                let new_id = uuid::Uuid::new_v4().to_string();
                conn.execute("INSERT INTO collections (id, name, is_smart) VALUES (?1, ?2, 0)",
                    rusqlite::params![new_id, coll_name])
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                new_id
            };
            conn.execute("INSERT OR IGNORE INTO collection_members (collection_id, video_id) VALUES (?1, ?2)",
                rusqlite::params![coll_id, video_id])
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        // Rating + color label
        if data.rating > 0 || !data.color_label.is_empty() {
            conn.execute(
                "INSERT INTO video_user_marks (video_id, rating, color_label) VALUES (?1, ?2, ?3)
                 ON CONFLICT(video_id) DO UPDATE SET rating = excluded.rating, color_label = excluded.color_label, updated_at = CURRENT_TIMESTAMP",
                rusqlite::params![video_id, data.rating, data.color_label])
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        // Notes
        if !data.notes.is_empty() {
            conn.execute(
                "INSERT INTO video_notes (video_id, notes) VALUES (?1, ?2)
                 ON CONFLICT(video_id) DO UPDATE SET notes = excluded.notes",
                rusqlite::params![video_id, data.notes])
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        // Group membership
        if !data.group_name.is_empty() {
            let group_id: Option<String> = conn.query_row(
                "SELECT id FROM video_groups WHERE name = ?1 LIMIT 1",
                rusqlite::params![data.group_name], |r| r.get(0)
            ).optional().map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
            let group_id = if let Some(id) = group_id {
                id
            } else {
                let new_id = uuid::Uuid::new_v4().to_string();
                conn.execute("INSERT INTO video_groups (id, name) VALUES (?1, ?2)",
                    rusqlite::params![new_id, data.group_name])
                    .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
                new_id
            };
            conn.execute(
                "UPDATE videos SET group_id = ?1 WHERE id = ?2 AND group_id IS NULL",
                rusqlite::params![group_id, video_id])
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        // Proxy link
        if !data.proxy_of_id.is_empty() {
            conn.execute(
                "UPDATE videos SET proxy_of = ?1 WHERE id = ?2",
                rusqlite::params![data.proxy_of_id, video_id])
                .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        }

        Ok(())
    }

    pub fn get_sync_manifest_page(
        &self,
        limit: usize,
        cursor: &str,
    ) -> Result<Vec<SyncManifestRow>> {
        let conn = self.get_connection()?;
        let streamable_subq = "(SELECT COUNT(*) > 0 FROM videos p \
                                INNER JOIN video_locations pl ON pl.video_id = p.id AND pl.is_online = 1 \
                                WHERE p.proxy_of = v.id) AS has_streamable_proxy";
        let sql = if cursor.is_empty() {
            format!(
                "SELECT v.id, v.content_hash, v.marks_rev, vl.file_size_bytes, m.duration_ms, v.filename, m.width, m.height, COALESCE(m.codec_video,''), v.is_derived, v.proxy_of, {streamable_subq}, v.deleted_at
                 FROM videos v
                 LEFT JOIN metadata m ON m.video_id = v.id
                 LEFT JOIN video_locations vl ON vl.video_id = v.id AND vl.is_online = 1
                 WHERE v.proxy_of IS NULL AND v.is_derived = 0
                 ORDER BY v.id ASC LIMIT {limit}"
            )
        } else {
            format!(
                "SELECT v.id, v.content_hash, v.marks_rev, vl.file_size_bytes, m.duration_ms, v.filename, m.width, m.height, COALESCE(m.codec_video,''), v.is_derived, v.proxy_of, {streamable_subq}, v.deleted_at
                 FROM videos v
                 LEFT JOIN metadata m ON m.video_id = v.id
                 LEFT JOIN video_locations vl ON vl.video_id = v.id AND vl.is_online = 1
                 WHERE v.proxy_of IS NULL AND v.is_derived = 0 AND v.id > '{cursor}'
                 ORDER BY v.id ASC LIMIT {limit}"
            )
        };
        let mut stmt = conn.prepare(&sql).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt.query_map([], |row| {
            Ok(SyncManifestRow {
                video_id: row.get(0)?,
                content_hash: row.get::<_, Option<String>>(1)?,
                marks_rev: row.get(2)?,
                size_bytes: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                duration_ms: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                filename: row.get(5)?,
                width: row.get::<_, Option<i32>>(6)?.unwrap_or(0),
                height: row.get::<_, Option<i32>>(7)?.unwrap_or(0),
                codec_video: row.get::<_, String>(8)?,
                is_derived: row.get::<_, i32>(9)? != 0,
                proxy_of: row.get::<_, Option<String>>(10)?,
                has_streamable_proxy: row.get::<_, i32>(11)? != 0,
                deleted_at: row.get::<_, Option<i64>>(12)?,
            })
        }).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows { out.push(row.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?); }
        Ok(out)
    }

    // Sync profile CRUD

    pub fn list_sync_profiles(&self) -> Result<Vec<SyncProfile>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare("SELECT id, name, peer_key, direction, filter_json, target_height, collection_resolutions, device_label, last_run_ms, created_ms, updated_ms FROM sync_profiles ORDER BY updated_ms DESC")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt.query_map([], |r| Ok(SyncProfile {
            id: r.get(0)?,
            name: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            peer_key: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            direction: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            filter_json: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            target_height: r.get::<_, Option<i32>>(5)?.unwrap_or(1080),
            collection_resolutions: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
            device_label: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
            last_run_ms: r.get::<_, Option<i64>>(8)?,
            created_ms: r.get::<_, Option<i64>>(9)?,
            updated_ms: r.get::<_, Option<i64>>(10)?,
        })).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows { out.push(row.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?); }
        Ok(out)
    }

    pub fn upsert_sync_profile(&self, p: &SyncProfile) -> Result<()> {
        let conn = self.get_connection()?;
        let now = now_ms();
        conn.execute(
            "INSERT INTO sync_profiles (id, name, peer_key, direction, filter_json, target_height, collection_resolutions, device_label, last_run_ms, created_ms, updated_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, peer_key=excluded.peer_key, direction=excluded.direction, filter_json=excluded.filter_json, target_height=excluded.target_height, collection_resolutions=excluded.collection_resolutions, device_label=excluded.device_label, last_run_ms=excluded.last_run_ms, updated_ms=excluded.updated_ms",
            rusqlite::params![p.id, p.name, p.peer_key, p.direction, p.filter_json, p.target_height, p.collection_resolutions, p.device_label, p.last_run_ms, p.created_ms.unwrap_or(now), now],
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    pub fn delete_sync_profile(&self, id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute("DELETE FROM sync_profiles WHERE id = ?1", rusqlite::params![id])
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    pub fn upsert_sync_run(&self, run: &SyncRun) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO sync_runs (id, profile_id, peer_key, direction, started_ms, finished_ms, state, total, completed, failed, conflicts)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(id) DO UPDATE SET finished_ms=excluded.finished_ms, state=excluded.state, total=excluded.total, completed=excluded.completed, failed=excluded.failed, conflicts=excluded.conflicts",
            rusqlite::params![run.id, run.profile_id, run.peer_key, run.direction, run.started_ms, run.finished_ms, run.state, run.total, run.completed, run.failed, run.conflicts],
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    pub fn upsert_sync_run_item(&self, item: &SyncRunItem) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO sync_run_items (run_id, source_video_id, action, status, content_hash, bytes_done, last_error)
             VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(run_id, source_video_id) DO UPDATE SET action=excluded.action, status=excluded.status, content_hash=excluded.content_hash, bytes_done=excluded.bytes_done, last_error=excluded.last_error",
            rusqlite::params![item.run_id, item.source_video_id, item.action, item.status, item.content_hash, item.bytes_done, item.last_error],
        ).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    pub fn get_sync_run_items(&self, run_id: &str) -> Result<Vec<SyncRunItem>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare("SELECT run_id, source_video_id, action, status, content_hash, bytes_done, last_error FROM sync_run_items WHERE run_id = ?1")
            .map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let rows = stmt.query_map(rusqlite::params![run_id], |r| Ok(SyncRunItem {
            run_id: r.get(0)?,
            source_video_id: r.get(1)?,
            action: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            status: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            content_hash: r.get(4)?,
            bytes_done: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
            last_error: r.get(6)?,
        })).map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows { out.push(row.map_err(|e| ReelVaultError::DatabaseError(e.to_string()))?); }
        Ok(out)
    }
}

// Data structures

#[derive(Debug, Clone)]
pub struct VideoRecord {
    pub id: String,
    pub path: String,
    pub filename: String,
    pub volume_id: Option<String>,
    pub hash: Option<String>,
    pub file_size_bytes: Option<i64>,
    pub indexed_at: i64,
    pub is_online: i32,
    pub is_derived: bool,
}

#[derive(Debug, Clone)]
pub struct TagRecord {
    pub id: String,
    pub name: String,
    pub color: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CollectionRecord {
    pub id: String,
    pub name: String,
    pub is_smart: bool,
    pub filter_json: Option<String>,
    /// Number of videos in the collection. For manual collections this is the
    /// `collection_members` row count; for smart collections it's left at 0
    /// here (members don't apply) and filled in from the saved filter elsewhere.
    pub video_count: i64,
}

#[derive(Debug, Clone)]
pub struct LibraryLocationRecord {
    pub id: String,
    pub path: String,
    pub recursive: bool,
    pub enabled: bool,
    pub last_scanned: Option<i64>,
}

/// One immediate child directory of a parent directory, as derived from
/// indexed video paths (not a filesystem listing). Powers the library
/// panel's expandable subdirectory tree.
#[derive(Debug, Clone, PartialEq)]
pub struct SubdirRecord {
    /// Full absolute path of the child directory.
    pub path: String,
    /// Recursive count of grid-visible (representative) videos under it.
    pub video_count: i64,
    /// Whether this child has child directories of its own containing
    /// grid-visible videos (i.e. it is itself expandable).
    pub has_subdirectories: bool,
}

/// A user-defined named place (e.g. "Home", "Yosemite Valley Visitor
/// Center"). Clients resolve a video's GPS into one of these by picking
/// the nearest entry within `radius_m`. The timestamps are Unix
/// milliseconds (UTC); SQLite returns them as 0 when unset.
#[derive(Debug, Clone)]
pub struct NamedLocationRecord {
    pub id: String,
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub radius_m: f64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// One geotagged video — what the global-map view needs to render a pin.
#[derive(Debug, Clone)]
pub struct VideoLocationRecord {
    pub id: String,
    pub filename: String,
    pub path: String,
    pub latitude: f64,
    pub longitude: f64,
    pub altitude: f64,
    pub has_thumbnail: bool,
}

#[derive(Debug, Clone)]
pub struct VideoGroupRecord {
    pub id: String,
    pub name: Option<String>,
    pub base_name: Option<String>,
    pub preferred_video_id: Option<String>,
}

/// One row from the `video_locations` table. A single logical video may have
/// multiple locations (copies in different watched directories). Tags, metadata,
/// and collections are keyed on `video_id` and survive any individual location
/// going offline.
#[derive(Debug, Clone)]
pub struct VideoLocation {
    pub id: String,
    pub video_id: String,
    pub path: String,
    pub filename: String,
    pub file_size_bytes: Option<i64>,
    pub is_online: bool,
    pub indexed_at: i64,
}

/// One row returned by [`Database::list_proxies`]. Bundles enough info
/// for the client to render a "proxies of this video" sub-list: filename,
/// path, resolution, on-disk size, plus the auto-detection metadata.
#[derive(Debug, Clone)]
pub struct ProxyRecord {
    pub id: String,
    pub filename: String,
    pub path: String,
    pub file_size_bytes: Option<i64>,
    pub width: i32,
    pub height: i32,
    /// The proxy's own video codec (lowercase ffprobe `codec_name`, e.g.
    /// `h264`, `hevc`, `prores`), or empty if unknown. Lets the media server
    /// skip a proxy a remote client can't actually decode (e.g. a ProRes proxy
    /// made by an external tool) and transcode instead.
    pub codec_video: String,
    /// dHash similarity at detection time (1.0 for user-marked or
    /// ReelVault-generated proxies; ~0.9–1.0 for auto-detected).
    pub proxy_confidence: f64,
    pub auto_detected: bool,
}

/// Candidate row used by the proxy auto-detector. Rows already linked as
/// somebody's proxy still come back — flagged by `already_proxy` — because
/// the incremental worker needs them to attach a freshly-indexed *master*
/// to proxies that already exist. The batch pass drops them; see
/// [`crate::proxies::detect_proxies`].
#[derive(Debug, Clone)]
pub struct ProxyDetectCandidate {
    pub id: String,
    pub filename: String,
    pub path: String,
    pub parent_dir: String,
    /// If this video belongs to an auto-detected group, this is the group ID.
    /// Proxy detection uses the group as the bucket when available — auto-grouping
    /// already validated that the members share the same clip identity.
    pub group_id: Option<String>,
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub frame_count: i64,
    pub camera_model: String,
    /// Raw byte size of the file on disk. Used to distinguish "same-resolution
    /// lower-bitrate codec proxy" (e.g. ProRes-444 UHQ vs ProRes-422 MQ) from
    /// true duplicates — a ≥ 2.5× size ratio at the same resolution is a
    /// strong signal for a codec-quality proxy relationship.
    pub file_size_bytes: i64,
    /// Number of audio channels (0 when the file has no audio stream).
    /// Used by the Proxies-folder detection path: editor-generated proxies
    /// (e.g. Premiere) of silent timelapse footage carry no audio, which is
    /// one of the gates that lets us relax the usual same-fps requirement.
    pub audio_channels: i32,
    /// True when this video is *already* attached to some other video as a
    /// proxy (`videos.proxy_of IS NOT NULL`). The detector treats those as
    /// settled and skips them, which is what makes a re-scan of an
    /// unchanged library cost almost nothing — see
    /// [`crate::proxies::detect_proxies`].
    pub already_proxy: bool,
}

#[derive(Debug, Clone)]
pub struct AutoGroupCandidate {
    pub id: String,
    pub filename: String,
    pub parent_dir: String,
    pub group_id: Option<String>,
    pub duration_ms: i64,
    pub frame_count: i64,
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    /// Camera model from the file's EXIF (empty when unknown). Used by
    /// the auto-grouper to refuse to mix variants from different cameras
    /// even when the filenames happen to look similar.
    pub camera_model: String,
    /// File mtime in Unix-ms. Used by the auto-grouper to pick the most
    /// recently written copy as the stack's preferred leader (ties
    /// broken on resolution, see `grouping.rs`).
    pub modified_at_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_tagging_is_atomic_and_location_stats_match() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::new_empty();
        db.set_path(&tmp.path().join("c.db")).unwrap();
        let mut ids = Vec::new();
        for path in ["/lib/a.mov", "/lib/sub/b.mov", "/lib2/c.mov"] {
            let name = path.rsplit('/').next().unwrap();
            ids.push(db.add_video(path, name, None, None, Some(1)).unwrap());
        }
        let tag = db.create_tag("t", None).unwrap();
        let mid = vec![ids[0].clone(), "no-such-video".to_string(), ids[1].clone()];
        assert!(db.tag_videos(&tag, &mid).is_err());
        assert_eq!(db.count_videos_for_tag(&tag).unwrap(), 0);
        db.tag_videos(&tag, &ids).unwrap();
        assert_eq!(db.count_videos_for_tag(&tag).unwrap(), 3);
        db.untag_videos(&tag, &ids[..2]).unwrap();
        assert_eq!(db.count_videos_for_tag(&tag).unwrap(), 1);

        db.add_library_location("/lib", true).unwrap();
        db.add_library_location("/lib2", false).unwrap();
        let stats = db.library_location_stats().unwrap();
        for l in db.list_library_locations().unwrap() {
            let (c, sub) = stats[&l.path];
            assert_eq!(c, db.count_videos_in_path(&l.path).unwrap());
            assert_eq!(sub, db.location_has_subdirectories(&l.path).unwrap());
        }
        assert_eq!(stats["/lib"], (2, true));
    }

    #[test]
    fn batch_collection_and_marks_edits_are_atomic() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::new_empty();
        db.set_path(&tmp.path().join("c.db")).unwrap();
        let a = db.add_video("/lib/a.mov", "a.mov", None, None, Some(1)).unwrap();
        let b = db.add_video("/lib/b.mov", "b.mov", None, None, Some(1)).unwrap();
        let coll = db.create_collection("c", false, None).unwrap();
        let bad = vec![a.clone(), "no-such-video".to_string(), b.clone()];

        assert!(db.add_videos_to_collection(&coll, &bad).is_err());
        let n: i64 = db
            .get_connection()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM collection_members", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "failed batch must leave no members");

        assert!(db.update_videos_rating(&bad, 4).is_err());
        assert_eq!(db.get_video_user_marks(&a).unwrap(), (0, String::new()));
        assert!(db.update_videos_color_label(&bad, "red").is_err());
        assert_eq!(db.get_video_user_marks(&a).unwrap(), (0, String::new()));

        let ok = vec![a.clone(), b.clone()];
        db.update_videos_rating(&ok, 4).unwrap();
        db.update_videos_color_label(&ok, "red").unwrap();
        assert_eq!(db.get_video_user_marks(&b).unwrap(), (4, "red".to_string()));
        db.add_videos_to_collection(&coll, &ok).unwrap();
        db.remove_videos_from_collection(&coll, &ok[..1]).unwrap();
        let n: i64 = db
            .get_connection()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM collection_members", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    fn user_version(path: &Path) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn remove_library_location_deletes_only_exact_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("c.db");
        let db = Database::new_empty();
        db.set_path(&p).unwrap();
        for path in [
            "/lib/Project_007/a.mov",
            "/lib/ProjectX007/b.mov",
            "/lib/project_007/c.mov",
            "/lib/Project_007/sub/d.mov",
            "/lib/Project_0070/e.mov",
        ] {
            let name = path.rsplit('/').next().unwrap();
            db.add_video(path, name, None, None, Some(1)).unwrap();
        }
        db.add_library_location("/lib/Project_007", true).unwrap();
        let deleted = db.remove_library_location("/lib/Project_007").unwrap();
        assert_eq!(deleted, 2);
        let conn = Connection::open(&p).unwrap();
        let mut stmt = conn.prepare("SELECT path FROM videos ORDER BY path").unwrap();
        let left: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            left,
            vec!["/lib/ProjectX007/b.mov", "/lib/Project_0070/e.mov", "/lib/project_007/c.mov"]
        );
        let locs: i64 = conn
            .query_row("SELECT COUNT(*) FROM library_locations WHERE path = '/lib/Project_007'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(locs, 0);
    }

    #[test]
    fn fresh_catalog_is_versioned_and_reopen_is_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("c.db");
        let db = Database::new_empty();
        db.set_path(&p).unwrap();
        assert_v5_metadata_schema(&p);
        // Re-open: marker row survives and nothing is re-run.
        let conn = Connection::open(&p).unwrap();
        conn.execute("CREATE TABLE reopen_marker (x)", []).unwrap();
        drop(conn);
        db.set_path(&p).unwrap();
        assert_eq!(user_version(&p), SCHEMA_VERSION);
    }

    fn assert_v5_metadata_schema(path: &Path) {
        assert_eq!(user_version(path), 5);
        Connection::open(path)
            .unwrap()
            .prepare("SELECT production_reel, production_shot, icc_profile_name FROM metadata")
            .unwrap();
    }

    #[test]
    fn v1_migration_list_is_frozen() {
        assert_eq!(
            Database::v1_migrations().len(),
            87,
            "The schema v1 migration list is frozen. Add an `if current < N` step instead."
        );
    }

    #[test]
    fn icc_profile_migrates_v3_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("catalog.db");
        let db = Database::new_empty();
        db.set_path(&path).unwrap();
        let id = db
            .add_video("/lib/clip.mov", "clip.mov", None, None, None)
            .unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "ALTER TABLE metadata DROP COLUMN icc_profile_name;
             ALTER TABLE metadata DROP COLUMN production_reel;
             ALTER TABLE metadata DROP COLUMN production_shot;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO metadata (video_id, duration_ms) VALUES (?1, 1000)",
            [&id],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 3).unwrap();
        drop(conn);

        db.set_path(&path).unwrap();
        assert_v5_metadata_schema(&path);
        let (duration, profile): (i64, Option<String>) = db
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT duration_ms, icc_profile_name FROM metadata WHERE video_id = ?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((duration, profile), (1000, None));
    }

    #[test]
    fn production_reel_and_shot_migrate_v4_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("catalog.db");
        let db = Database::new_empty();
        db.set_path(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "ALTER TABLE metadata DROP COLUMN production_reel;
             ALTER TABLE metadata DROP COLUMN production_shot;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 4).unwrap();
        drop(conn);

        db.set_path(&path).unwrap();
        assert_v5_metadata_schema(&path);
    }

    #[test]
    fn production_reel_and_shot_survive_upgrade_if_already_present() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("catalog.db");
        let db = Database::new_empty();
        db.set_path(&path).unwrap();
        let id = db
            .add_video("/lib/clip.mov", "clip.mov", None, None, None)
            .unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO metadata (video_id, production_reel, production_shot)
             VALUES (?1, '0007-A', '012B')",
            [&id],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 4).unwrap();
        drop(conn);

        db.set_path(&path).unwrap();
        assert_v5_metadata_schema(&path);
        let (reel, shot): (String, String) = db
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT production_reel, production_shot FROM metadata WHERE video_id = ?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((reel.as_str(), shot.as_str()), ("0007-A", "012B"));
    }

    #[test]
    fn legacy_catalog_migrates_and_backfills_once() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("c.db");
        let db = Database::new_empty();
        db.set_path(&p).unwrap();
        db.add_video("/lib/a.mov", "a.mov", None, None, Some(1)).unwrap();
        // Simulate a pre-backfill catalog at version 1.
        let conn = Connection::open(&p).unwrap();
        conn.execute_batch(
            "DELETE FROM video_locations; ALTER TABLE metadata DROP COLUMN icc_profile_name;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        drop(conn);
        db.set_path(&p).unwrap();
        let n = |p: &Path| -> i64 {
            Connection::open(p)
                .unwrap()
                .query_row("SELECT COUNT(*) FROM video_locations", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(n(&p), 1);
        assert_eq!(user_version(&p), SCHEMA_VERSION);
        // At the current version the backfill does not run again.
        Connection::open(&p).unwrap().execute("DELETE FROM video_locations", []).unwrap();
        db.set_path(&p).unwrap();
        assert_eq!(n(&p), 0);
    }

    #[test]
    fn pre_versioning_catalog_at_v0_is_migrated_and_backfilled() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("c.db");
        // A legacy catalog: old-shape tables missing most later columns.
        let conn = Connection::open(&p).unwrap();
        conn.execute_batch(
            "CREATE TABLE videos (id TEXT PRIMARY KEY, path TEXT UNIQUE NOT NULL,
               filename TEXT NOT NULL, hash TEXT, indexed_at TIMESTAMP, group_id TEXT,
               file_size_bytes INTEGER, is_online INTEGER DEFAULT 1);
             CREATE TABLE metadata (video_id TEXT PRIMARY KEY, duration_ms INTEGER,
               width INTEGER, height INTEGER, fps REAL, codec_video TEXT);
             INSERT INTO videos (id, path, filename, indexed_at) VALUES ('v1', '/lib/a.mov', 'a.mov', 5);",
        )
        .unwrap();
        drop(conn);
        assert_eq!(user_version(&p), 0);
        Database::new_empty().set_path(&p).unwrap();
        assert_eq!(user_version(&p), SCHEMA_VERSION);
        let conn = Connection::open(&p).unwrap();
        // Columns added by migrations.
        conn.prepare("SELECT group_position, proxy_of FROM videos").unwrap();
        conn.prepare("SELECT frame_count FROM metadata").unwrap();
        // Tables from schema.sql, and the backfilled row.
        let loc: String = conn
            .query_row("SELECT id FROM video_locations WHERE video_id = 'v1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(loc, "v1_p");
    }

    #[test]
    fn failing_migration_fails_open_and_rolls_back() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("c.db");
        Database::new_empty().set_path(&p).unwrap();
        // Rewind to v1 and break the *second* backfill (video_locations
        // missing) after the first one (proxy_links) has already written.
        let conn = Connection::open(&p).unwrap();
        conn.execute_batch(
            "INSERT INTO videos (id, path, filename) VALUES ('m', '/m', 'm');
             INSERT INTO videos (id, path, filename, proxy_of) VALUES ('p', '/p', 'p', 'm');
             DELETE FROM proxy_links;
             DROP TABLE video_locations;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        drop(conn);
        assert!(Database::new_empty().set_path(&p).is_err());
        assert_eq!(user_version(&p), 1);
        let conn = Connection::open(&p).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM proxy_links", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "first backfill must be rolled back");
    }

    #[test]
    fn newer_schema_version_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("c.db");
        let conn = Connection::open(&p).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
        drop(conn);
        assert!(Database::new_empty().set_path(&p).is_err());
    }

    /// Regression guard for the watcher re-index loop: the poll-fallback
    /// re-queues any file whose stored `videos.file_size_bytes` differs from
    /// the on-disk size, so a re-index *must* converge that column. Before
    /// the fix, re-indexing only refreshed the `metadata` row, leaving the
    /// stale size in place and re-triggering the file every poll cycle.
    #[test]
    fn update_video_file_size_converges_stored_size() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let db = Database::new_empty();
        db.set_path(&tmp.path().join("catalog.db"))
            .expect("init schema");

        // Initial index records the original on-disk size.
        let id = db
            .add_video("/lib/clip.mov", "clip.mov", None, None, Some(1000))
            .expect("add_video");
        let before = db
            .get_video_by_path("/lib/clip.mov")
            .expect("query")
            .expect("row exists");
        assert_eq!(before.file_size_bytes, Some(1000));

        // File grows on disk (e.g. an XMP embed). The re-index path calls
        // this; the stored size must now match what the poll-fallback reads.
        db.update_video_file_size(&id, 2048).expect("update size");
        let after = db
            .get_video_by_path("/lib/clip.mov")
            .expect("query")
            .expect("row exists");
        assert_eq!(
            after.file_size_bytes,
            Some(2048),
            "re-index must converge videos.file_size_bytes to the on-disk size"
        );
    }

    /// Second regression guard for the same loop, from the other direction:
    /// the poll-fallback's snapshot must cover *every* path on disk, not just
    /// the canonical `videos.path`. A copy of a video in a second watched
    /// directory only gets a `video_locations` row, so a `videos`-based
    /// snapshot never contained it — the poll treated it as new every cycle
    /// and re-indexed (and re-post-indexed) it forever.
    #[test]
    fn location_path_sizes_snapshot_covers_secondary_copies() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let db = Database::new_empty();
        db.set_path(&tmp.path().join("catalog.db"))
            .expect("init schema");

        let id = db
            .add_video("/lib/clip.mov", "clip.mov", None, None, Some(1000))
            .expect("add_video");
        db.add_video_location(&id, "/lib/clip.mov", "clip.mov", Some(1000))
            .expect("canonical location");
        // Same content copied into another watched root: a second location on
        // the *same* video, so `videos.path` still points at /lib/clip.mov.
        db.add_video_location(&id, "/scratch/clip.mov", "clip.mov", Some(1000))
            .expect("copy location");

        let snapshot = db.list_location_path_sizes().expect("snapshot");
        assert_eq!(
            snapshot.get("/lib/clip.mov"),
            Some(&(Some(1000), true)),
            "canonical path must be in the poll snapshot"
        );
        assert_eq!(
            snapshot.get("/scratch/clip.mov"),
            Some(&(Some(1000), true)),
            "a secondary copy must be in the poll snapshot too, or the watcher \
             re-indexes it on every poll cycle forever"
        );

        // Losing a copy marks that location offline; the poll uses the flag to
        // re-queue the file if it comes back at the same size.
        db.mark_location_offline("/scratch/clip.mov")
            .expect("mark offline");
        let snapshot = db.list_location_path_sizes().expect("snapshot");
        assert_eq!(snapshot.get("/scratch/clip.mov"), Some(&(Some(1000), false)));
        assert_eq!(
            snapshot.get("/lib/clip.mov"),
            Some(&(Some(1000), true)),
            "the surviving location stays online"
        );
    }

    /// The library panel's subdirectory tree is derived from indexed video
    /// paths: a child directory appears only when it (recursively) contains a
    /// video, carries the recursive video count, and is flagged expandable only
    /// when videos exist deeper still.
    #[test]
    fn list_subdirectories_derives_tree_from_video_paths() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let db = Database::new_empty();
        db.set_path(&tmp.path().join("catalog.db"))
            .expect("init schema");

        // /lib/a/x.mov, /lib/a/b/y.mov (deeper), /lib/c.mov (directly in /lib).
        db.add_video("/lib/a/x.mov", "x.mov", None, None, None)
            .expect("add x");
        db.add_video("/lib/a/b/y.mov", "y.mov", None, None, None)
            .expect("add y");
        db.add_video("/lib/c.mov", "c.mov", None, None, None)
            .expect("add c");

        // Under /lib: only "a" is a subdirectory (c.mov sits directly in /lib,
        // so it creates no child). Its recursive count is 2 (x + y) and it is
        // expandable because y.mov lives deeper.
        let lib = db.list_subdirectories("/lib").expect("list /lib");
        assert_eq!(
            lib,
            vec![SubdirRecord {
                path: "/lib/a".to_string(),
                video_count: 2,
                has_subdirectories: true,
            }],
            "only video-bearing subdirs appear, with recursive counts"
        );

        // Under /lib/a: child "b" holds one video, with nothing deeper.
        let a = db.list_subdirectories("/lib/a").expect("list /lib/a");
        assert_eq!(
            a,
            vec![SubdirRecord {
                path: "/lib/a/b".to_string(),
                video_count: 1,
                has_subdirectories: false,
            }],
            "a leaf directory is not flagged expandable"
        );

        // /lib/a/b is a leaf (y.mov is directly inside it).
        assert!(db.location_has_subdirectories("/lib").expect("has /lib"));
        assert!(
            !db.location_has_subdirectories("/lib/a/b")
                .expect("has /lib/a/b"),
            "a directory whose only video sits directly inside has no subdirs"
        );
    }

    /// Add a video plus a `metadata` row with the given camera/lens/iso so the
    /// facet queries have something to enumerate.
    fn seed_meta(
        db: &Database,
        path: &str,
        filename: &str,
        camera: Option<&str>,
        lens: Option<&str>,
        iso: Option<i64>,
    ) -> String {
        let id = db
            .add_video(path, filename, None, None, Some(1000))
            .expect("add_video");
        let conn = db.get_connection().expect("conn");
        conn.execute(
            "INSERT OR REPLACE INTO metadata (video_id, camera_model, lens_model, iso) \
             VALUES (?, ?, ?, ?)",
            rusqlite::params![id, camera, lens, iso],
        )
        .expect("insert metadata");
        id
    }

    fn open_db(tmp: &tempfile::TempDir) -> Database {
        let db = Database::new_empty();
        db.set_path(&tmp.path().join("catalog.db")).expect("init schema");
        db
    }

    #[test]
    fn facet_cascade_constrains_columns_to_the_right() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        seed_meta(&db, "/l/a.mov", "a.mov", Some("Sony A7"), Some("FE 24"), Some(100));
        seed_meta(&db, "/l/b.mov", "b.mov", Some("Sony A7"), Some("FE 50"), Some(200));
        seed_meta(&db, "/l/c.mov", "c.mov", Some("Canon R5"), Some("RF 50"), Some(400));

        // Unconstrained camera facet: both cameras present.
        let cams = db.distinct_facet_values("camera", &FilterSpec::default()).unwrap();
        let cam_tokens: Vec<_> = cams.iter().map(|c| c.token.as_str()).collect();
        assert!(cam_tokens.contains(&"Sony A7") && cam_tokens.contains(&"Canon R5"));

        // Lens facet with camera=Sony A7 applied to its left: only Sony lenses.
        let spec = FilterSpec {
            metadata_filters: vec![("camera".into(), "Sony A7".into())],
            ..Default::default()
        };
        let lenses = db.distinct_facet_values("lens", &spec).unwrap();
        let lens_tokens: Vec<_> = lenses.iter().map(|c| c.token.as_str()).collect();
        assert_eq!(lens_tokens.len(), 2);
        assert!(lens_tokens.contains(&"FE 24") && lens_tokens.contains(&"FE 50"));
        assert!(
            !lens_tokens.contains(&"RF 50"),
            "the Canon lens must be filtered out by the camera cascade"
        );
    }

    #[test]
    fn metadata_keys_with_data_reflects_present_columns_and_tags() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let id = seed_meta(&db, "/l/a.mov", "a.mov", Some("Sony A7"), None, Some(100));

        let keys = db.metadata_keys_with_data(&FilterSpec::default()).unwrap();
        assert!(keys.contains(&"camera".to_string()));
        assert!(keys.contains(&"iso".to_string()));
        assert!(!keys.contains(&"lens".to_string()), "lens has no values yet");
        assert!(!keys.contains(&"keyword".to_string()), "no tags yet");

        // Tagging a video makes 'keyword' available, and its facet carries the
        // tag id as the token and the tag name as the display.
        let tag = db.create_tag("beach", None).unwrap();
        db.tag_video(&id, &tag).unwrap();
        let keys = db.metadata_keys_with_data(&FilterSpec::default()).unwrap();
        assert!(keys.contains(&"keyword".to_string()));
        let kw = db.distinct_facet_values("keyword", &FilterSpec::default()).unwrap();
        assert_eq!(kw.len(), 1);
        assert_eq!(kw[0].token, tag);
        assert_eq!(kw[0].display.as_deref(), Some("beach"));
    }

    #[test]
    fn resolution_and_aspect_facets_compute_from_dimensions() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        seed_res(&db, "/l/hd.mov", "hd.mov", 1920, 1080, 10); // 16:9
        seed_res(&db, "/l/uhd.mov", "uhd.mov", 3840, 2160, 20); // 16:9
        seed_res(&db, "/l/sd.mov", "sd.mov", 640, 480, 5); // 4:3
        seed_res(&db, "/l/vert.mov", "vert.mov", 1080, 1920, 8); // 9:16
        seed_res(&db, "/l/sq.mov", "sq.mov", 1000, 1000, 4); // 1:1

        // Both dimension-derived keys are offered once any clip has dimensions.
        let keys = db.metadata_keys_with_data(&FilterSpec::default()).unwrap();
        assert!(keys.contains(&"resolution".to_string()));
        assert!(keys.contains(&"aspect".to_string()));

        // Resolution facets are exact "WxH" strings.
        let res: std::collections::HashSet<String> = db
            .distinct_facet_values("resolution", &FilterSpec::default())
            .unwrap()
            .into_iter()
            .map(|f| f.token)
            .collect();
        assert!(res.contains("1920x1080"));
        assert!(res.contains("3840x2160"));
        assert!(res.contains("640x480"));

        // Aspect facets bucket by ratio — the two 16:9 clips collapse to one
        // value with count 2 — which exercises the CASE expression's SQL.
        let asp: std::collections::HashMap<String, i64> = db
            .distinct_facet_values("aspect", &FilterSpec::default())
            .unwrap()
            .into_iter()
            .map(|f| (f.token, f.count))
            .collect();
        assert_eq!(asp.get("16:9"), Some(&2));
        assert_eq!(asp.get("4:3"), Some(&1));
        assert_eq!(asp.get("9:16"), Some(&1));
        assert_eq!(asp.get("1:1"), Some(&1));

        // A faceted aspect token round-trips as a filter predicate.
        let spec = FilterSpec {
            metadata_filters: vec![("aspect".to_string(), "16:9".to_string())],
            ..Default::default()
        };
        let (rows, total) = db
            .list_videos_grouped(50, 0, "filename", true, &spec)
            .unwrap();
        assert_eq!(total, 2, "two 16:9 clips match the aspect filter");
        assert_eq!(rows.len(), 2);
    }

    /// Seed a video with a metadata row carrying width/height (for the
    /// proxy-attach master-selection tests). Returns its id.
    fn seed_res(db: &Database, path: &str, filename: &str, w: i64, h: i64, size: i64) -> String {
        let id = db
            .add_video(path, filename, None, None, Some(size))
            .expect("add_video");
        let conn = db.get_connection().expect("conn");
        conn.execute(
            "INSERT OR REPLACE INTO metadata (video_id, width, height) VALUES (?, ?, ?)",
            rusqlite::params![id, w, h],
        )
        .expect("insert metadata");
        id
    }

    #[test]
    fn attach_proxies_picks_highest_res_master_and_links_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let master = seed_res(&db, "/l/uhd.mov", "uhd.mov", 3840, 2160, 4000);
        let p1 = seed_res(&db, "/l/hd1.mov", "hd1.mov", 1920, 1080, 800);
        let p2 = seed_res(&db, "/l/hd2.mov", "hd2.mov", 1280, 720, 400);

        // Order the master in the middle to prove selection isn't positional.
        let (chosen, attached) = db
            .attach_proxies(&[p1.clone(), master.clone(), p2.clone()])
            .expect("attach");
        assert_eq!(chosen, master, "highest-resolution video must be the master");
        assert_eq!(attached, 2);

        // Both lower-res videos now read as proxies of the master.
        assert_eq!(db.get_proxy_target(&p1).unwrap().as_deref(), Some(master.as_str()));
        assert_eq!(db.get_proxy_target(&p2).unwrap().as_deref(), Some(master.as_str()));
        let proxies = db.list_proxies(&master).unwrap();
        assert_eq!(proxies.len(), 2);
        // Manual attach → confidence 1.0, not auto-detected.
        assert!(proxies
            .iter()
            .all(|p| !p.auto_detected && (p.proxy_confidence - 1.0).abs() < 1e-9));
    }

    // The two facts the detector leans on to keep a re-scan cheap: candidate
    // rows report whether they're already somebody's proxy, and the link set
    // for a video is queryable in both directions.
    #[test]
    fn candidates_report_existing_proxy_links() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let master = seed_res(&db, "/l/uhd.mov", "uhd.mov", 3840, 2160, 4000);
        let proxy = seed_res(&db, "/l/hd.mov", "hd.mov", 1920, 1080, 800);
        let unrelated = seed_res(&db, "/l/other.mov", "other.mov", 1920, 1080, 700);

        // Before linking, nothing is settled and no partners exist.
        assert!(!db.get_proxy_candidate(&proxy).unwrap().unwrap().already_proxy);
        assert!(db.proxy_link_partners(&proxy).unwrap().is_empty());

        db.set_proxy_of(&proxy, &master, 0.99, true).unwrap();

        // The proxy side reads as settled; the master side does not — a
        // re-scanned master still has to be testable against new arrivals.
        assert!(db.get_proxy_candidate(&proxy).unwrap().unwrap().already_proxy);
        assert!(!db.get_proxy_candidate(&master).unwrap().unwrap().already_proxy);
        assert!(!db.get_proxy_candidate(&unrelated).unwrap().unwrap().already_proxy);

        // Partners resolve from either end, and only for the linked pair.
        assert_eq!(
            db.proxy_link_partners(&proxy).unwrap(),
            HashSet::from([master.clone()]),
        );
        assert_eq!(
            db.proxy_link_partners(&master).unwrap(),
            HashSet::from([proxy.clone()]),
        );
        assert!(db.proxy_link_partners(&unrelated).unwrap().is_empty());

        // The batch pass loads the same flag through the bulk queries.
        let by_flag: std::collections::HashMap<String, bool> = db
            .list_for_proxy_detection()
            .unwrap()
            .into_iter()
            .map(|c| (c.id, c.already_proxy))
            .collect();
        assert_eq!(by_flag.get(&proxy), Some(&true));
        assert_eq!(by_flag.get(&master), Some(&false));

        let under: std::collections::HashMap<String, bool> = db
            .list_for_proxy_detection_under_path("/l")
            .unwrap()
            .into_iter()
            .map(|c| (c.id, c.already_proxy))
            .collect();
        assert_eq!(under.get(&proxy), Some(&true));
        assert_eq!(under.get(&master), Some(&false));
    }

    #[test]
    fn attach_proxies_breaks_resolution_tie_by_file_size() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        // Same dimensions (codec-proxy shape): the larger file is the master.
        let mq = seed_res(&db, "/l/mq.mov", "mq.mov", 3840, 2160, 800);
        let uhq = seed_res(&db, "/l/uhq.mov", "uhq.mov", 3840, 2160, 4000);
        let (chosen, attached) = db.attach_proxies(&[mq.clone(), uhq.clone()]).expect("attach");
        assert_eq!(chosen, uhq, "on equal resolution the larger file is the master");
        assert_eq!(attached, 1);
        assert_eq!(db.get_proxy_target(&mq).unwrap().as_deref(), Some(uhq.as_str()));
    }

    #[test]
    fn attach_proxies_rejects_when_master_is_itself_a_proxy() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let real_master = seed_res(&db, "/l/orig.mov", "orig.mov", 7680, 4320, 9000);
        let mid = seed_res(&db, "/l/mid.mov", "mid.mov", 3840, 2160, 4000);
        let small = seed_res(&db, "/l/small.mov", "small.mov", 1280, 720, 400);
        // `mid` is already a proxy of the 8K original; among {mid, small} it's
        // the highest-res, so the attach would try to make it the master.
        db.set_proxy_of(&mid, &real_master, 1.0, false).unwrap();
        let err = db.attach_proxies(&[mid.clone(), small.clone()]).unwrap_err();
        assert!(matches!(err, ReelVaultError::InvalidRequest(_)));
        // `small` must NOT have been linked behind the rejected master.
        assert!(db.get_proxy_target(&small).unwrap().is_none());
    }

    #[test]
    fn attach_proxies_requires_two_distinct_videos() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let a = seed_res(&db, "/l/a.mov", "a.mov", 1920, 1080, 800);
        // A repeated id collapses to one distinct video — not enough.
        assert!(db.attach_proxies(&[a.clone(), a.clone()]).is_err());
        assert!(db.attach_proxies(std::slice::from_ref(&a)).is_err());
    }

    #[test]
    fn optional_joins_only_when_referenced() {
        assert_eq!(optional_joins("v.filename ASC"), "");
        assert!(optional_joins("COALESCE(m.fps, 0)").contains("metadata m"));
        let um = optional_joins("COALESCE(um.rating, 0)");
        assert!(um.contains("video_user_marks um") && !um.contains("metadata m"));
    }

    #[test]
    fn total_count_is_identical_on_every_page_and_counted_once() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        for i in 0..7 {
            let n = format!("v{i}.mov");
            seed_meta(&db, &format!("/l/{n}"), &n, Some("Sony A7"), None, None);
        }
        let spec = FilterSpec::default();
        let base = db.count_queries_run();
        let mut totals = Vec::new();
        for offset in [0, 3, 6] {
            let (_, t) = db.list_videos_grouped(3, offset, "name", true, &spec).unwrap();
            totals.push(t);
        }
        assert_eq!(totals, vec![7, 7, 7]);
        assert_eq!(db.count_queries_run() - base, 1, "later pages must reuse the count");

        // A catalog write invalidates the cached total.
        seed_meta(&db, "/l/extra.mov", "extra.mov", Some("Sony A7"), None, None);
        let (_, t) = db.list_videos_grouped(3, 3, "name", true, &spec).unwrap();
        assert_eq!(t, 8);

        // With the catalog unstat-able nothing is cached: every call
        // recounts. Windows can't unlink an open file, so instead move the
        // open connections to a pool whose path doesn't exist.
        {
            let mut pool = db.pool.write().unwrap();
            let idle = std::mem::take(&mut *pool.as_ref().unwrap().idle.lock().unwrap());
            *pool = Some(Arc::new(ConnPool {
                path: tmp.path().join("missing/catalog.db"),
                idle: Mutex::new(idle),
            }));
        }
        let base = db.count_queries_run();
        db.list_videos_grouped(3, 0, "name", true, &spec).unwrap();
        db.list_videos_grouped(3, 3, "name", true, &spec).unwrap();
        assert_eq!(db.count_queries_run() - base, 2, "no fingerprint, no caching");
    }

    #[test]
    fn total_count_sort_by_joined_column() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        for i in 0..4 {
            let n = format!("v{i}.mov");
            seed_meta(&db, &format!("/l/{n}"), &n, Some("Sony A7"), None, None);
        }
        let spec = FilterSpec::default();
        // Sorting by a joined column still works with the joins pruned elsewhere.
        let (v, _) = db.list_videos_grouped(3, 0, "duration", true, &spec).unwrap();
        assert_eq!(v.len(), 3);
    }

    #[test]
    fn list_composes_search_and_metadata_filters() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        seed_meta(&db, "/l/beach_sony.mov", "beach_sony.mov", Some("Sony A7"), None, None);
        seed_meta(&db, "/l/beach_canon.mov", "beach_canon.mov", Some("Canon R5"), None, None);
        seed_meta(&db, "/l/forest_sony.mov", "forest_sony.mov", Some("Sony A7"), None, None);

        // search "beach" AND camera=Sony A7 → only beach_sony.mov.
        let spec = FilterSpec {
            search_query: "beach".into(),
            metadata_filters: vec![("camera".into(), "Sony A7".into())],
            ..Default::default()
        };
        let (vids, total) = db.list_videos_grouped(50, 0, "name", true, &spec).unwrap();
        assert_eq!(total, 1);
        assert_eq!(vids.len(), 1);
        assert_eq!(vids[0].filename, "beach_sony.mov");
    }

    #[test]
    fn metadata_filter_negate_excludes_matches_and_keeps_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        seed_meta(&db, "/l/sony.mov", "sony.mov", Some("Sony A7"), None, None);
        seed_meta(&db, "/l/canon.mov", "canon.mov", Some("Canon R5"), None, None);
        seed_meta(&db, "/l/nocam.mov", "nocam.mov", None, None, None); // NULL camera

        let names = |value: &str| -> Vec<String> {
            let spec = FilterSpec {
                metadata_filters: vec![("camera".into(), value.to_string())],
                ..Default::default()
            };
            let mut n: Vec<String> = db
                .list_videos_grouped(50, 0, "name", true, &spec)
                .unwrap()
                .0
                .into_iter()
                .map(|v| v.filename)
                .collect();
            n.sort();
            n
        };

        // Plain "is": only the matching camera.
        assert_eq!(names("Sony A7"), vec!["sony.mov"]);
        // "is not" (negate prefix): every other video, INCLUDING the one with no
        // camera at all — an absent/NULL field counts as "not Sony A7".
        let negated = format!("{METADATA_NEGATE_PREFIX}Sony A7");
        assert_eq!(names(&negated), vec!["canon.mov", "nocam.mov"]);
    }

    #[test]
    fn attribute_presence_filters_are_tri_state() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);

        let a = seed_meta(&db, "/l/a.mov", "a.mov", Some("Cam"), None, None); // GPS
        let b = seed_meta(&db, "/l/b.mov", "b.mov", Some("Cam"), None, None); // tagged
        let c = seed_meta(&db, "/l/c.mov", "c.mov", Some("Cam"), None, None); // has proxy
        let c_proxy = seed_meta(&db, "/l/c_proxy.mov", "c_proxy.mov", Some("Cam"), None, None);

        {
            let conn = db.get_connection().unwrap();
            conn.execute(
                "UPDATE metadata SET gps_latitude = 37.77, gps_longitude = -122.41 WHERE video_id = ?",
                [&a],
            )
            .unwrap();
        }
        let tag = db.create_tag("beach", None).unwrap();
        db.tag_video(&b, &tag).unwrap();
        // Linking a proxy under `c` hides the proxy row but leaves `c` listed.
        db.set_proxy_of(&c_proxy, &c, 1.0, false).unwrap();

        let names = |spec: &FilterSpec| -> Vec<String> {
            db.list_videos_grouped(50, 0, "name", true, spec)
                .unwrap()
                .0
                .into_iter()
                .map(|v| v.filename)
                .collect()
        };

        assert_eq!(names(&FilterSpec { has_location: Some(true), ..Default::default() }), vec!["a.mov"]);
        assert_eq!(
            names(&FilterSpec { has_location: Some(false), ..Default::default() }),
            vec!["b.mov", "c.mov"]
        );
        assert_eq!(names(&FilterSpec { has_keywords: Some(true), ..Default::default() }), vec!["b.mov"]);
        assert_eq!(
            names(&FilterSpec { has_keywords: Some(false), ..Default::default() }),
            vec!["a.mov", "c.mov"]
        );
        assert_eq!(names(&FilterSpec { has_proxies: Some(true), ..Default::default() }), vec!["c.mov"]);
        assert_eq!(
            names(&FilterSpec { has_proxies: Some(false), ..Default::default() }),
            vec!["a.mov", "b.mov"]
        );
    }

    #[test]
    fn full_resolution_filter_membership_is_null_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let full = db.add_video("/l/full.mov", "full.mov", None, None, Some(1)).unwrap();
        let other = db.add_video("/l/other.mov", "other.mov", None, None, Some(1)).unwrap();
        let nocam = db.add_video("/l/nocam.mov", "nocam.mov", None, None, Some(1)).unwrap();
        {
            let conn = db.get_connection().unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO metadata (video_id, camera_model, width, height) \
                 VALUES (?, 'TestCam', 6000, 4000)",
                [&full],
            )
            .unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO metadata (video_id, camera_model, width, height) \
                 VALUES (?, 'TestCam', 1920, 1080)",
                [&other],
            )
            .unwrap();
            // A row with NULL camera and NULL dimensions — must count as "not full".
            conn.execute("INSERT OR REPLACE INTO metadata (video_id) VALUES (?)", [&nocam]).unwrap();
        }

        let names = |spec: &FilterSpec| -> Vec<String> {
            db.list_videos_grouped(50, 0, "name", true, spec)
                .unwrap()
                .0
                .into_iter()
                .map(|v| v.filename)
                .collect()
        };
        let full_tuples = vec![("TestCam".to_string(), 6000_i64, 4000_i64)];

        assert_eq!(
            names(&FilterSpec {
                full_resolution: Some(FullResolutionFilter { want_full: true, full_tuples: full_tuples.clone() }),
                ..Default::default()
            }),
            vec!["full.mov"]
        );
        // "Not full" must include the NULL-camera row — the COALESCE keeps the
        // negated membership test from silently dropping NULL rows.
        assert_eq!(
            names(&FilterSpec {
                full_resolution: Some(FullResolutionFilter { want_full: false, full_tuples }),
                ..Default::default()
            }),
            vec!["nocam.mov", "other.mov"]
        );
        // Empty tuple set: "is full" matches nothing; "is not full" matches all.
        assert!(names(&FilterSpec {
            full_resolution: Some(FullResolutionFilter { want_full: true, full_tuples: vec![] }),
            ..Default::default()
        })
        .is_empty());
        assert_eq!(
            names(&FilterSpec {
                full_resolution: Some(FullResolutionFilter { want_full: false, full_tuples: vec![] }),
                ..Default::default()
            })
            .len(),
            3
        );
    }

    /// Combining two collapsed stacks sends only their two representative ids.
    /// The merge must absorb the *full* membership of both stacks, dissolve the
    /// now-empty source stacks, and leave exactly one representative — with no
    /// members stranded behind a dangling `preferred_video_id`.
    #[test]
    fn combining_two_stacks_absorbs_all_members_and_dissolves_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);

        let a1 = db.add_video("/l/a1.mov", "a1.mov", None, None, Some(1)).unwrap();
        let a2 = db.add_video("/l/a2.mov", "a2.mov", None, None, Some(1)).unwrap();
        let a3 = db.add_video("/l/a3.mov", "a3.mov", None, None, Some(1)).unwrap();
        let b1 = db.add_video("/l/b1.mov", "b1.mov", None, None, Some(1)).unwrap();
        let b2 = db.add_video("/l/b2.mov", "b2.mov", None, None, Some(1)).unwrap();

        // Stack A = {a1,a2,a3} (preferred a1); Stack B = {b1,b2} (preferred b1).
        let group_a = db
            .create_group(None, None, &[a1.clone(), a2.clone(), a3.clone()], Some(a1.as_str()))
            .unwrap();
        let group_b = db
            .create_group(None, None, &[b1.clone(), b2.clone()], Some(b1.as_str()))
            .unwrap();

        // Grid shows one representative per stack: two rows.
        let (_, total) = db
            .list_videos_grouped(50, 0, "name", true, &FilterSpec::default())
            .unwrap();
        assert_eq!(total, 2);

        // Combine by passing only the two representatives (what the UI sends
        // when two collapsed stacks are selected).
        let merged = db
            .create_group(None, None, &[a1.clone(), b1.clone()], Some(a1.as_str()))
            .unwrap();

        // Every member of both stacks now lives in the merged stack.
        for id in [&a1, &a2, &a3, &b1, &b2] {
            assert_eq!(
                db.get_video_group_id(id).unwrap().as_deref(),
                Some(merged.as_str()),
                "video {id} should have moved into the merged stack",
            );
        }
        assert_eq!(db.count_group_members(&merged).unwrap(), 5);

        // Source stacks are dissolved, not left orphaned.
        assert!(db.get_group(&group_a).unwrap().is_none(), "source stack A must be dissolved");
        assert!(db.get_group(&group_b).unwrap().is_none(), "source stack B must be dissolved");

        // Grid now shows exactly one representative — no members vanished.
        let (reps, total) = db
            .list_videos_grouped(50, 0, "name", true, &FilterSpec::default())
            .unwrap();
        assert_eq!(total, 1, "the two stacks collapsed into one");
        assert_eq!(reps.len(), 1);
        assert_eq!(reps[0].id, a1, "the requested preferred leads the merged stack");
    }

    /// Re-calling create_group with exactly one stack's current membership is a
    /// drag-to-reorder: it must update member order *in place* — same group id,
    /// new `list_group_member_ids` order — not mint a fresh group.
    #[test]
    fn reordering_a_stack_updates_order_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);

        let v1 = db.add_video("/l/v1.mov", "v1.mov", None, None, Some(1)).unwrap();
        let v2 = db.add_video("/l/v2.mov", "v2.mov", None, None, Some(1)).unwrap();
        let v3 = db.add_video("/l/v3.mov", "v3.mov", None, None, Some(1)).unwrap();

        let group = db
            .create_group(None, None, &[v1.clone(), v2.clone(), v3.clone()], Some(v1.as_str()))
            .unwrap();
        // Fresh stack: order follows the request.
        assert_eq!(db.list_group_member_ids(&group).unwrap(), vec![v1.clone(), v2.clone(), v3.clone()]);

        // Reorder to v3, v1, v2 by passing the full membership in the new order.
        let same = db
            .create_group(None, None, &[v3.clone(), v1.clone(), v2.clone()], Some(v1.as_str()))
            .unwrap();
        assert_eq!(same, group, "a pure reorder keeps the same group id");
        assert_eq!(
            db.list_group_member_ids(&group).unwrap(),
            vec![v3.clone(), v1.clone(), v2.clone()],
            "members come back in the reordered order",
        );
        // The leader is untouched by a reorder.
        assert_eq!(
            db.get_group(&group).unwrap().and_then(|g| g.preferred_video_id).as_deref(),
            Some(v1.as_str()),
        );
    }

    /// A stack whose `preferred_video_id` points at a video that has left the
    /// group (the corruption the old `create_group` produced) must still show a
    /// representative — the lowest-id remaining member — instead of vanishing.
    #[test]
    fn representative_filter_falls_back_when_preferred_left_the_group() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);

        let v1 = db.add_video("/l/v1.mov", "v1.mov", None, None, Some(1)).unwrap();
        let v2 = db.add_video("/l/v2.mov", "v2.mov", None, None, Some(1)).unwrap();
        let v3 = db.add_video("/l/v3.mov", "v3.mov", None, None, Some(1)).unwrap();
        db.create_group(None, None, &[v1.clone(), v2.clone(), v3.clone()], Some(v1.as_str()))
            .unwrap();

        // Simulate the pre-fix corruption: the preferred member is pulled out
        // of the group, but the group row still dangles at it.
        {
            let conn = db.get_connection().unwrap();
            conn.execute("UPDATE videos SET group_id = NULL WHERE id = ?", [&v1]).unwrap();
        }

        let (reps, total) = db
            .list_videos_grouped(50, 0, "name", true, &FilterSpec::default())
            .unwrap();
        let ids: Vec<&str> = reps.iter().map(|r| r.id.as_str()).collect();

        // v1 is now ungrouped → listed on its own. The dangling group still
        // contributes exactly one representative (its min-id member), so v2/v3
        // are not stranded.
        assert!(ids.contains(&v1.as_str()), "ungrouped v1 shows individually");
        let group_reps = ids
            .iter()
            .filter(|id| **id == v2.as_str() || **id == v3.as_str())
            .count();
        assert_eq!(group_reps, 1, "dangling stack still shows one representative");
        assert_eq!(total, 2, "v1 plus the stack's fallback representative");
    }

    fn seed_gps(db: &Database, path: &str, filename: &str) -> String {
        let id = seed_meta(db, path, filename, Some("Cam"), None, None);
        db.get_connection()
            .unwrap()
            .execute(
                "UPDATE metadata SET gps_latitude = 10.0, gps_longitude = 20.0 WHERE video_id = ?",
                [&id],
            )
            .unwrap();
        id
    }

    #[test]
    fn deleting_stack_preferred_member_promotes_next_member() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let v1 = db
            .add_video("/l/v1.mov", "v1.mov", None, None, Some(1))
            .unwrap();
        let v2 = db
            .add_video("/l/v2.mov", "v2.mov", None, None, Some(1))
            .unwrap();
        let v3 = db
            .add_video("/l/v3.mov", "v3.mov", None, None, Some(1))
            .unwrap();
        db.create_group(
            None,
            None,
            &[v1.clone(), v2.clone(), v3.clone()],
            Some(v1.as_str()),
        )
        .unwrap();
        db.delete_video(&v1).unwrap();

        let (reps, total) = db
            .list_videos_grouped(50, 0, "name", true, &FilterSpec::default())
            .unwrap();
        let ids: Vec<&str> = reps.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(total, 1);
        assert_eq!(ids.len(), 1, "stack stays visible");
        // Ids are random UUIDs: the fallback representative is the lowest live id.
        let expected = std::cmp::min(v2.as_str(), v3.as_str());
        assert_eq!(ids[0], expected, "next live member becomes the top card");
        assert_eq!(db.count_videos_in_path("/l").unwrap(), 1);
    }

    fn seeded_pair_with_b_deleted(db: &Database) -> (String, String, String) {
        let a = seed_gps(db, "/l/a.mov", "a.mov");
        let b = seed_gps(db, "/l/b.mov", "b.mov");
        let tag = db.create_tag("k", None).unwrap();
        db.tag_video(&a, &tag).unwrap();
        db.tag_video(&b, &tag).unwrap();
        db.delete_video(&b).unwrap();
        (a, b, tag)
    }

    #[test]
    fn deleted_rows_excluded_from_facet_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        seeded_pair_with_b_deleted(&db);
        let cams = db
            .distinct_facet_values("camera", &FilterSpec::default())
            .unwrap();
        assert_eq!(cams.len(), 1);
        assert_eq!(cams[0].count, 1);
    }

    #[test]
    fn deleted_rows_excluded_from_library_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        seeded_pair_with_b_deleted(&db);
        assert_eq!(db.count_videos_in_path("/l").unwrap(), 1);
    }

    #[test]
    fn deleted_rows_excluded_from_map() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        seeded_pair_with_b_deleted(&db);
        assert_eq!(db.list_videos_with_locations().unwrap().len(), 1);
    }

    #[test]
    fn deleted_rows_excluded_from_keyword_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let (_a, _b, tag) = seeded_pair_with_b_deleted(&db);
        assert_eq!(db.count_videos_for_tag(&tag).unwrap(), 1);
    }

    #[test]
    fn deleted_rows_excluded_from_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let (_a, b, _t) = seeded_pair_with_b_deleted(&db);
        assert!(db.list_for_proxy_detection().unwrap().iter().all(|c| c.id != b));
        assert!(db.list_for_auto_grouping().unwrap().iter().all(|c| c.id != b));
    }

    #[test]
    fn deleted_rows_excluded_from_search() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        seeded_pair_with_b_deleted(&db);
        let (r, total) =
            crate::search::SearchEngine::search(&db, ".mov", 50, 0, &[]).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(total, 1);
        let (r, total) = crate::search::SearchEngine::advanced_search(
            &db,
            &crate::search::SearchFilters::default(),
            50,
            0,
        )
        .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(total, 1);
    }

    #[test]
    fn prune_listing_skips_deleted_and_delete_keeps_first_timestamp() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let id = db
            .add_video("photos://x", "x.mov", None, None, Some(1))
            .unwrap();
        db.get_connection()
            .unwrap()
            .execute(
                "UPDATE videos SET source_kind='photo', source_id='x' WHERE id=?",
                [&id],
            )
            .unwrap();
        assert_eq!(db.list_videos_by_source_kind("photo").unwrap().len(), 1);
        db.delete_video(&id).unwrap();
        let ts = |db: &Database| -> i64 {
            db.get_connection()
                .unwrap()
                .query_row("SELECT deleted_at FROM videos WHERE id=?", [&id], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        let first = ts(&db);
        assert!(db.list_videos_by_source_kind("photo").unwrap().is_empty());
        std::thread::sleep(std::time::Duration::from_millis(5));
        db.delete_video(&id).unwrap();
        assert_eq!(ts(&db), first, "original tombstone timestamp kept");
    }

    #[test]
    fn undelete_makes_video_visible_and_reingestable() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let id = seed_meta(&db, "photos://x", "x.mov", None, None, None);
        assert!(db.is_fully_indexed("photos://x").unwrap());
        db.delete_video(&id).unwrap();
        assert!(
            !db.is_fully_indexed("photos://x").unwrap(),
            "deleted → re-ingest"
        );
        assert!(db.is_video_deleted(&id));
        assert!(db.undelete_video(&id).unwrap());
        assert!(db.is_fully_indexed("photos://x").unwrap());
        let (reps, _) = db
            .list_videos_grouped(50, 0, "name", true, &FilterSpec::default())
            .unwrap();
        assert_eq!(reps.len(), 1);
    }

    #[test]
    fn copy_detection_ignores_deleted_video() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let id = db
            .add_video("/l/a.mov", "a.mov", None, None, Some(1000))
            .unwrap();
        db.add_video_location(&id, "/l/a.mov", "a.mov", Some(1000))
            .unwrap();
        assert_eq!(
            db.find_location_by_filename_size("a.mov", 1000, "/m/a.mov")
                .unwrap(),
            Some(id.clone())
        );
        db.delete_video(&id).unwrap();
        assert_eq!(
            db.find_location_by_filename_size("a.mov", 1000, "/m/a.mov")
                .unwrap(),
            None
        );
    }

    // ── marks_rev trigger tests ───────────────────────────────────────────────
    //
    // The `marks_rev` column is bumped by DB triggers whenever any user-editable
    // mark (tags, collections, rating, color label, notes) changes. These tests
    // verify that each trigger type fires correctly.

    fn get_marks_rev(db: &Database, video_id: &str) -> i64 {
        db.get_connection()
            .unwrap()
            .query_row(
                "SELECT marks_rev FROM videos WHERE id = ?1",
                [video_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn marks_rev_incremented_by_tag_add() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let vid = db.add_video("/l/a.mov", "a.mov", None, None, Some(1)).unwrap();
        let rev0 = get_marks_rev(&db, &vid);

        let tag_id = db.create_tag("test-tag", None).unwrap();
        db.tag_video(&vid, &tag_id).unwrap();

        let rev1 = get_marks_rev(&db, &vid);
        assert!(rev1 > rev0, "marks_rev must increase after tag add (was {rev0}, now {rev1})");
    }

    #[test]
    fn marks_rev_incremented_by_tag_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let vid = db.add_video("/l/b.mov", "b.mov", None, None, Some(1)).unwrap();
        let tag_id = db.create_tag("remove-tag", None).unwrap();
        db.tag_video(&vid, &tag_id).unwrap();

        let rev0 = get_marks_rev(&db, &vid);
        db.untag_video(&vid, &tag_id).unwrap();
        let rev1 = get_marks_rev(&db, &vid);

        assert!(rev1 > rev0, "marks_rev must increase after tag remove (was {rev0}, now {rev1})");
    }

    #[test]
    fn marks_rev_incremented_by_rating_set() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let vid = db.add_video("/l/c.mov", "c.mov", None, None, Some(1)).unwrap();
        let rev0 = get_marks_rev(&db, &vid);

        db.update_video_rating(&vid, 4).unwrap();
        let rev1 = get_marks_rev(&db, &vid);

        assert!(rev1 > rev0, "marks_rev must increase after rating set (was {rev0}, now {rev1})");
    }

    #[test]
    fn marks_rev_incremented_by_color_label_set() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let vid = db.add_video("/l/d.mov", "d.mov", None, None, Some(1)).unwrap();
        let rev0 = get_marks_rev(&db, &vid);

        db.update_video_color_label(&vid, "red").unwrap();
        let rev1 = get_marks_rev(&db, &vid);

        assert!(
            rev1 > rev0,
            "marks_rev must increase after color_label set (was {rev0}, now {rev1})"
        );
    }

    #[test]
    fn marks_rev_incremented_by_collection_add() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let vid = db.add_video("/l/e.mov", "e.mov", None, None, Some(1)).unwrap();
        let rev0 = get_marks_rev(&db, &vid);

        let coll_id = db.create_collection("my-coll", false, None).unwrap();
        db.add_to_collection(&coll_id, &vid).unwrap();
        let rev1 = get_marks_rev(&db, &vid);

        assert!(
            rev1 > rev0,
            "marks_rev must increase after collection membership add (was {rev0}, now {rev1})"
        );
    }

    #[test]
    fn marks_rev_incremented_by_collection_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        let vid = db.add_video("/l/f.mov", "f.mov", None, None, Some(1)).unwrap();
        let coll_id = db.create_collection("rm-coll", false, None).unwrap();
        db.add_to_collection(&coll_id, &vid).unwrap();

        let rev0 = get_marks_rev(&db, &vid);
        db.remove_from_collection(&coll_id, &vid).unwrap();
        let rev1 = get_marks_rev(&db, &vid);

        assert!(
            rev1 > rev0,
            "marks_rev must increase after collection membership remove (was {rev0}, now {rev1})"
        );
    }

    #[test]
    fn location_filter_and_search_treat_like_metachars_literally() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_db(&tmp);
        db.add_video("/v/Project_007/a.mov", "a.mov", None, None, None).unwrap();
        db.add_video("/v/ProjectX007/b.mov", "b.mov", None, None, None).unwrap();
        db.add_video("/v/project_007/c.mov", "c.mov", None, None, None).unwrap();
        db.add_video("/v/p/a_b.mov", "a_b.mov", None, None, None).unwrap();
        db.add_video("/v/p/axb.mov", "axb.mov", None, None, None).unwrap();

        let names = |spec: &FilterSpec| -> Vec<String> {
            db.list_videos_grouped(50, 0, "name", true, spec)
                .unwrap()
                .0
                .into_iter()
                .map(|v| v.filename)
                .collect()
        };
        let loc = |l: &str| FilterSpec { location_filter: l.to_string(), ..Default::default() };
        assert_eq!(names(&loc("/v/Project_007/")), vec!["a.mov"]);
        assert_eq!(names(&loc("/v/Project_007")), vec!["a.mov"]);
        assert_eq!(db.count_videos_in_path("/v/Project_007").unwrap(), 1);
        assert_eq!(db.count_videos_in_path("/v/project_007/").unwrap(), 1);

        let q = |s: &str| FilterSpec { search_query: s.to_string(), ..Default::default() };
        assert_eq!(names(&q("a_b")), vec!["a_b.mov"]);
        assert!(names(&q("%")).is_empty());
    }
}
