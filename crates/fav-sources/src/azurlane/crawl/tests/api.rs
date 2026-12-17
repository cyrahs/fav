//! `update()` over the catalog API (since 2026-12-07): the index, the per-skin details kept
//! between runs, the files below static.l2d.online, and the archive left as it is.

use serde_json::json;

use super::{Harness, Web, not_found, ok, test_pacing};
use crate::azurlane::l2d_sources::{
    ArchivedModel, AzurLaneModelCatalog, L2D_SU_ENGLISH_REGION, L2D_SU_PRIMARY_REGION, ModelEntry, NAGAMI_MAPPING_URL,
    l2d_su_api_index_url, l2d_su_api_skin_url, model_entry_from_dict,
};

const ROOT: &str = "https://static.l2d.online/";

fn asset(dir: char, name: char, ext: &str) -> String {
    format!(
        "azurlane/assets/{}/{}.{ext}",
        dir.to_string().repeat(16),
        name.to_string().repeat(32)
    )
}

fn url(path: &str) -> String {
    format!("{ROOT}{path}")
}

fn index_ship(ship_id: i64, skin_id: i64, ship_name: &str) -> serde_json::Value {
    json!({
        "shipGroupId": ship_id,
        "name": ship_name,
        "defaultSkinId": skin_id,
        "skins": [{"id": skin_id, "name": ship_name, "skinType": -1, "modelType": "live2d"}],
    })
}

fn index_of(region: &str, ships: &[serde_json::Value]) -> String {
    json!({"locale": region, "version": "9.8.166", "catalogRevision": "r1", "assetBaseUrl": ROOT, "ships": ships}).to_string()
}

fn index(region: &str, ship_name: &str) -> String {
    index_of(region, &[index_ship(10117, 101_170, ship_name)])
}

fn skin_detail() -> String {
    json!({
        "locale": "CN",
        "catalogRevision": "r1",
        "ship": {
            "shipGroupId": 10117,
            "name": "拉菲",
            "skins": [{
                "id": 101_170,
                "name": "拉菲",
                "painting": "lafei",
                "prefab": "lafei",
                "modelType": "live2d",
                "skinType": -1,
                "paintingFaceIds": [],
                "directResources": true,
                "assetPaths": {"paintingPaths": [asset('1', 'a', "json")]},
                "model": {"type": "live2d", "path": asset('4', 'd', "model3.json"), "key": "lafei"},
                "words": [{"key": "battle", "voiceName": "旗舰开战", "voicePath": asset('7', '0', "ogg"), "text": "……"}],
            }],
        },
    })
    .to_string()
}

fn painting_index() -> String {
    let image = asset('2', 'b', "webp");
    let mesh = asset('3', 'c', "obj");
    json!({
        "lafei": {
            "size": [1020, 992],
            "rawSize": [1024, 682],
            "position": [0, 0],
            "image": format!("../{}", image.trim_start_matches("azurlane/assets/")),
            "mesh": format!("../{}", mesh.trim_start_matches("azurlane/assets/")),
        },
        "face": {"size": [100, 100], "pivot": [0.5, 0.5], "position": [0, 0]},
    })
    .to_string()
}

fn model3() -> String {
    json!({
        "Version": 3,
        "FileReferences": {
            "Moc": format!("../{}", asset('5', 'e', "moc3").trim_start_matches("azurlane/assets/")),
            "Textures": [format!("../{}", asset('6', 'f', "webp").trim_start_matches("azurlane/assets/"))],
        },
    })
    .to_string()
}

fn skin_url() -> String {
    l2d_su_api_skin_url(L2D_SU_PRIMARY_REGION, 101_170, "r1")
}

async fn catalog_web() -> Web {
    Web::start(|_, request| catalog_reply(request)).await
}

/// The one-ship catalog and every file it names.
fn catalog_reply(request: &str) -> crate::testutil::Reply {
    {
        if request == l2d_su_api_index_url(L2D_SU_PRIMARY_REGION) {
            ok(index("CN", "拉菲"), "application/json")
        } else if request == l2d_su_api_index_url(L2D_SU_ENGLISH_REGION) {
            ok(index("EN", "Laffey"), "application/json")
        } else if request == skin_url() {
            ok(skin_detail(), "application/json")
        } else if request == NAGAMI_MAPPING_URL {
            ok("{}", "application/json")
        } else if request == url(&asset('1', 'a', "json")) {
            ok(painting_index(), "application/json")
        } else if request == url(&asset('2', 'b', "webp")) || request == url(&asset('6', 'f', "webp")) {
            ok("webp-bytes", "image/webp")
        } else if request == url(&asset('3', 'c', "obj")) {
            ok("g mesh\nv 0 0 0\n", "application/x-tgif")
        } else if request == url(&asset('4', 'd', "model3.json")) {
            ok(model3(), "application/json")
        } else if request == url(&asset('5', 'e', "moc3")) {
            ok("moc-bytes", "application/octet-stream")
        } else if request == url(&asset('7', '0', "ogg")) {
            ok("ogg-bytes", "audio/ogg")
        } else {
            not_found()
        }
    }
}

#[tokio::test]
async fn the_catalog_api_archives_a_ship_and_keeps_its_detail() {
    let harness = Harness::new().await;
    let web = catalog_web().await;
    harness
        .api_crawler_with(web.clients(), test_pacing())
        .update()
        .await
        .expect("first update");

    let live2d = harness.model("azurlane:live2d:lafei:skin-101170").await;
    assert!(live2d.completed, "{live2d:?}");
    assert_eq!(live2d.primary_url, url(&asset('4', 'd', "model3.json")));
    assert!(harness.model("azurlane:painting:lafei:skin-101170").await.completed);
    assert_eq!(harness.asset(&url(&asset('5', 'e', "moc3"))).await.status, "downloaded");
    assert_eq!(harness.asset(&url(&asset('7', '0', "ogg"))).await.status, "downloaded");
    let skin_requests = |web: &Web| web.urls().iter().filter(|seen| **seen == skin_url()).count();
    assert_eq!(skin_requests(&web), 1);

    // The ship's index entry is unchanged, so its stored detail serves the second run.
    harness
        .api_crawler_with(web.clients(), test_pacing())
        .update()
        .await
        .expect("second update");
    assert_eq!(skin_requests(&web), 1);
    assert!(harness.model("azurlane:live2d:lafei:skin-101170").await.active);
}

#[tokio::test]
async fn a_failed_skin_detail_fails_the_run_after_the_rest() {
    let harness = Harness::new().await;
    let failing = l2d_su_api_skin_url(L2D_SU_PRIMARY_REGION, 101_180, "r1");
    let answered = failing.clone();
    let web = Web::start(move |_, request| {
        if request == l2d_su_api_index_url(L2D_SU_PRIMARY_REGION) || request == l2d_su_api_index_url(L2D_SU_ENGLISH_REGION) {
            ok(
                index_of("CN", &[index_ship(10117, 101_170, "拉菲"), index_ship(10118, 101_180, "西姆斯")]),
                "application/json",
            )
        } else if request == answered {
            crate::testutil::Reply::status(502)
        } else {
            catalog_reply(request)
        }
    })
    .await;
    let error = harness
        .api_crawler_with(web.clients(), test_pacing())
        .update()
        .await
        .expect_err("the skin detail failed");
    assert!(error.message().contains("1 Azur Lane skin details failed"), "{}", error.message());
    assert_eq!(web.urls().iter().filter(|seen| **seen == failing).count(), 3);
    // The other ship is archived; the incomplete one is not stored, so the next run asks again.
    assert!(harness.model("azurlane:live2d:lafei:skin-101170").await.completed);
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM azurlane_ship_details WHERE ship_group_id = 10118")
        .fetch_one(harness.db.pool())
        .await
        .expect("count");
    assert_eq!(stored, 0);
}

fn entry(model_id: &str, primary_url: &str) -> ModelEntry {
    let payload = json!({
        "id": model_id,
        "type": "live2d",
        "source": "l2d.su",
        "character": {"key": "lafei", "id": 10117},
        "costume": {"key": "lafei", "id": 101_170},
        "resources": {"primary_url": primary_url},
    });
    model_entry_from_dict(&fav_core::pyjson::loads(&payload.to_string()).expect("json")).expect("entry")
}

#[test]
fn completed_archives_from_an_older_root_are_frozen() {
    let old = "https://static.l2d.su/al/assets/0123456789abcdef/0123456789abcdef0123456789abcdef.model3.json";
    let current = url(&asset('4', 'd', "model3.json"));
    let archived = vec![
        ArchivedModel {
            entry: entry("old-complete", old),
            completed: true,
        },
        ArchivedModel {
            entry: entry("old-incomplete", old),
            completed: false,
        },
        ArchivedModel {
            entry: entry("current-complete", &current),
            completed: true,
        },
        ArchivedModel {
            entry: entry("moved", old),
            completed: true,
        },
    ];
    let catalog = AzurLaneModelCatalog {
        entries: vec![
            entry("old-complete", old),
            entry("old-incomplete", &current),
            entry("current-complete", &current),
            entry("moved", &current),
        ],
        nagami_fallback_candidates: Vec::new(),
    };
    let frozen = super::super::frozen_model_ids(&catalog, &archived);
    assert_eq!(frozen.into_iter().collect::<Vec<_>>(), vec!["old-complete".to_owned()]);
}

#[test]
fn the_browser_proxy_takes_only_the_l2d_su_hosts() {
    use super::super::is_browser_url;
    assert!(is_browser_url("https://api.l2d.su/api/catalogs/azurlane/CN"));
    assert!(is_browser_url("https://static.l2d.online/azurlane/assets/a.webp"));
    assert!(is_browser_url("https://L2D.SU:443/azurlane/"));
    assert!(!is_browser_url("https://data.nagami.moe/live2d/EN/l2d_mapping.json"));
    assert!(!is_browser_url("https://example.com/l2d.su"));
}

#[tokio::test]
async fn every_l2d_su_request_goes_through_the_browser_proxy() {
    let harness = Harness::new().await;
    let browser = catalog_web().await;
    // Everything else answers only the nagami mapping.
    let direct = Web::start(|_, request| {
        if request == NAGAMI_MAPPING_URL {
            ok("{}", "application/json")
        } else {
            not_found()
        }
    })
    .await;
    let mut clients = direct.clients();
    clients.browser = Some(browser.client(super::super::browser_client_options("http://unused.invalid")));
    harness.api_crawler_with(clients, test_pacing()).update().await.expect("update");
    assert!(harness.model("azurlane:live2d:lafei:skin-101170").await.completed);
    assert_eq!(direct.urls(), vec![NAGAMI_MAPPING_URL.to_owned()]);
    assert!(
        browser
            .urls()
            .iter()
            .all(|seen| seen.starts_with("https://api.l2d.su/") || seen.starts_with(ROOT))
    );
}

fn rate_limited(seconds: &str) -> crate::testutil::Reply {
    crate::testutil::Reply::Respond {
        status: 429,
        headers: vec![("retry-after".to_owned(), seconds.to_owned())],
        body: br#"{"error":{"code":"rate_limited","message":"Too many attempts"}}"#.to_vec(),
    }
}

fn two_ships(locked_skin: i128) -> impl Fn(&str, &str) -> crate::testutil::Reply + Send + Sync + 'static {
    let locked = l2d_su_api_skin_url(L2D_SU_PRIMARY_REGION, locked_skin, "r1");
    move |_, request| {
        if request == l2d_su_api_index_url(L2D_SU_PRIMARY_REGION) || request == l2d_su_api_index_url(L2D_SU_ENGLISH_REGION) {
            ok(
                index_of("CN", &[index_ship(10118, 101_180, "西姆斯"), index_ship(10117, 101_170, "拉菲")]),
                "application/json",
            )
        } else if request == locked {
            rate_limited("30000")
        } else {
            catalog_reply(request)
        }
    }
}

#[tokio::test]
async fn a_locked_skin_is_put_off_until_its_lockout_ends_and_the_rest_go_on() {
    let harness = Harness::new().await;
    let locked = l2d_su_api_skin_url(L2D_SU_PRIMARY_REGION, 101_180, "r1");
    let web = Web::start(two_ships(101_180)).await;
    let sleeper = fav_net::retry::RecordingSleeper::new();
    // A lockout far past the run's budget does not stop it: only that skin is locked.
    harness
        .api_crawler_with(web.clients(), test_pacing())
        .with_sleeper(sleeper.sleeper())
        .update()
        .await
        .expect("the locked skin is put off");
    assert!(sleeper.delays().iter().all(|delay| *delay < 3600.0), "{:?}", sleeper.delays());
    assert_eq!(web.urls().iter().filter(|seen| **seen == locked).count(), 1);
    assert!(harness.model("azurlane:live2d:lafei:skin-101170").await.completed);
    let (until, asked): (f64, f64) = sqlx::query_as("SELECT locked_until, retry_after FROM azurlane_skin_lockouts WHERE skin_id = 101180")
        .fetch_one(harness.db.pool())
        .await
        .expect("lockout row");
    assert!((asked - 30000.0).abs() < 1e-9);
    #[allow(clippy::cast_precision_loss)]
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    assert!(until > now + 29000.0, "{until} vs {now}");
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM azurlane_ship_details WHERE ship_group_id = 10118")
        .fetch_one(harness.db.pool())
        .await
        .expect("count");
    assert_eq!(stored, 0);
    // The next run does not ask for it while the lockout lasts.
    harness
        .api_crawler_with(web.clients(), test_pacing())
        .update()
        .await
        .expect("second update");
    assert_eq!(web.urls().iter().filter(|seen| **seen == locked).count(), 1);
}

#[test]
fn a_lockout_is_the_longer_of_the_header_and_the_body() {
    use super::super::api_lockout_seconds;
    let now = chrono::Utc::now();
    let body = r#"{"error":{"code":"rate_limited","message":"Too many attempts","retryAfter":820}}"#;
    assert!((api_lockout_seconds("300", body, now) - 820.0).abs() < 1e-9);
    assert!((api_lockout_seconds("900", "{}", now) - 900.0).abs() < 1e-9);
    assert!((api_lockout_seconds("", "", now) - 300.0).abs() < 1e-9);
    assert!((api_lockout_seconds("86400", "", now) - 86400.0).abs() < 1e-9);
}

fn three_ships_all_limited(seconds: &'static str, times: usize) -> impl Fn(&str, &str) -> crate::testutil::Reply + Send + Sync + 'static {
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    move |_, request| {
        if request == l2d_su_api_index_url(L2D_SU_PRIMARY_REGION) || request == l2d_su_api_index_url(L2D_SU_ENGLISH_REGION) {
            ok(
                index_of(
                    "CN",
                    &[
                        index_ship(10118, 101_180, "西姆斯"),
                        index_ship(10119, 101_190, "哈曼"),
                        index_ship(10117, 101_170, "拉菲"),
                    ],
                ),
                "application/json",
            )
        } else if request.contains("/skins/") && counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < times {
            rate_limited(seconds)
        } else {
            catalog_reply(request)
        }
    }
}

#[tokio::test]
async fn three_locked_skins_in_a_row_are_a_lockout_of_the_whole_api_and_are_waited_out() {
    let harness = Harness::new().await;
    let web = Web::start(three_ships_all_limited("600", 3)).await;
    let sleeper = fav_net::retry::RecordingSleeper::new();
    // The first two skins are put off; the third makes three in a row, so the run waits the
    // lockout out and asks for that skin again.
    harness
        .api_crawler_with(web.clients(), test_pacing())
        .with_sleeper(sleeper.sleeper())
        .update()
        .await
        .expect("update");
    assert!(
        sleeper.delays().iter().any(|delay| (*delay - 630.0).abs() < 1e-9),
        "{:?}",
        sleeper.delays()
    );
    let third = l2d_su_api_skin_url(L2D_SU_PRIMARY_REGION, 101_170, "r1");
    assert_eq!(web.urls().iter().filter(|seen| **seen == third).count(), 2);
    assert!(harness.model("azurlane:live2d:lafei:skin-101170").await.completed);
    let whole: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM azurlane_skin_lockouts WHERE skin_id = 0")
        .fetch_one(harness.db.pool())
        .await
        .expect("count");
    assert_eq!(whole, 1);
}

#[tokio::test]
async fn a_recorded_lockout_of_the_whole_api_is_waited_out_before_asking() {
    let harness = Harness::new().await;
    let web = catalog_web().await;
    #[allow(clippy::cast_precision_loss)]
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    sqlx::query("INSERT INTO azurlane_skin_lockouts (skin_id, locked_until) VALUES (0, $1)")
        .bind(now + 7200.0)
        .execute(harness.db.pool())
        .await
        .expect("insert");
    let sleeper = fav_net::retry::RecordingSleeper::new();
    harness
        .api_crawler_with(web.clients(), test_pacing())
        .with_sleeper(sleeper.sleeper())
        .update()
        .await
        .expect("update");
    assert!(
        sleeper.delays().first().is_some_and(|delay| *delay > 7000.0),
        "{:?}",
        sleeper.delays()
    );
    assert!(harness.model("azurlane:live2d:lafei:skin-101170").await.completed);
}

#[tokio::test]
async fn a_lockout_past_the_budget_stops_the_sync_and_keeps_what_is_stored() {
    let harness = Harness::new().await;
    let web = Web::start(three_ships_all_limited("30000", usize::MAX)).await;
    let error = harness
        .api_crawler_with(web.clients(), test_pacing())
        .update()
        .await
        .expect_err("rate-limited");
    assert!(
        error.message().contains("kept rate-limiting the catalog API"),
        "{}",
        error.message()
    );
    assert!(error.message().contains("0 of 3 changed ships"), "{}", error.message());
    // The catalog is left alone: nothing was upserted.
    let models: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM azurlane_models")
        .fetch_one(harness.db.pool())
        .await
        .expect("count");
    assert_eq!(models, 0);
}

fn archived_entry(model_id: &str, kind: &str, primary_url: &str) -> serde_json::Value {
    let payload = json!({
        "id": model_id,
        "type": kind,
        "source": "l2d.su",
        "character": {"key": "lafei", "id": 10117, "name_zh": "拉菲"},
        "costume": {"key": "lafei", "id": 101_170, "name_zh": "拉菲"},
        "resources": {"primary_url": primary_url},
    });
    let entry = model_entry_from_dict(&fav_core::pyjson::loads(&payload.to_string()).expect("json")).expect("entry");
    let text = fav_core::pyjson::dumps(&entry.to_dict(), &fav_core::pyjson::DumpOptions::plain()).expect("dump");
    serde_json::from_str(&text).expect("json")
}

#[tokio::test]
async fn skins_archived_for_good_are_not_asked_for() {
    let harness = Harness::new().await;
    let old_live2d = "https://static.l2d.su/al/assets/0123456789abcdef/0123456789abcdef0123456789abcdef.model3.json";
    let old_painting = "https://static.l2d.su/al/assets/fedcba9876543210/fedcba9876543210fedcba9876543210.json";
    for (model_id, kind, url) in [
        ("azurlane:live2d:lafei:lafei", "live2d", old_live2d),
        ("azurlane:painting:lafei:lafei", "painting", old_painting),
    ] {
        harness
            .seed_model(&super::SeedModel {
                source: "l2d.su",
                costume_key: "lafei",
                costume_id: Some(101_170),
                completed: true,
                source_metadata: archived_entry(model_id, kind, url),
                ..super::SeedModel::new(model_id, kind, "lafei", url)
            })
            .await;
    }
    let web = catalog_web().await;
    harness
        .api_crawler_with(web.clients(), test_pacing())
        .update()
        .await
        .expect("update");
    assert!(!web.urls().contains(&skin_url()), "{:?}", web.urls());
    let live2d = harness.model("azurlane:live2d:lafei:lafei").await;
    assert!(live2d.active && live2d.completed, "{live2d:?}");
    assert_eq!(live2d.primary_url, old_live2d);
    let painting = harness.model("azurlane:painting:lafei:lafei").await;
    assert!(painting.active && painting.completed, "{painting:?}");
    assert_eq!(painting.primary_url, old_painting);
    // Nothing of the archive was fetched again.
    assert!(web.urls().iter().all(|seen| !seen.starts_with(ROOT)), "{:?}", web.urls());
}
