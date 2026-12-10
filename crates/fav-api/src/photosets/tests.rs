use std::path::Path;

use serde_json::{Value, json};

use super::Photosets;
use crate::tests::{Harness, TOKEN};

/// What photoset-derive does for a set: its derivatives directory, then its metadata in the
/// inbox (named so the inbox sorts in the order they were written).
fn write_set(root: &Path, rel: &str, set: &Value) {
    std::fs::create_dir_all(root.join(rel).join("t")).expect("the set directory");
    let inbox = root.join("_inbox");
    std::fs::create_dir_all(&inbox).expect("the inbox");
    let count = std::fs::read_dir(&inbox).expect("the inbox").count();
    let mut set = set.clone();
    set["rel"] = json!(rel);
    std::fs::write(inbox.join(format!("{count:06}.json")), serde_json::to_vec(&set).expect("JSON")).expect("an inbox file");
}

fn inbox(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root.join("_inbox"))
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn xiuren(issue: i64, model: &str) -> Value {
    json!({
        "schema": "photoset/1",
        "id": format!("xiuren-{issue:05}"),
        "title": format!("XiuRen No.{issue:04} {model}"),
        "rel": format!("xiuren/XiuRen No.{issue:04} {model}"),
        "brand": {"slug": "xiuren", "name": "秀人网 XiuRen"},
        "issue": issue,
        "models": [model],
        "cover": "cover.jpg",
        "source": {"site": "mteam", "torrent_id": 1},
        "path_115": format!("/115/collection/photosets/xiuren/XiuRen No.{issue:04} {model}"),
        "declared_count": 2,
        "images": [
            {"f": "0001.jpg", "bytes": 1000, "sha1": "a", "w": 2000, "h": 3000, "dhash": "0", "thumbhash": "AAAA"},
            {"f": "cover.jpg", "bytes": 1000, "sha1": "b", "w": 1200, "h": 1800, "dhash": "0", "thumbhash": "BBBB"},
        ],
        "videos": [],
        "errors": [],
        "created_at": format!("2026-12-10T06:{issue:02}:00Z"),
    })
}

async fn get(harness: &Harness, target: &str) -> Value {
    let authorization = format!("Bearer {TOKEN}");
    let answer = harness.request("GET", target, &[("Authorization", &authorization)], None).await;
    assert_eq!(answer.status, 200, "{target}: {}", answer.text());
    serde_json::from_slice(&answer.body).expect("JSON")
}

async fn harness_over(root: &Path) -> Harness {
    let mut harness = Harness::new().await;
    harness.state.photosets = Photosets::new(Some(root.to_path_buf()), harness.state.db.clone());
    harness
}

#[tokio::test]
async fn the_scan_indexes_lists_and_drops_sets() {
    let root = tempfile::tempdir().expect("a directory");
    write_set(root.path(), "xiuren/XiuRen No.0002 MOON嘉依", &xiuren(2, "MOON嘉依"));
    write_set(root.path(), "xiuren/XiuRen No.0010 刘雪妮Verna", &xiuren(10, "刘雪妮Verna"));
    let video_set = json!({
        "title": "Beautyleg Abbie",
        "brand": {"slug": "beautyleg", "name": "Beautyleg"},
        "count": {"images": 0, "videos": 1},
        "images": [],
        "videos": [{"f": "a.mp4", "bytes": 5, "w": 1920, "h": 1080, "dur": 61.5, "video": true, "thumbhash": "CCCC"}],
    });
    write_set(root.path(), "beautyleg/Abbie", &video_set);
    // Not sets: a hidden directory, lost+found. Not importable: a document without a rel.
    std::fs::create_dir_all(root.path().join(".tmp/x")).expect("a directory");
    std::fs::create_dir_all(root.path().join("lost+found")).expect("a directory");
    std::fs::write(root.path().join("_inbox/zz-bad.json"), b"{\"title\": \"no rel\"}").expect("a bad file");
    std::fs::write(root.path().join("_inbox/.tmp-partial"), b"{").expect("a temporary file");
    let harness = harness_over(root.path()).await;

    let report = harness.state.photosets.scan().await;
    assert_eq!((report.sets, report.imported, report.removed, report.failed), (3, 3, 0, 1));
    assert_eq!(report.error, None);
    // Imported documents are gone; the bad one is set aside; a temporary file is left alone.
    assert_eq!(inbox(root.path()), [".tmp-partial", "zz-bad.json.failed"]);

    let library = get(&harness, "/api/v2/photosets/library").await;
    assert_eq!(library["enabled"], true);
    assert_eq!(library["sets"], 3);
    assert_eq!(library["images"], 4);
    assert_eq!(library["files_base"], "/photosets/d");
    assert_eq!(
        library["brands"][0],
        json!({"slug": "xiuren", "name": "秀人网 XiuRen", "sets": 2, "images": 4})
    );
    assert_eq!(library["scan"]["last"]["imported"], 3);

    let page = get(&harness, "/api/v2/photosets?sort=issue&brand=xiuren").await;
    assert_eq!(page["total"], 2);
    let first = &page["items"][0];
    assert_eq!(first["title"], "XiuRen No.0010 刘雪妮Verna");
    assert_eq!(first["issue"], 10);
    assert_eq!(first["models"], json!(["刘雪妮Verna"]));
    assert_eq!(first["bytes"], 2000);
    assert_eq!(
        first["cover"],
        json!({"f": "cover.jpg", "w": 1200, "h": 1800, "bytes": 1000, "thumbhash": "BBBB"})
    );
    assert_eq!(first["derived_at"], "2026-12-10T06:10:00Z");

    // Every word must match, in any of title, models, brand and id.
    let found = get(&harness, "/api/v2/photosets?q=moon%20xiuren-00002").await;
    assert_eq!(found["total"], 1);
    assert_eq!(found["items"][0]["issue"], 2);
    let video = get(&harness, "/api/v2/photosets?q=abbie").await;
    assert_eq!(video["items"][0]["preview_video"], "a.mp4");
    assert_eq!(video["items"][0]["cover"]["video"], true);
    assert_eq!(video["items"][0]["videos"], 1);
    for sort in ["new", "old", "issue_asc", "date", "images", "random"] {
        let page = get(&harness, &format!("/api/v2/photosets?sort={sort}&seed=7&limit=2&offset=1")).await;
        assert_eq!(page["total"], 3, "{sort}");
        assert_eq!(page["items"].as_array().map(Vec::len), Some(2), "{sort}");
    }

    // A set's detail comes from the table alone: its files, where it came from, its neighbours.
    let id = first["id"].as_i64().expect("an id");
    let detail = get(&harness, &format!("/api/v2/photosets/{id}")).await;
    assert_eq!(detail["files"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        detail["files"][0],
        json!({"f": "0001.jpg", "w": 2000, "h": 3000, "bytes": 1000, "thumbhash": "AAAA"})
    );
    assert_eq!(detail["source"], json!({"site": "mteam", "torrent_id": 1}));
    assert_eq!(detail["path_115"], "/115/collection/photosets/xiuren/XiuRen No.0010 刘雪妮Verna");
    assert_eq!(detail["declared_count"], 2);
    assert_eq!(detail["code"], "xiuren-00010");
    assert_eq!(detail["errors"], 0);
    assert!(detail["neighbours"]["prev"].is_i64(), "{detail}");
    assert_eq!(detail["neighbours"]["next"], Value::Null);
    let (sha1, derive): (String, String) = sqlx::query_as("SELECT files->0->>'sha1', derive::text FROM photoset WHERE id = $1;")
        .bind(id)
        .fetch_one(harness.state.db.pool())
        .await
        .expect("the row");
    assert_eq!(sha1, "a");
    assert!(derive.contains("photoset/1"), "{derive}");

    // A set derived again is replaced but keeps its first derived_at and its source; a removed
    // directory is dropped; ids stay.
    let mut again = xiuren(10, "刘雪妮Verna");
    again["title"] = json!("XiuRen No.0010 刘雪妮");
    again["created_at"] = json!("2026-12-11T00:00:00Z");
    again["source"] = Value::Null;
    write_set(root.path(), "xiuren/XiuRen No.0010 刘雪妮Verna", &again);
    std::fs::remove_dir_all(root.path().join("xiuren/XiuRen No.0002 MOON嘉依")).expect("removed");
    let report = harness.state.photosets.scan().await;
    assert_eq!((report.sets, report.imported, report.removed), (2, 1, 1));
    let detail = get(&harness, &format!("/api/v2/photosets/{id}")).await;
    assert_eq!(detail["title"], "XiuRen No.0010 刘雪妮");
    assert_eq!(detail["derived_at"], "2026-12-10T06:10:00Z");
    assert_eq!(detail["source"]["site"], "mteam");
    assert_eq!(get(&harness, "/api/v2/photosets").await["total"], 2);

    // An emptied mount point keeps the index.
    std::fs::remove_dir_all(root.path().join("xiuren")).expect("removed");
    std::fs::remove_dir_all(root.path().join("beautyleg")).expect("removed");
    let report = harness.state.photosets.scan().await;
    assert!(report.error.is_some());
    assert_eq!(get(&harness, "/api/v2/photosets").await["total"], 2);
    harness.finish().await;
}

#[tokio::test]
async fn the_routes_need_the_token_and_validate_parameters() {
    let root = tempfile::tempdir().expect("a directory");
    let harness = harness_over(root.path()).await;
    let answer = harness.request("GET", "/api/v2/photosets", &[], None).await;
    assert_eq!(answer.status, 401);
    let authorization = format!("Bearer {TOKEN}");
    for target in [
        "/api/v2/photosets?sort=nope",
        "/api/v2/photosets?limit=0",
        "/api/v2/photosets?offset=-1",
    ] {
        let answer = harness.request("GET", target, &[("Authorization", &authorization)], None).await;
        assert_eq!(answer.status, 422, "{target}");
    }
    let answer = harness
        .request("GET", "/api/v2/photosets/999", &[("Authorization", &authorization)], None)
        .await;
    assert_eq!(answer.status, 404);
    assert_eq!(answer.error_code(), "photoset_not_found");
    let answer = harness
        .request("POST", "/api/v2/photosets/rescan", &[("Authorization", &authorization)], None)
        .await;
    assert_eq!(answer.status, 202);
    harness.finish().await;
}

#[tokio::test]
async fn a_library_that_is_not_mounted_is_empty() {
    let harness = Harness::new().await;
    let library = get(&harness, "/api/v2/photosets/library").await;
    assert_eq!(library["enabled"], false);
    assert_eq!(library["sets"], 0);
    assert_eq!(get(&harness, "/api/v2/photosets").await["items"], json!([]));
    harness.finish().await;
}

#[tokio::test]
async fn derivatives_are_served_without_a_token_and_nothing_else_is() {
    let root = tempfile::tempdir().expect("a directory");
    write_set(root.path(), "xiuren/XiuRen No.0002 MOON嘉依", &xiuren(2, "MOON嘉依"));
    let thumb = root.path().join("xiuren/XiuRen No.0002 MOON嘉依/t/0001.jpg.avif");
    std::fs::write(&thumb, b"avif bytes").expect("a thumbnail");
    let harness = harness_over(root.path()).await;

    let answer = harness
        .request(
            "GET",
            "/photosets/d/xiuren/XiuRen%20No.0002%20MOON%E5%98%89%E4%BE%9D/t/0001.jpg.avif",
            &[],
            None,
        )
        .await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.header("content-type"), Some("image/avif"));
    assert_eq!(answer.header("cache-control"), Some("public, max-age=604800"));
    assert_eq!(&answer.body[..], b"avif bytes");

    for target in [
        "/photosets/d/_inbox/000000.json",
        "/photosets/d/xiuren/XiuRen%20No.0002%20MOON%E5%98%89%E4%BE%9D/t/../../../_inbox/000000.json",
        "/photosets/d/xiuren/XiuRen%20No.0002%20MOON%E5%98%89%E4%BE%9D/t/missing.avif",
        "/photosets/o/xiuren/x/0001.jpg",
    ] {
        let answer = harness.request("GET", target, &[], None).await;
        assert_eq!(answer.status, 404, "{target}");
    }
    harness.finish().await;
}
