// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ReelVault Contributors

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use reelvault_core::db::Database;
use reelvault_core::metadata::{FFProbeOutput, MetadataExtractor};
use rusqlite::params;
use serde_json::{json, Value};
use tempfile::TempDir;

struct Catalog {
    db: Database,
    path: PathBuf,
    dir: TempDir,
}

impl Catalog {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.db");
        let db = Database::new(&path).unwrap();
        db.initialize().await.unwrap();
        Self { db, path, dir }
    }

    async fn with_videos() -> (Self, String, String) {
        let catalog = Self::new().await;
        let db = &catalog.db;
        let first_path = catalog.dir.path().join("clip-a.mp4");
        let second_path = catalog.dir.path().join("clip-b.mp4");
        let first = db
            .add_video(
                first_path.to_str().unwrap(),
                "clip-a.mp4",
                None,
                Some("first-hash"),
                Some(120),
            )
            .unwrap();
        let second = db
            .add_video(
                second_path.to_str().unwrap(),
                "clip-b.mp4",
                None,
                None,
                None,
            )
            .unwrap();

        let probe: FFProbeOutput = serde_json::from_value(json!({
            "streams": [{
                "codec_type": "video",
                "codec_name": "h264",
                "width": 1920,
                "height": 1080,
                "r_frame_rate": "25/1",
                "color_space": "bt709"
            }],
            "format": { "duration": "2.5", "bit_rate": "1200000" }
        }))
        .unwrap();
        MetadataExtractor::store_metadata(db, &first, &first_path, &probe, 120).unwrap();
        db.update_gps_coordinates(&second, 12.5, -25.5, 0.0)
            .unwrap();
        db.update_capture_date(&second, 12_345).unwrap();
        let tag = db.create_tag("Field \"notes\"", None).unwrap();
        db.tag_video(&first, &tag).unwrap();
        db.create_collection("Selects", false, None).unwrap();
        db.add_library_location(catalog.dir.path().to_str().unwrap(), true)
            .unwrap();

        let conn = db.get_connection().unwrap();
        for (id, timestamp) in [(&first, 1000), (&second, 2000)] {
            conn.execute(
                "UPDATE videos SET indexed_at = ? WHERE id = ?",
                params![timestamp, id],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE metadata SET audio_loudness = x'0001ff' WHERE video_id = ?",
            [&first],
        )
        .unwrap();
        // A high-width row with no height must be excluded from the resolution groups.
        conn.execute(
            "UPDATE metadata SET width = 9999 WHERE video_id = ?",
            [&second],
        )
        .unwrap();
        (catalog, first, second)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_reelvault-cli"))
            .env("NO_COLOR", "1")
            .arg("--db-path")
            .arg(&self.path)
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert_success(&output);
        assert!(String::from_utf8_lossy(&output.stderr).contains("Database schema initialized"));
        parse_json(&output.stdout)
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn parse_json(stdout: &[u8]) -> Value {
    assert_eq!(stdout.iter().filter(|&&byte| byte == b'\n').count(), 1);
    assert!(stdout.ends_with(b"\n"));
    serde_json::from_slice(stdout)
        .unwrap_or_else(|err| panic!("invalid JSON ({err}): {}", String::from_utf8_lossy(stdout)))
}

#[tokio::test]
async fn list_and_search_json() {
    let (catalog, first, second) = Catalog::with_videos().await;
    let older = json!({
        "id": first, "filename": "clip-a.mp4", "file_size_bytes": 120, "indexed_at": 1000
    });
    let newer = json!({
        "id": second, "filename": "clip-b.mp4", "file_size_bytes": null, "indexed_at": 2000
    });
    assert_eq!(catalog.json(&["list", "--json"]), json!([newer, older]));
    assert_eq!(
        catalog.json(&["list", "--json", "--limit", "1", "--offset", "1"]),
        json!([older])
    );
    assert_eq!(
        catalog.json(&["list", "--json", "--offset", "2"]),
        json!([])
    );

    let first_match = json!({
        "id": first, "filename": "clip-a.mp4", "path": catalog.dir.path().join("clip-a.mp4")
    });
    let second_match = json!({
        "id": second, "filename": "clip-b.mp4", "path": catalog.dir.path().join("clip-b.mp4")
    });
    assert_eq!(
        catalog.json(&["search", "clip-", "--json"]),
        json!([second_match, first_match])
    );
    assert_eq!(
        catalog.json(&["search", "clip-a", "--json"]),
        json!([first_match])
    );
    assert_eq!(catalog.json(&["search", "no-match", "--json"]), json!([]));
}

#[tokio::test]
async fn meta_json() {
    let (catalog, first, second) = Catalog::with_videos().await;
    let meta = catalog.json(&["meta", &first, "--json"]);
    for (key, expected) in json!({
        "id": first,
        "filename": "clip-a.mp4",
        "path": catalog.dir.path().join("clip-a.mp4"),
        "file_size_bytes": 120,
        "hash": "first-hash",
        "is_online": true,
        "indexed_at": 1000,
        "tags": ["Field \"notes\""],
        "video_id": first,
        "duration_ms": 2500,
        "width": 1920,
        "height": 1080,
        "fps": 25.0,
        "codec_video": "h264",
        "codec_audio": null,
        "bitrate": 1200000,
        "color_space": "bt709",
        "gps_latitude": null,
        "lens_model": null,
        "audio_loudness": [0, 1, 255]
    })
    .as_object()
    .unwrap()
    {
        assert_eq!(meta.get(key), Some(expected), "{key}");
    }
    let probe: Value = serde_json::from_str(meta["metadata_json"].as_str().unwrap()).unwrap();
    assert_eq!(probe["format"]["duration"], 2.5);

    let sparse = catalog.json(&["meta", &second, "--json"]);
    assert_eq!(sparse["gps_latitude"], 12.5);
    assert_eq!(sparse["gps_altitude"], 0.0);
    assert_eq!(sparse["creation_date"], 12_345);
    assert_eq!(sparse["frame_count"], 0);
    assert_eq!(sparse.get("height"), Some(&Value::Null));
    assert_eq!(sparse.get("file_size_bytes"), Some(&Value::Null));
    assert_eq!(sparse.get("hash"), Some(&Value::Null));
    assert_eq!(sparse["tags"], json!([]));

    let conn = catalog.db.get_connection().unwrap();
    conn.execute("DELETE FROM metadata WHERE video_id = ?", [&second])
        .unwrap();
    let no_row = catalog.json(&["meta", &second, "--json"]);
    assert_eq!(no_row["id"], second);
    let mut stmt = conn.prepare("PRAGMA table_info(metadata)").unwrap();
    let columns = stmt.query_map([], |row| row.get::<_, String>(1)).unwrap();
    for column in columns {
        let column = column.unwrap();
        assert!(meta.get(&column).is_some(), "missing {column}");
        assert_eq!(no_row.get(&column), Some(&Value::Null), "{column}");
    }
}

#[tokio::test]
async fn meta_json_rejects_infinite_reals() {
    let (catalog, _, video) = Catalog::with_videos().await;
    for (latitude, longitude, column) in [
        (f64::INFINITY, 0.0, "gps_latitude"),
        (0.0, f64::NEG_INFINITY, "gps_longitude"),
    ] {
        catalog
            .db
            .update_gps_coordinates(&video, latitude, longitude, 0.0)
            .unwrap();
        let output = catalog.run(&["meta", &video, "--json"]);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!(
                "Metadata column `{column}` contains a non-finite REAL value"
            )),
            "{stderr}"
        );
    }
}

#[tokio::test]
async fn stats_json() {
    let (catalog, _, _) = Catalog::with_videos().await;
    assert_eq!(
        catalog.json(&["stats", "--json"]),
        json!({
            "total_videos": 2, "total_tags": 1, "total_collections": 1, "library_locations": 1,
            "library_size_bytes": 120, "codec_distribution": { "h264": 1 },
            "resolution_distribution": { "1920x1080": 1 }
        })
    );
    assert_eq!(
        Catalog::new().await.json(&["stats", "--json"]),
        json!({
            "total_videos": 0, "total_tags": 0, "total_collections": 0, "library_locations": 0,
            "library_size_bytes": 0, "codec_distribution": {}, "resolution_distribution": {}
        })
    );
}

#[tokio::test]
async fn unknown_video() {
    let catalog = Catalog::new().await;
    let json_output = catalog.run(&["meta", "missing", "--json"]);
    assert_eq!(json_output.status.code(), Some(1));
    assert_eq!(
        parse_json(&json_output.stdout),
        json!({"error": "Video not found: missing"})
    );

    let text_output = catalog.run(&["meta", "missing"]);
    assert_eq!(text_output.status.code(), Some(1));
    assert!(text_output
        .stdout
        .ends_with("❌ Video not found: missing\n".as_bytes()));
}

fn normalize_startup_timestamp(stdout: &[u8], path: &Path) -> String {
    let stdout = std::str::from_utf8(stdout).unwrap();
    let banner = format!(
        "📚 ReelVault CLI v{}\nDatabase: {}\n\n",
        env!("CARGO_PKG_VERSION"),
        path.display()
    );
    let after_banner = stdout.strip_prefix(&banner).unwrap();
    let (trace, command_output) = after_banner.split_once('\n').unwrap();
    let (timestamp, trace) = trace.split_once(' ').unwrap();
    assert!(!timestamp.is_empty());
    assert_eq!(
        trace,
        " INFO reelvault_core::db: Database schema initialized"
    );
    format!("{banner}<timestamp> {trace}\n{command_output}")
}

#[tokio::test]
async fn legacy_output_and_global_flag() {
    let (catalog, first, second) = Catalog::with_videos().await;
    let output = catalog.run(&["list"]);
    assert_success(&output);
    assert!(output.stderr.is_empty());
    let first_id = &first[..8];
    let second_id = &second[..8];
    let first_date = format!("{:?}", SystemTime::UNIX_EPOCH + Duration::from_secs(1));
    let second_date = format!("{:?}", SystemTime::UNIX_EPOCH + Duration::from_secs(2));
    let date_width = first_date.len().max(second_date.len());
    let date_separator = "-".repeat(date_width + 2);
    let separator = format!("+----------+------------+-------+{date_separator}+");
    let table_newline = if cfg!(windows) { "\r\n" } else { "\n" };
    let db_path = catalog.path.display();
    let version = env!("CARGO_PKG_VERSION");
    let expected = format!(
        "📚 ReelVault CLI v{version}\nDatabase: {db_path}\n\n\
         <timestamp>  INFO reelvault_core::db: Database schema initialized\n\
         📹 Videos (2 of 2):\n\n\
         {separator}{table_newline}\
         | ID       | Filename   | Size  | {:date_width$} |{table_newline}\
         {separator}{table_newline}\
         | {second_id} | clip-b.mp4 | 0 B   | {second_date:date_width$} |{table_newline}\
         {separator}{table_newline}\
         | {first_id} | clip-a.mp4 | 120 B | {first_date:date_width$} |{table_newline}\
         {separator}{table_newline}\n\
         Showing 1-2 of 2 videos\n",
        "Added"
    );
    assert_eq!(
        normalize_startup_timestamp(&output.stdout, &catalog.path),
        expected
    );

    assert_eq!(
        catalog.json(&["--json", "list"]),
        catalog.json(&["list", "--json"])
    );
    let plain = catalog.run(&["list-lib"]);
    let with_flag = catalog.run(&["list-lib", "--json"]);
    assert_success(&plain);
    assert_success(&with_flag);
    assert!(with_flag.stderr.is_empty());
    assert_eq!(
        normalize_startup_timestamp(&plain.stdout, &catalog.path),
        normalize_startup_timestamp(&with_flag.stdout, &catalog.path)
    );

    let help = catalog.run(&["--help"]);
    assert_success(&help);
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("--json"));
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        help.contains(
            "Emit JSON for list, meta, search, and stats. Other subcommands ignore this flag"
        ),
        "{help}"
    );
}
