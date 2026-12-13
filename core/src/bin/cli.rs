// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ReelVault Contributors

use anyhow::Context;
use clap::{Parser, Subcommand};
use humansize::{format_size, BINARY};
use prettytable::{Cell, Row, Table};
use rusqlite::types::ValueRef;
use serde::Serialize;
use serde_json::{Map, Number, Value};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use reelvault_core::db::{Database, VideoRecord};
use reelvault_core::indexing::{IndexingEngine, ScanConfig};
use reelvault_core::metadata::MetadataExtractor;
use reelvault_core::post_index;
use reelvault_core::search::SearchEngine;

#[derive(Parser)]
#[command(name = "reelvault-cli")]
#[command(about = "ReelVault CLI testing tool", long_about = "Test and debug the ReelVault core")]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    #[arg(global = true, long, default_value = "")]
    db_path: String,

    /// Emit JSON for list, meta, search, and stats. Other subcommands ignore this flag.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Scan and index a directory of videos
    Scan {
        /// Path to scan
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Recursive scan
        #[arg(short, long)]
        recursive: bool,
    },

    /// List all videos in the database
    List {
        /// Number of results
        #[arg(short, long, default_value = "20")]
        limit: i64,

        /// Offset
        #[arg(short, long, default_value = "0")]
        offset: i64,
    },

    /// Get metadata for a video
    Meta {
        /// Video ID
        #[arg(value_name = "VIDEO_ID")]
        video_id: String,
    },

    /// Search for videos
    Search {
        /// Search query
        #[arg(value_name = "QUERY")]
        query: String,

        /// Limit results
        #[arg(short, long, default_value = "20")]
        limit: i64,
    },

    /// Extract metadata from a single video file
    Extract {
        /// Path to video file
        #[arg(value_name = "FILE")]
        file: PathBuf,
    },

    /// Re-extract metadata (camera / lens / EXIF) for videos already in
    /// the catalog, in place. Unlike `scan` this does NOT walk the
    /// filesystem, regenerate thumbnails, or run post-index work — it
    /// only refreshes the `metadata` table. Use it to apply a metadata
    /// extraction change to an existing catalog without a full rescan.
    RefreshMetadata {
        /// Only refresh videos whose stored path starts with this prefix
        /// (default: every video in the catalog).
        #[arg(long, default_value = "")]
        under: String,
    },

    /// Generate thumbnail for a video
    Thumbnail {
        /// Path to video file
        #[arg(value_name = "FILE")]
        file: PathBuf,

        /// Output directory
        #[arg(short, long)]
        output: PathBuf,
    },

    /// Show database statistics
    Stats,

    /// Add a library location
    AddLib {
        /// Path to add
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Recursive
        #[arg(short, long)]
        recursive: bool,
    },

    /// List library locations
    ListLib,

    /// Create a test tag
    CreateTag {
        /// Tag name
        #[arg(value_name = "NAME")]
        name: String,

        /// Tag color (hex)
        #[arg(short, long)]
        color: Option<String>,
    },

    /// List all tags
    ListTags,

    /// Tag a video
    Tag {
        /// Video ID
        #[arg(value_name = "VIDEO_ID")]
        video_id: String,

        /// Tag ID
        #[arg(value_name = "TAG_ID")]
        tag_id: String,
    },

    /// Performance benchmark
    Bench {
        /// Path to scan for benchmark
        #[arg(value_name = "PATH")]
        path: PathBuf,
    },
}

#[derive(Serialize)]
struct ListVideo<'a> {
    id: &'a str,
    filename: &'a str,
    file_size_bytes: Option<i64>,
    indexed_at: i64,
}

#[derive(Serialize)]
struct SearchVideo<'a> {
    id: &'a str,
    filename: &'a str,
    path: &'a str,
}

#[derive(Serialize)]
struct VideoMetadata {
    id: String,
    filename: String,
    path: String,
    file_size_bytes: Option<i64>,
    hash: Option<String>,
    is_online: bool,
    indexed_at: i64,
    tags: Vec<String>,
    #[serde(flatten)]
    metadata: Map<String, Value>,
}

#[derive(Default, Serialize)]
struct CatalogStats {
    total_videos: i64,
    total_tags: usize,
    total_collections: usize,
    library_locations: usize,
    library_size_bytes: i64,
    codec_distribution: BTreeMap<String, i64>,
    resolution_distribution: BTreeMap<String, i64>,
}

#[derive(Serialize)]
struct JsonError<'a> {
    error: &'a str,
}

fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    let document = serde_json::to_string(value)?;
    writeln!(io::stdout().lock(), "{document}")?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    // Select the rustls crypto provider before any TLS work. A scan's
    // post-index sensor fetch (reqwest) builds a rustls 0.23 ClientConfig, which
    // panics unless a provider is installed (both aws-lc-rs and ring are in the
    // tree, so auto-selection can't pick one). See `install_crypto_provider`.
    reelvault_core::install_crypto_provider();

    let cli = Cli::parse();
    let json = cli.json
        && matches!(
            cli.command,
            Commands::List { .. }
                | Commands::Meta { .. }
                | Commands::Search { .. }
                | Commands::Stats
        );
    let logging = tracing_subscriber::fmt().with_max_level(tracing::Level::INFO);
    if json {
        logging.with_writer(io::stderr).init();
    } else {
        logging.init();
    }

    // Get database path
    let db_path = if !cli.db_path.is_empty() {
        PathBuf::from(&cli.db_path)
    } else {
        get_default_db_path()?
    };

    if !json {
        println!("📚 ReelVault CLI v{}", env!("CARGO_PKG_VERSION"));
        println!("Database: {}\n", db_path.display());
    }

    // Initialize database. Wrapped in `Arc` so scan-related commands
    // can hand a clone to the post-index worker pool inside
    // [`IndexingEngine::scan_directory`]. Other subcommands still
    // take a `&Database` borrow via auto-deref.
    let db = Arc::new(Database::new(&db_path)?);
    db.initialize().await?;

    match cli.command {
        Commands::Scan { path, recursive } => cmd_scan(Arc::clone(&db), &path, recursive).await?,
        Commands::List { limit, offset } => cmd_list(&db, limit, offset, json).await?,
        Commands::Meta { video_id } => return cmd_meta(&db, &video_id, json).await,
        Commands::Search { query, limit } => cmd_search(&db, &query, limit, json).await?,
        Commands::Extract { file } => cmd_extract(&file)?,
        Commands::RefreshMetadata { under } => cmd_refresh_metadata(Arc::clone(&db), &under)?,
        Commands::Thumbnail { file, output } => cmd_thumbnail(&file, &output)?,
        Commands::Stats => cmd_stats(&db, json).await?,
        Commands::AddLib { path, recursive } => cmd_add_lib(&db, &path, recursive).await?,
        Commands::ListLib => cmd_list_lib(&db).await?,
        Commands::CreateTag { name, color } => cmd_create_tag(&db, &name, color.as_deref()).await?,
        Commands::ListTags => cmd_list_tags(&db).await?,
        Commands::Tag { video_id, tag_id } => cmd_tag(&db, &video_id, &tag_id).await?,
        Commands::Bench { path } => cmd_bench(Arc::clone(&db), &path).await?,
    }

    Ok(ExitCode::SUCCESS)
}

async fn cmd_scan(
    db: Arc<Database>,
    path: &std::path::Path,
    recursive: bool,
) -> anyhow::Result<()> {
    println!("🔍 Scanning: {}", path.display());
    println!("   Recursive: {}\n", recursive);

    let start = Instant::now();
    let cache_path = get_cache_path()?;

    IndexingEngine::scan_directory(
        db,
        ScanConfig {
            path,
            recursive,
            thumbnail_cache: &cache_path,
            filename_date: None,
            post_index_options: post_index::Options::default(),
            events: None, // CLI doesn't surface post-index progress events
        },
        |progress| {
            if !progress.current_file.is_empty() {
                println!(
                    "  {} | Found: {} | Indexed: {} | Progress: {:.1}%",
                    progress.status, progress.videos_found, progress.videos_indexed, progress.progress_percent
                );
            }
        },
    )?;

    let elapsed = start.elapsed();
    println!(
        "\n✅ Scan complete in {:.2}s",
        elapsed.as_secs_f64()
    );

    Ok(())
}

async fn cmd_list(db: &Database, limit: i64, offset: i64, json: bool) -> anyhow::Result<()> {
    let (videos, total) = db.list_videos(limit, offset)?;

    if json {
        let rows: Vec<_> = videos
            .iter()
            .map(|video| ListVideo {
                id: &video.id,
                filename: &video.filename,
                file_size_bytes: video.file_size_bytes,
                indexed_at: video.indexed_at,
            })
            .collect();
        return print_json(&rows);
    }

    let mut table = Table::new();
    table.add_row(Row::new(vec![
        Cell::new("ID"),
        Cell::new("Filename"),
        Cell::new("Size"),
        Cell::new("Added"),
    ]));

    for video in &videos {
        let size_str = format_size(video.file_size_bytes.unwrap_or(0) as u64, BINARY);
        let date_str = if video.indexed_at > 0 {
            format_date_ms(video.indexed_at)
        } else {
            "Unknown".to_string()
        };

        table.add_row(Row::new(vec![
            Cell::new(&video.id[..8.min(video.id.len())]),
            Cell::new(&video.filename),
            Cell::new(&size_str),
            Cell::new(&date_str),
        ]));
    }

    println!("📹 Videos ({} of {}):\n", videos.len(), total);
    table.printstd();
    println!(
        "\nShowing {}-{} of {} videos",
        offset + 1,
        (offset + videos.len() as i64).min(total),
        total
    );

    Ok(())
}

fn print_json_metadata(db: &Database, video: VideoRecord) -> anyhow::Result<()> {
    let tags = db.get_video_tags(&video.id)?;
    let conn = db.get_connection()?;
    let mut stmt = conn.prepare(
        "SELECT m.* FROM videos v LEFT JOIN metadata m ON m.video_id = v.id WHERE v.id = ?",
    )?;
    // Use the live schema so this includes columns added by migrations.
    let columns: Vec<_> = stmt.column_names().into_iter().map(str::to_owned).collect();
    let mut rows = stmt.query([&video.id])?;
    let row = rows.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let metadata = columns
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(number) => Value::from(number),
                ValueRef::Real(number) => {
                    Value::Number(Number::from_f64(number).with_context(|| {
                        format!("Metadata column `{name}` contains a non-finite REAL value")
                    })?)
                }
                ValueRef::Text(_) => Value::from(row.get::<_, String>(index)?),
                ValueRef::Blob(bytes) => Value::from(bytes),
            };
            Ok((name, value))
        })
        .collect::<anyhow::Result<Map<String, Value>>>()?;
    print_json(&VideoMetadata {
        id: video.id,
        filename: video.filename,
        path: video.path,
        file_size_bytes: video.file_size_bytes,
        hash: video.hash,
        is_online: video.is_online != 0,
        indexed_at: video.indexed_at,
        tags,
        metadata,
    })
}

async fn cmd_meta(db: &Database, video_id: &str, json: bool) -> anyhow::Result<ExitCode> {
    match db.get_video(video_id)? {
        Some(video) if json => print_json_metadata(db, video)?,
        Some(video) => {
            println!("📹 Video: {}\n", video.filename);
            println!("  ID:       {}", video.id);
            println!("  Path:     {}", video.path);
            println!("  Size:     {}", format_size(video.file_size_bytes.unwrap_or(0) as u64, BINARY));
            println!("  Hash:     {}", video.hash.unwrap_or_else(|| "None".to_string()));
            println!("  Online:   {}", video.is_online != 0);
            println!("  Added:    {}\n", format_date_ms(video.indexed_at));

            // Try to get metadata
            let conn = db.get_connection()?;
            match conn.query_row(
                "SELECT duration_ms, width, height, fps, codec_video, codec_audio, bitrate, color_space
                 FROM metadata WHERE video_id = ?",
                [video_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i32>(1)?,
                        row.get::<_, i32>(2)?,
                        row.get::<_, f64>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, Option<String>>(7)?,
                    ))
                },
            ) {
                Ok((duration, width, height, fps, codec_v, codec_a, bitrate, color)) => {
                    println!("📊 Technical Metadata:");
                    println!("  Duration: {:.2}s", duration as f64 / 1000.0);
                    println!("  Resolution: {}x{}", width, height);
                    println!("  FPS: {:.2}", fps);
                    println!("  Codec (V): {}", codec_v.unwrap_or_else(|| "Unknown".to_string()));
                    println!("  Codec (A): {}", codec_a.unwrap_or_else(|| "Unknown".to_string()));
                    println!("  Bitrate: {} kbps", bitrate / 1000);
                    println!("  Color: {}\n", color.unwrap_or_else(|| "Unknown".to_string()));
                }
                Err(_) => {
                    println!("  (No metadata extracted yet)\n");
                }
            }

            // Get tags
            let tags = db.get_video_tags(video_id)?;
            if !tags.is_empty() {
                println!("🏷️  Tags: {}", tags.join(", "));
            }
        }
        None => {
            let message = format!("Video not found: {video_id}");
            if json {
                print_json(&JsonError { error: &message })?;
            } else {
                println!("❌ {message}");
            }
            return Ok(ExitCode::FAILURE);
        }
    }

    Ok(ExitCode::SUCCESS)
}

async fn cmd_search(db: &Database, query: &str, limit: i64, json: bool) -> anyhow::Result<()> {
    if !json {
        println!("🔎 Searching for: \"{}\"\n", query);
    }

    let (results, total) = SearchEngine::search(db, query, limit, 0, &[])?;

    if json {
        let rows: Vec<_> = results
            .iter()
            .map(|result| SearchVideo {
                id: &result.video_id,
                filename: &result.filename,
                path: &result.path,
            })
            .collect();
        return print_json(&rows);
    }

    if results.is_empty() {
        println!("No results found.");
        return Ok(());
    }

    let mut table = Table::new();
    table.add_row(Row::new(vec![
        Cell::new("ID"),
        Cell::new("Filename"),
        Cell::new("Path"),
    ]));

    for result in &results {
        table.add_row(Row::new(vec![
            Cell::new(&result.video_id[..8.min(result.video_id.len())]),
            Cell::new(&result.filename),
            Cell::new(&result.path),
        ]));
    }

    println!("{}\n", table);
    println!("Found {} of {} results", results.len(), total);

    Ok(())
}

fn cmd_extract(file: &std::path::Path) -> anyhow::Result<()> {
    println!("🎬 Extracting metadata from: {}\n", file.display());

    let start = Instant::now();
    let probe = MetadataExtractor::extract(file)?;
    let elapsed = start.elapsed();

    if let Some(video_stream) = probe.streams.iter().find(|s| s.codec_type == Some("video".to_string())) {
        println!("✅ Metadata extracted in {:.2}s\n", elapsed.as_secs_f64());

        if let Some(width) = video_stream.width {
            print!("Resolution: {}x{}", width, video_stream.height.unwrap_or(0));
        }
        if let Some(fps) = &video_stream.r_frame_rate {
            print!(" | FPS: {}", fps);
        }
        if let Some(codec) = &video_stream.codec_name {
            print!(" | Codec: {}", codec);
        }
        println!();

        if let Some(duration) = probe.format.duration {
            println!("Duration: {:.2}s", duration);
        }
        if let Some(bitrate) = probe.format.bit_rate {
            println!("Bitrate: {} kbps", bitrate / 1000);
        }

        // EXIF data
        if let Some(tags) = &video_stream.tags {
            println!("\nEXIF/Camera Data:");
            for (key, value) in tags.0.iter() {
                println!("  {}: {}", key, value);
            }
        }

        // What ReelVault's native XMP parser pulls out of the embedded
        // packet — this is what actually drives camera_model / lens_model,
        // and it isn't visible in the ffprobe tags above.
        match reelvault_core::xmp::read_xmp(file) {
            Ok(Some(x)) => {
                println!("\nNative XMP packet:");
                println!("  make:  {:?}", x.make);
                println!("  model: {:?}", x.model);
                println!("  lens:  {:?}", x.lens);
            }
            Ok(None) => println!("\nNative XMP packet: (none embedded)"),
            Err(e) => println!("\nNative XMP packet: (read error: {e})"),
        }
    } else {
        println!("❌ No video stream found");
    }

    Ok(())
}

/// Re-extract metadata in place for already-indexed videos. Metadata
/// only — no filesystem walk, no thumbnails, no post-index. Parallel
/// over rayon; the FFmpeg semaphore in `extract` bounds concurrent
/// ffprobe processes so this won't fork one per video.
fn cmd_refresh_metadata(db: Arc<Database>, under: &str) -> anyhow::Result<()> {
    use rayon::prelude::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    // Snapshot (id, path) up front so we don't hold a DB handle across
    // the parallel work.
    let rows: Vec<(String, String)> = {
        let conn = db.get_connection()?;
        if under.is_empty() {
            let mut stmt = conn.prepare("SELECT id, path FROM videos ORDER BY path")?;
            let it = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            it.collect::<std::result::Result<_, _>>()?
        } else {
            let mut stmt =
                conn.prepare("SELECT id, path FROM videos WHERE path LIKE ?1 ORDER BY path")?;
            let pat = format!("{under}%");
            let it = stmt.query_map([pat], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            it.collect::<std::result::Result<_, _>>()?
        }
    };

    let total = rows.len();
    println!("🔄 Refreshing metadata for {total} videos (metadata only, no thumbnails)…\n");

    let done = AtomicI64::new(0);
    let updated = AtomicI64::new(0);
    let missing = AtomicI64::new(0);
    let failed = AtomicI64::new(0);

    rows.par_iter().for_each(|(id, path)| {
        let p = std::path::Path::new(path);
        if !p.exists() {
            missing.fetch_add(1, Ordering::Relaxed);
        } else {
            match MetadataExtractor::extract(p) {
                Ok(probe) => match MetadataExtractor::store_metadata(&db, id, p, &probe, 0) {
                    Ok(_) => {
                        updated.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!("store_metadata failed for {path}: {e}");
                    }
                },
                Err(e) => {
                    failed.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!("extract failed for {path}: {e}");
                }
            }
        }
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        if n % 100 == 0 || n as usize == total {
            println!(
                "  {n}/{total}  (updated {}, missing {}, failed {})",
                updated.load(Ordering::Relaxed),
                missing.load(Ordering::Relaxed),
                failed.load(Ordering::Relaxed),
            );
        }
    });

    println!(
        "\n✅ Refresh complete: updated {}, missing {}, failed {} (of {total}).",
        updated.load(Ordering::Relaxed),
        missing.load(Ordering::Relaxed),
        failed.load(Ordering::Relaxed),
    );
    Ok(())
}

fn cmd_thumbnail(_file: &std::path::Path, _output: &std::path::Path) -> anyhow::Result<()> {
    println!("🖼️  Thumbnail generation requires database context.");
    println!("Please scan videos into the library and use 'list' command to see thumbnail status.");
    Ok(())
}

async fn cmd_stats(db: &Database, json: bool) -> anyhow::Result<()> {
    let (_videos, total_videos) = db.list_videos(1, 0)?;
    let mut stats = CatalogStats {
        total_videos,
        total_tags: db.list_tags()?.len(),
        total_collections: db.list_collections()?.len(),
        library_locations: db.list_library_locations()?.len(),
        ..CatalogStats::default()
    };

    if !json {
        print_stats_table(&stats);
    }

    if stats.total_videos > 0 {
        let conn = db.get_connection()?;
        let total_size = conn.query_row(
            "SELECT COALESCE(SUM(file_size_bytes), 0) FROM videos",
            [],
            |row| row.get::<_, i64>(0),
        );
        if json {
            stats.library_size_bytes = total_size?;
        } else {
            println!(
                "\nLibrary Size: {}",
                format_size(total_size.unwrap_or(0) as u64, BINARY)
            );
        }

        let codecs = stats_distribution(
            &conn,
            "SELECT codec_video, COUNT(*) FROM metadata WHERE codec_video IS NOT NULL GROUP BY codec_video",
        )?;
        if !json {
            print_distribution("Codec Distribution", &codecs);
        }

        let where_clause = if json {
            "WHERE width IS NOT NULL AND height IS NOT NULL"
        } else {
            ""
        };
        let resolutions = stats_distribution(
            &conn,
            &format!(
                "SELECT width || 'x' || height as res, COUNT(*) FROM metadata {where_clause}
                 GROUP BY width, height ORDER BY width DESC LIMIT 10"
            ),
        )?;

        if json {
            stats.codec_distribution = codecs.into_iter().collect();
            stats.resolution_distribution = resolutions.into_iter().collect();
        } else {
            print_distribution("Resolution Distribution", &resolutions);
        }
    }

    if json {
        print_json(&stats)?;
    }
    Ok(())
}

fn print_stats_table(stats: &CatalogStats) {
    println!("📊 Database Statistics:\n");

    let mut table = Table::new();
    table.add_row(Row::new(vec![Cell::new("Metric"), Cell::new("Value")]));
    for (label, value) in [
        ("Total Videos", stats.total_videos.to_string()),
        ("Total Tags", stats.total_tags.to_string()),
        ("Total Collections", stats.total_collections.to_string()),
        ("Library Locations", stats.library_locations.to_string()),
    ] {
        table.add_row(Row::new(vec![Cell::new(label), Cell::new(&value)]));
    }
    table.printstd();
}

fn stats_distribution(
    conn: &rusqlite::Connection,
    sql: &str,
) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

fn print_distribution(title: &str, rows: &[(String, i64)]) {
    if !rows.is_empty() {
        println!("\n{title}:");
        for (label, count) in rows {
            println!("  {label}: {count}");
        }
    }
}

async fn cmd_add_lib(
    db: &Database,
    path: &std::path::Path,
    recursive: bool,
) -> anyhow::Result<()> {
    println!("➕ Adding library location: {}", path.display());
    println!("   Recursive: {}\n", recursive);

    db.add_library_location(path.to_str().unwrap_or(""), recursive)?;
    println!("✅ Library location added");

    Ok(())
}

async fn cmd_list_lib(db: &Database) -> anyhow::Result<()> {
    let locations = db.list_library_locations()?;

    if locations.is_empty() {
        println!("No library locations configured.");
        return Ok(());
    }

    let mut table = Table::new();
    table.add_row(Row::new(vec![
        Cell::new("Path"),
        Cell::new("Recursive"),
        Cell::new("Enabled"),
        Cell::new("Last Scanned"),
    ]));

    for loc in &locations {
        let last_scanned = if let Some(ts) = loc.last_scanned {
            format_date_ms(ts)
        } else {
            "Never".to_string()
        };

        table.add_row(Row::new(vec![
            Cell::new(&loc.path),
            Cell::new(if loc.recursive { "Yes" } else { "No" }),
            Cell::new(if loc.enabled { "Yes" } else { "No" }),
            Cell::new(&last_scanned),
        ]));
    }

    println!("📁 Library Locations:\n");
    table.printstd();

    Ok(())
}

async fn cmd_create_tag(
    db: &Database,
    name: &str,
    color: Option<&str>,
) -> anyhow::Result<()> {
    let tag_id = db.create_tag(name, color)?;
    println!("✅ Tag created:");
    println!("  ID:    {}", tag_id);
    println!("  Name:  {}", name);
    if let Some(c) = color {
        println!("  Color: {}", c);
    }

    Ok(())
}

async fn cmd_list_tags(db: &Database) -> anyhow::Result<()> {
    let tags = db.list_tags()?;

    if tags.is_empty() {
        println!("No tags created yet.");
        return Ok(());
    }

    let mut table = Table::new();
    table.add_row(Row::new(vec![Cell::new("ID"), Cell::new("Name"), Cell::new("Color")]));

    for tag in &tags {
        table.add_row(Row::new(vec![
            Cell::new(&tag.id[..8.min(tag.id.len())]),
            Cell::new(&tag.name),
            Cell::new(&tag.color.clone().unwrap_or_else(|| "None".to_string())),
        ]));
    }

    println!("🏷️  Tags:\n");
    table.printstd();

    Ok(())
}

async fn cmd_tag(db: &Database, video_id: &str, tag_id: &str) -> anyhow::Result<()> {
    db.tag_video(video_id, tag_id)?;
    println!("✅ Video tagged successfully");

    Ok(())
}

async fn cmd_bench(db: Arc<Database>, path: &std::path::Path) -> anyhow::Result<()> {
    println!("⚡ Running benchmark on: {}\n", path.display());

    let cache_path = get_cache_path()?;
    let start = Instant::now();

    let db_for_stats = Arc::clone(&db);
    IndexingEngine::scan_directory(
        db,
        ScanConfig {
            path,
            recursive: true,
            thumbnail_cache: &cache_path,
            filename_date: None,
            post_index_options: post_index::Options::default(),
            events: None, // benchmark path doesn't surface post-index progress events
        },
        |progress| {
            if progress.progress_percent > 0.0 && progress.progress_percent % 10.0 < 1.0 {
                println!("  {:.0}% - {} videos found, {} indexed",
                    progress.progress_percent, progress.videos_found, progress.videos_indexed
                );
            }
        },
    )?;

    let elapsed = start.elapsed();
    let (videos, _) = db_for_stats.list_videos(1, 0)?;
    let total_videos = videos.first().map(|_| 1).unwrap_or(0);

    println!("\n📈 Benchmark Results:");
    println!("  Total time: {:.2}s", elapsed.as_secs_f64());
    println!("  Videos/sec: {:.2}", total_videos as f64 / elapsed.as_secs_f64());
    println!("  Avg per video: {:.2}ms", elapsed.as_secs_f64() * 1000.0 / total_videos as f64);

    Ok(())
}

fn get_default_db_path() -> anyhow::Result<PathBuf> {
    let data_dir = if cfg!(target_os = "macos") {
        dirs::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?
            .join("Library")
            .join("Application Support")
            .join("ReelVault")
    } else if cfg!(target_os = "windows") {
        dirs::data_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not determine data directory"))?
            .join("ReelVault")
    } else {
        dirs::data_local_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not determine data directory"))?
            .join("reelvault")
    };

    std::fs::create_dir_all(&data_dir)?;
    Ok(data_dir.join("catalog.db"))
}

fn get_cache_path() -> anyhow::Result<PathBuf> {
    let cache_dir = if cfg!(target_os = "macos") {
        dirs::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?
            .join("Library")
            .join("Caches")
            .join("ReelVault")
    } else if cfg!(target_os = "windows") {
        dirs::cache_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not determine cache directory"))?
            .join("ReelVault")
    } else {
        dirs::cache_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not determine cache directory"))?
            .join("reelvault")
    };

    std::fs::create_dir_all(&cache_dir)?;
    Ok(cache_dir)
}

fn format_date_ms(timestamp_ms: i64) -> String {
    use std::time::SystemTime;
    let duration = std::time::Duration::from_millis(timestamp_ms as u64);
    match SystemTime::UNIX_EPOCH.checked_add(duration) {
        Some(time) => {
            // Format as a simple date string
            format!("{:?}", time)
        }
        None => "Unknown".to_string(),
    }
}

