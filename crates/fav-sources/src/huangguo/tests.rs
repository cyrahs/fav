use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aes::Aes128;
use aes::cipher::{Array, BlockCipherEncrypt as _, KeyInit as _};
use fav_core::settings::{self, Defaults as _};
use fav_core::validate::PyPath;
use fav_net::retry::RecordingSleeper;
use fav_net::subprocess::{BoxFuture as SubprocessFuture, Completed, LineSink, Runner};
use fav_net::{ClientOptions, HttpClient};
use serde_json::{Value as Json, json};

use super::*;
use crate::testkit::RecordingNotifier;
use crate::testutil::{FakeWeb, Reply, Seen, database, test_roots};

const KEY: &[u8; 16] = b"f5d965df75336270";
const IV: &[u8; 16] = b"97b60394abc2fbe1";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00poster";
const PROTOCOL_JS: &str = r#";(function (window) {
  'use strict'
  window.CryptoImageProtocol = Object.freeze({"decryptEnabled": true, "decryptKey": "f5d965df75336270", "decryptIV": "97b60394abc2fbe1"})
})(window)"#;

/// AES-128-CBC with PKCS#7, the way the site's CDN stores covers.
fn encrypt(plain: &[u8]) -> Vec<u8> {
    let cipher = Aes128::new(&Array::from(*KEY));
    let pad = 16 - plain.len() % 16;
    let mut data = plain.to_vec();
    data.extend(std::iter::repeat_n(u8::try_from(pad).expect("pad"), pad));
    let mut previous = *IV;
    for block in data.chunks_exact_mut(16) {
        let mut current = [0_u8; 16];
        for (out, (plain, chain)) in current.iter_mut().zip(block.iter().zip(previous)) {
            *out = plain ^ chain;
        }
        let mut array = Array::from(current);
        cipher.encrypt_block(&mut array);
        block.copy_from_slice(&array);
        previous.copy_from_slice(&array);
    }
    data
}

fn ok(data: &Json) -> Json {
    json!({"data": data, "status": 1, "msg": "", "req_time": 1_795_600_000})
}

/// When the runs happen: 2026-11-26 00:00 in Beijing.
fn now() -> DateTime<Utc> {
    site_time("2026-11-26 00:00:00").expect("time")
}

fn listed(id: i64, title: &str, tags: &[&str], episodes: i64) -> Json {
    listed_at(id, title, tags, episodes, "2026-11-25 14:59:54")
}

fn listed_at(id: i64, title: &str, tags: &[&str], episodes: i64, created_at: &str) -> Json {
    json!({"id": id, "title": title, "tags": tags, "episode_count": episodes, "duration": "300", "is_original": 0, "created_at": created_at})
}

fn series_json(id: i64, title: &str, tags: &[&str], episodes: &[(i64, i64)]) -> Json {
    json!({
        "id": id,
        "title": title,
        "description": "她 & 他 <夜色>\n",
        "cover": format!("https://pic.example.cn/upload/{id}.jpg?auth_key=1"),
        "created_at": "2026-11-25 14:59:54",
        "author": {"id": 1, "name": "黄果官方"},
        "tags": tags,
        "score": 9.5,
        "is_finished": false,
        "duration": "484",
        "episodes": episodes.iter().map(|(ep, status)| json!({"ep_num": ep, "status": status, "duration": 480, "title": format!("第{ep}集")})).collect::<Vec<_>>(),
    })
}

/// The site as the tests script it: a category listing, the rankings and the series behind
/// them.
#[derive(Default)]
struct Site {
    listing: Mutex<Vec<Json>>,
    rankings: Mutex<HashMap<String, Vec<Json>>>,
    series: Mutex<HashMap<i64, Json>>,
    refuse_playback: bool,
    /// The CDN answers every cover with no bytes, as it does for a series whose cover is not
    /// generated yet.
    empty_covers: std::sync::atomic::AtomicBool,
}

fn answer(site: &Site, seen: &Seen) -> Reply {
    let path = seen.path();
    if let Some(kind) = path.strip_prefix("/api/ranks/") {
        return site.rankings.lock().expect("rankings").get(kind).map_or_else(
            || Reply::json(200, &json!({"data": [], "status": 0, "msg": "榜单不存在"})),
            |items| Reply::json(200, &ok(&json!({"items": items, "type": kind}))),
        );
    }
    if path == "/api/site/categories/video" {
        return Reply::json(
            200,
            &ok(&json!({"items": [{"id": 24, "name": "短剧", "route": "ai-duanju"}, {"id": 25, "name": "漫剧", "route": "ai-manju"}]})),
        );
    }
    if path == "/api/videos/category/ai-duanju" {
        return Reply::json(
            200,
            &ok(&json!({"items": *site.listing.lock().expect("listing"), "pagination": {"page": 1, "pages": 1, "size": 50, "total": 0}})),
        );
    }
    if path == IMAGE_PROTOCOL_PATH {
        return Reply::bytes(200, PROTOCOL_JS);
    }
    if path.starts_with("/upload/") {
        if site.empty_covers.load(std::sync::atomic::Ordering::Relaxed) {
            return Reply::bytes(200, Vec::new());
        }
        return Reply::bytes(200, encrypt(JPEG));
    }
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match parts.as_slice() {
        ["api", "videos", id] => site
            .series
            .lock()
            .expect("series")
            .get(&id.parse::<i64>().expect("id"))
            .map_or_else(
                || Reply::json(200, &json!({"data": [], "status": 0, "msg": "内容已下线"})),
                |series| Reply::json(200, &ok(series)),
            ),
        ["api", "videos", id, "episodes", ep, "playback"] if seen.method == "POST" => {
            if site.refuse_playback {
                return Reply::json(200, &json!({"data": [], "status": 0, "msg": "视频不存在或不可播放"}));
            }
            Reply::json(
                200,
                &ok(&json!({"mode": 1, "id": id, "ep": ep, "streams": {
                    "main": format!("https://hls.example.cn/videos5/{id}/{ep}.m3u8?auth_key=1"),
                    "hevc": "",
                }})),
            )
        }
        _ => Reply::status(404),
    }
}

#[derive(Debug, Default)]
struct FakeRunner {
    /// The `yt-dlp` downloads.
    calls: Mutex<Vec<Vec<String>>>,
    /// The `ffmpeg` thumbnails.
    thumbnails: Mutex<Vec<Vec<String>>>,
    fail: bool,
    fail_thumbnails: bool,
}

impl FakeRunner {
    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().expect("calls").clone()
    }

    fn thumbnails(&self) -> Vec<Vec<String>> {
        self.thumbnails.lock().expect("thumbnails").clone()
    }
}

impl Runner for FakeRunner {
    fn run(&self, argv: Vec<String>) -> SubprocessFuture<'_, std::io::Result<Completed>> {
        Box::pin(async move {
            if argv[0] == "ffmpeg" {
                self.thumbnails.lock().expect("thumbnails").push(argv.clone());
                if self.fail_thumbnails {
                    return Ok(Completed {
                        returncode: 1,
                        stdout: String::new(),
                        stderr: "Invalid data found when processing input\n".to_owned(),
                    });
                }
                std::fs::write(argv.last().expect("output"), JPEG)?;
                return Ok(Completed::default());
            }
            self.calls.lock().expect("calls").push(argv.clone());
            if self.fail {
                return Ok(Completed {
                    returncode: 1,
                    stdout: String::new(),
                    stderr: "ERROR: HTTP Error 403: Forbidden\n".to_owned(),
                });
            }
            let template = &argv[argv.iter().position(|arg| arg == "-o").expect("-o") + 1];
            std::fs::write(template.replace("%(ext)s", "mp4"), b"video")?;
            Ok(Completed::default())
        })
    }

    fn run_lines<'a>(&'a self, argv: Vec<String>, _sink: LineSink<'a>) -> SubprocessFuture<'a, std::io::Result<i32>> {
        panic!("Huangguo never streams yt-dlp's lines: {argv:?}")
    }
}

struct Harness {
    site: Arc<Site>,
    web: FakeWeb,
    db: fav_db::testdb::TestDatabase,
    root: tempfile::TempDir,
    cache: tempfile::TempDir,
    notifier: Arc<RecordingNotifier>,
    sleeper: RecordingSleeper,
}

fn config(root: &Path) -> settings::Huangguo {
    let mut cfg = settings::Huangguo::defaults();
    cfg.path = PyPath::new(&root.to_string_lossy());
    cfg.categories = vec!["ai-duanju".to_owned()];
    cfg
}

/// A ranking entry, the way `/api/ranks/<type>` writes one.
fn entry(id: i64, title: &str, tags: &[&str], episodes: i64) -> Json {
    json!({"video_id": id, "title": title, "tags": tags, "episode_count": episodes, "cate_name": "短剧", "rank": 1})
}

impl Harness {
    async fn start(site: Site) -> Self {
        let site = Arc::new(site);
        let shared = Arc::clone(&site);
        let web = FakeWeb::start(move |seen| answer(&shared, seen)).await;
        Self {
            site,
            web,
            db: database().await,
            root: tempfile::tempdir().expect("root"),
            cache: tempfile::tempdir().expect("cache"),
            notifier: Arc::new(RecordingNotifier::default()),
            sleeper: RecordingSleeper::new(),
        }
    }

    fn client(&self) -> HttpClient {
        HttpClient::new(&ClientOptions {
            proxy: Some(self.web.proxy.clone()),
            roots: test_roots(),
            ..client_options("")
        })
        .expect("client")
    }

    fn run(&self, cfg: settings::Huangguo, runner: &Arc<FakeRunner>) -> Run {
        Run::new(
            cfg,
            self.client(),
            self.client(),
            self.db.db().clone(),
            Arc::clone(&self.notifier) as SharedNotifier,
            Arc::clone(runner) as Arc<dyn Runner>,
            self.sleeper.sleeper(),
            self.cache.path().to_path_buf(),
            now(),
        )
    }

    fn config(&self) -> settings::Huangguo {
        config(self.root.path())
    }

    async fn tiers(&self) -> Vec<(i64, i32, String)> {
        sqlx::query_as("SELECT video_id, ep_num, tier FROM huangguo ORDER BY video_id, ep_num")
            .fetch_all(self.db.db().pool())
            .await
            .expect("tiers")
    }

    fn paths(&self) -> Vec<String> {
        self.web.seen().iter().map(|seen| seen.path().to_owned()).collect()
    }

    async fn episodes(&self) -> Vec<(i64, i32, String)> {
        sqlx::query_as("SELECT video_id, ep_num, local_path FROM huangguo ORDER BY video_id, ep_num")
            .fetch_all(self.db.db().pool())
            .await
            .expect("episodes")
    }

    /// `(video_id, ep_num, content_type, bytes)` of every stored image.
    async fn images(&self) -> Vec<(i64, i32, String, Vec<u8>)> {
        sqlx::query_as("SELECT video_id, ep_num, content_type, data FROM huangguo_images ORDER BY video_id, ep_num")
            .fetch_all(self.db.db().pool())
            .await
            .expect("images")
    }

    async fn details(&self, id: i64) -> (String, Option<f64>, String, bool, bool) {
        sqlx::query_as("SELECT plot, score, premiered, finished, details_saved FROM huangguo_series WHERE video_id = $1")
            .bind(id)
            .fetch_one(self.db.db().pool())
            .await
            .expect("details")
    }

    async fn series_tier(&self, id: i64) -> String {
        sqlx::query_scalar("SELECT tier FROM huangguo_series WHERE video_id = $1")
            .bind(id)
            .fetch_one(self.db.db().pool())
            .await
            .expect("series tier")
    }

    async fn series_row(&self, id: i64) -> (String, i32, bool, String) {
        sqlx::query_as("SELECT dir_name, episode_count, details_saved, last_error FROM huangguo_series WHERE video_id = $1")
            .bind(id)
            .fetch_one(self.db.db().pool())
            .await
            .expect("series row")
    }
}

fn two_series_site() -> Site {
    Site {
        listing: Mutex::new(vec![
            listed(101, "巨乳妈妈", &["都市"], 2),
            listed(102, "兄弟情深", &["男同", "都市"], 3),
            listed(103, "长生录: 第一季", &["古风"], 2),
            // Went up long before the backfill window and never followed: not downloaded.
            listed_at(104, "老剧", &["都市"], 9, "2026-08-07 19:16:47"),
        ]),
        series: Mutex::new(HashMap::from([
            (101, series_json(101, "巨乳妈妈", &["都市", "乱伦"], &[(1, 1), (2, 1)])),
            (102, series_json(102, "兄弟情深", &["男同", "都市"], &[(1, 1)])),
            (103, series_json(103, "长生录: 第一季", &["古风"], &[(1, 1), (2, 2)])),
            (104, series_json(104, "老剧", &["都市"], &[(1, 1)])),
            (105, series_json(105, "热播老剧", &["都市"], &[(1, 1)])),
            (106, series_json(106, "收藏的男同剧", &["男同"], &[(1, 1)])),
        ])),
        ..Site::default()
    }
}

// ---------- parsers ----------

#[test]
fn a_listing_page_reads_its_series_and_page_count() {
    let data = json!({
        "items": [
            {"id": 12, "title": " 神瞳觉醒 第一季 ", "tags": ["超能力", ""], "episode_count": 21},
            {"id": "13", "title": "数字也行", "tags": [], "episode_count": "4"},
            {"title": "没有 id"},
        ],
        "pagination": {"page": 1, "pages": 89, "size": 20, "total": 1772},
    });
    let (items, pages) = parse_listing(&data);
    assert_eq!(pages, 89);
    assert_eq!(
        items,
        vec![
            Listed {
                id: 12,
                title: "神瞳觉醒 第一季".to_owned(),
                tags: vec!["超能力".to_owned()],
                episode_count: 21,
                created_at: None,
                category: None,
            },
            Listed {
                id: 13,
                title: "数字也行".to_owned(),
                tags: Vec::new(),
                episode_count: 4,
                created_at: None,
                category: None,
            },
        ]
    );
}

#[test]
fn a_series_reads_its_episodes_in_order() {
    let mut data = series_json(15941, "被同学强奸的巨乳妈妈第二季", &["都市"], &[(2, 1), (1, 1), (3, 0)]);
    data["score"] = json!(9);
    let series = parse_series(&data).expect("series");
    assert_eq!(series.id, 15941);
    assert_eq!(series.author, "黄果官方");
    assert_eq!(series.score, Some(9.0));
    assert_eq!(series.description, "她 & 他 <夜色>");
    assert_eq!(
        series
            .episodes
            .iter()
            .map(|episode| (episode.ep_num, episode.available))
            .collect::<Vec<_>>(),
        vec![(1, true), (2, true), (3, false)]
    );
    assert!(parse_series(&json!({"id": 1, "title": ""})).is_err());
    assert!(parse_series(&json!({"title": "x"})).is_err());
}

#[test]
fn the_stream_is_the_main_one_else_hevc() {
    assert_eq!(
        parse_stream_url(&json!({"streams": {"main": "https://a/x.m3u8", "hevc": "https://a/h.m3u8"}})).as_deref(),
        Some("https://a/x.m3u8")
    );
    assert_eq!(
        parse_stream_url(&json!({"streams": {"main": "", "hevc": "https://a/h.m3u8"}})).as_deref(),
        Some("https://a/h.m3u8")
    );
    assert_eq!(parse_stream_url(&json!({"streams": {"main": ""}})), None);
}

#[test]
fn the_image_protocol_names_the_cover_key() {
    assert_eq!(
        parse_image_protocol(PROTOCOL_JS).expect("key"),
        ImageKey::Aes { key: *KEY, iv: *IV }
    );
    assert_eq!(
        parse_image_protocol(r#"Object.freeze({"decryptEnabled": false})"#).expect("plain"),
        ImageKey::Plain
    );
    assert!(parse_image_protocol(r#"{"decryptEnabled": true, "decryptKey": "short", "decryptIV": "97b60394abc2fbe1"}"#).is_err());
    assert!(parse_image_protocol("nothing here").is_err());
}

#[test]
fn covers_are_decrypted_and_plain_images_kept() {
    let key = ImageKey::Aes { key: *KEY, iv: *IV };
    assert_eq!(decode_cover(&encrypt(JPEG), &key), Ok((JPEG.to_vec(), "jpg")));
    assert_eq!(decode_cover(JPEG, &ImageKey::Plain), Ok((JPEG.to_vec(), "jpg")));
    assert!(decode_cover(&encrypt(b"not an image"), &key).is_err());
    assert!(decode_cover(b"0123456789", &key).is_err());
    assert!(decode_cover(&encrypt(JPEG), &ImageKey::Plain).is_err());
}

#[test]
fn names_follow_emby() {
    assert_eq!(dir_name_for("长生录: 第一季", 1), "长生录_ 第一季");
    assert_eq!(dir_name_for(" ... ", 7), "id-7");
    assert_eq!(category_dir_name(""), "未分类");
    assert_eq!(episode_file_name("长生录", 3, "mp4"), "长生录 S01E03.mp4");
    assert_eq!(episode_file_name("长生录", 120, "mp4"), "长生录 S01E120.mp4");
    assert_eq!(
        excluded_tag(&["都市".to_owned(), "男同".to_owned()], &["男同".to_owned()]),
        Some("男同")
    );
    assert_eq!(excluded_tag(&["都市".to_owned()], &["男同".to_owned()]), None);
}

#[test]
fn yt_dlp_goes_through_the_media_proxy_only_when_set() {
    let command = build_download_command(
        "https://a/x.m3u8",
        "/tmp/1-1.%(ext)s",
        "https://huangguoai.com/",
        "http://us.proxy.svc",
    );
    assert_eq!(&command[..3], ["yt-dlp", "-o", "/tmp/1-1.%(ext)s"]);
    assert!(command.windows(2).any(|pair| pair == ["--proxy", "http://us.proxy.svc"]));
    assert!(command.windows(2).any(|pair| pair == ["--referer", "https://huangguoai.com/"]));
    assert_eq!(command.last().map(String::as_str), Some("https://a/x.m3u8"));
    let direct = build_download_command("https://a/x.m3u8", "/tmp/1-1.%(ext)s", "https://huangguoai.com/", "");
    assert!(!direct.iter().any(|arg| arg == "--proxy"));
}

#[test]
fn the_settings_default_to_the_two_live_categories_without_gay_series() {
    let cfg = settings::Huangguo::defaults();
    assert_eq!(cfg.categories, ["ai-duanju", "ai-manju"]);
    assert_eq!(cfg.excluded_tags, ["男同"]);
    assert!(!cfg.proxy_media, "videos go direct by default");
    assert_eq!(cfg.max_episodes_per_run, 100);
    assert_eq!(cfg.thumbnails_per_run, 60);
    assert_eq!(cfg.backfill_days, 3);
    assert!(cfg.validate_runnable().is_empty());
    let mut empty = cfg.clone();
    empty.categories.clear();
    assert_eq!(empty.validate_runnable(), ["categories"]);
}

// ---------- runs ----------

#[tokio::test(flavor = "multi_thread")]
async fn a_run_saves_every_available_episode_for_emby_and_skips_excluded_tags() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner::default());
    let mut cfg = harness.config();
    cfg.proxy = "http://us.proxy.svc.cluster.local".to_owned();
    harness.run(cfg.clone(), &runner).update().await.expect("run");

    // Only the episodes go to the upload folder; the poster goes to the database.
    let show = harness.root.path().join("短剧").join("巨乳妈妈");
    assert_eq!(std::fs::read(show.join("巨乳妈妈 S01E01.mp4")).expect("E01"), b"video");
    assert!(show.join("巨乳妈妈 S01E02.mp4").is_file());
    assert!(!show.join("poster.jpg").exists() && !show.join("tvshow.nfo").exists());
    assert!(
        harness
            .images()
            .await
            .iter()
            .any(|(id, ep, _, data)| (*id, *ep) == (101, 0) && data == JPEG)
    );
    let other = harness.root.path().join("短剧").join("长生录_ 第一季");
    assert!(other.join("长生录_ 第一季 S01E01.mp4").is_file());
    assert!(!other.join("长生录_ 第一季 S01E02.mp4").exists(), "episode 2 is not playable");
    assert!(!harness.root.path().join("短剧").join("兄弟情深").exists());
    assert!(
        !harness.paths().iter().any(|path| path == "/api/videos/102"),
        "{:?}",
        harness.paths()
    );
    assert!(
        !harness.paths().iter().any(|path| path == "/api/videos/104"),
        "the back catalogue is never read"
    );
    assert!(!harness.root.path().join("短剧").join("老剧").exists());

    let episodes = harness.episodes().await;
    assert_eq!(
        episodes.iter().map(|(id, ep, _)| (*id, *ep)).collect::<Vec<_>>(),
        vec![(101, 1), (101, 2), (103, 1)]
    );
    assert!(episodes[0].2.ends_with("短剧/巨乳妈妈/巨乳妈妈 S01E01.mp4"));
    assert_eq!(harness.series_row(101).await, ("巨乳妈妈".to_owned(), 2, true, String::new()));
    assert_eq!(
        harness.series_row(103).await.1,
        2,
        "an unplayable episode does not keep the series open"
    );

    let calls = runner.calls();
    assert_eq!(calls.len(), 3);
    assert!(
        !calls[0].iter().any(|arg| arg == "--proxy"),
        "the video goes direct unless proxy_media: {:?}",
        calls[0]
    );
    assert_eq!(
        calls[0].last().map(String::as_str),
        Some("https://hls.example.cn/videos5/101/1.m3u8?auth_key=1")
    );

    let sent = harness.notifier.sent();
    assert_eq!(
        sent.iter()
            .map(|sent| (sent.title.as_str(), sent.body.as_str()))
            .collect::<Vec<_>>(),
        vec![("巨乳妈妈", "短剧 | E01–E02 (2)"), ("长生录: 第一季", "短剧 | E01")]
    );
    assert_eq!(sent[0].link_url, "https://huangguoai.com/video/101/");
    assert_eq!(sent[0].header, "Huangguo");
    assert!(harness.sleeper.delays().iter().all(|delay| (*delay - 1.0).abs() < f64::EPSILON));

    // Nothing changed on the site: the next run only lists.
    let seen_before = harness.web.seen().len();
    harness.run(cfg, &runner).update().await.expect("second run");
    let later: Vec<String> = harness.web.seen()[seen_before..]
        .iter()
        .map(|seen| seen.path().to_owned())
        .collect();
    // Not signed in, so no favourites; the rankings this site has none of.
    assert_eq!(
        later,
        [
            "/api/ranks/hot",
            "/api/ranks/recommend",
            "/api/ranks/potential",
            "/api/site/categories/video",
            "/api/videos/category/ai-duanju"
        ]
    );
    assert_eq!(runner.calls().len(), 3);
    assert!(harness.web.seen().iter().all(|seen| seen.header("cookie").is_none()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_episode_budget_carries_the_rest_over_to_the_next_run() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner::default());
    let mut cfg = config(harness.root.path());
    cfg.max_episodes_per_run = 1;
    harness.run(cfg.clone(), &runner).update().await.expect("first run");
    assert_eq!(harness.episodes().await.len(), 1);
    assert_eq!(harness.series_row(101).await.1, 0, "the series is not complete yet");

    harness.run(cfg.clone(), &runner).update().await.expect("second run");
    harness.run(cfg, &runner).update().await.expect("third run");
    assert_eq!(
        harness.episodes().await.iter().map(|(id, ep, _)| (*id, *ep)).collect::<Vec<_>>(),
        vec![(101, 1), (101, 2), (103, 1)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_saves_nothing_fails_and_remembers_why() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner {
        fail: true,
        ..FakeRunner::default()
    });
    let mut cfg = config(harness.root.path());
    cfg.proxy_media = false;
    cfg.proxy = "http://us.proxy.svc.cluster.local".to_owned();
    let error = harness.run(cfg, &runner).update().await.expect_err("fails");
    assert_eq!(error.class_name(), "DownloadError");
    assert!(error.message().contains("HTTP Error 403"), "{}", error.message());
    // Three attempts per episode, a fresh stream each time, no proxy for media.
    assert_eq!(runner.calls().len(), 9);
    assert!(runner.calls().iter().all(|call| !call.iter().any(|arg| arg == "--proxy")));
    let (_, count, _, last_error) = harness.series_row(101).await;
    assert_eq!(count, 0);
    assert!(last_error.contains("HTTP Error 403"), "{last_error}");
    assert!(harness.notifier.sent().is_empty());
    assert!(harness.episodes().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_playback_fails_the_run_when_nothing_is_saved() {
    let mut site = two_series_site();
    site.refuse_playback = true;
    let harness = Harness::start(site).await;
    let runner = Arc::new(FakeRunner::default());
    let error = harness
        .run(config(harness.root.path()), &runner)
        .update()
        .await
        .expect_err("nothing saved");
    assert!(error.message().contains("视频不存在或不可播放"), "{}", error.message());
    assert!(runner.calls().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_series_with_one_title_get_two_directories() {
    let site = Site {
        listing: Mutex::new(vec![listed(201, "同名", &[], 1), listed(202, "同名", &[], 1)]),
        series: Mutex::new(HashMap::from([
            (201, series_json(201, "同名", &[], &[(1, 1)])),
            (202, series_json(202, "同名", &[], &[(1, 1)])),
        ])),
        ..Site::default()
    };
    let harness = Harness::start(site).await;
    let runner = Arc::new(FakeRunner::default());
    harness.run(config(harness.root.path()), &runner).update().await.expect("run");
    let category = harness.root.path().join("短剧");
    assert!(category.join("同名").join("同名 S01E01.mp4").is_file());
    assert!(category.join("同名 [202]").join("同名 [202] S01E01.mp4").is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_followed_series_keeps_its_new_episodes_after_it_leaves_the_window() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner::default());
    let cfg = config(harness.root.path());
    harness.run(cfg.clone(), &runner).update().await.expect("first run");

    // A month later 巨乳妈妈 is long out of the window, but gets a third episode.
    {
        let mut listing = harness.site.listing.lock().expect("listing");
        listing[0] = listed(101, "巨乳妈妈", &["都市"], 3);
        let mut series = harness.site.series.lock().expect("series");
        series.insert(101, series_json(101, "巨乳妈妈", &["都市", "乱伦"], &[(1, 1), (2, 1), (3, 1)]));
    }
    let mut later = harness.run(cfg, &runner);
    later.now = now() + TimeDelta::days(30);
    later.update().await.expect("later run");
    assert!(
        harness
            .root
            .path()
            .join("短剧")
            .join("巨乳妈妈")
            .join("巨乳妈妈 S01E03.mp4")
            .is_file()
    );
    assert_eq!(
        harness.episodes().await.iter().map(|(id, ep, _)| (*id, *ep)).collect::<Vec<_>>(),
        vec![(101, 1), (101, 2), (101, 3), (103, 1)]
    );
}

#[test]
fn site_times_are_beijing_time() {
    assert_eq!(
        site_time("2026-11-25 14:59:54").map(|time| time.to_rfc3339()).as_deref(),
        Some("2026-11-25T06:59:54+00:00")
    );
    assert_eq!(site_time("yesterday"), None);
}

// ---------- favourites, rankings and the cache limits ----------

#[tokio::test(flavor = "multi_thread")]
async fn rankings_then_new_series_and_no_request_carries_a_login() {
    let site = two_series_site();
    // Went up months ago: only a ranking brings it in.
    site.rankings.lock().expect("rankings").insert(
        "hot".to_owned(),
        vec![entry(105, "热播老剧", &["都市"], 1), entry(102, "兄弟情深", &["男同"], 3)],
    );
    let harness = Harness::start(site).await;
    let runner = Arc::new(FakeRunner::default());
    harness.run(harness.config(), &runner).update().await.expect("run");

    let streams: Vec<String> = runner.calls().iter().filter_map(|call| call.last().cloned()).collect();
    assert_eq!(
        streams
            .iter()
            .map(|url| url.split('/').nth(4).unwrap_or_default())
            .collect::<Vec<_>>(),
        ["105", "101", "101", "103"],
        "the hot ranking first, then new series"
    );
    assert_eq!(
        harness.tiers().await,
        vec![
            (101, 1, "new".to_owned()),
            (101, 2, "new".to_owned()),
            (103, 1, "new".to_owned()),
            (105, 1, "ranking".to_owned()),
        ]
    );
    assert!(
        !harness.paths().iter().any(|path| path == "/api/videos/102"),
        "excluded in a ranking"
    );
    assert!(
        harness
            .web
            .seen()
            .iter()
            .all(|seen| seen.header("cookie").is_none() && seen.header("authorization").is_none()),
        "every request is a guest's"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_cache_holds_the_downloads_back_until_the_upload_takes_files_away() {
    let harness = Harness::start(two_series_site()).await;
    // 2 GiB of earlier downloads still wait for the upload, over a 1 GiB limit.
    let waiting = harness.root.path().join("waiting.mp4");
    std::fs::write(&waiting, b"x").expect("file");
    sqlx::query("INSERT INTO huangguo (video_id, ep_num, local_path, tier, size) VALUES (900, 1, $1, 'new', $2)")
        .bind(waiting.to_string_lossy().into_owned())
        .bind(2_i64 << 30)
        .execute(harness.db.db().pool())
        .await
        .expect("seed");
    let runner = Arc::new(FakeRunner::default());
    let mut cfg = harness.config();
    cfg.cache_limit_gb = 1;
    harness.run(cfg.clone(), &runner).update().await.expect("run");
    assert_eq!(
        harness
            .tiers()
            .await
            .iter()
            .filter(|(id, _, _)| *id != 900)
            .cloned()
            .collect::<Vec<_>>(),
        vec![],
        "everything waits for the upload"
    );

    // The upload took the file away: it stops counting, and the rest comes down.
    std::fs::remove_file(&waiting).expect("uploaded");
    harness.run(cfg, &runner).update().await.expect("next run");
    assert_eq!(harness.tiers().await.len(), 4);
    let on_disk: bool = sqlx::query_scalar("SELECT on_disk FROM huangguo WHERE video_id = 900")
        .fetch_one(harness.db.db().pool())
        .await
        .expect("row");
    assert!(!on_disk);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_series_moves_up_to_ranking_and_never_back() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner::default());
    harness.run(harness.config(), &runner).update().await.expect("first run");
    {
        harness
            .site
            .rankings
            .lock()
            .expect("rankings")
            .insert("hot".to_owned(), vec![entry(101, "巨乳妈妈", &["都市"], 3)]);
        harness
            .site
            .series
            .lock()
            .expect("series")
            .insert(101, series_json(101, "巨乳妈妈", &["都市", "乱伦"], &[(1, 1), (2, 1), (3, 1)]));
    }
    harness.run(harness.config(), &runner).update().await.expect("second run");
    harness.site.rankings.lock().expect("rankings").clear();
    harness.run(harness.config(), &runner).update().await.expect("third run");
    let tier: String = sqlx::query_scalar("SELECT tier FROM huangguo_series WHERE video_id = 101")
        .fetch_one(harness.db.db().pool())
        .await
        .expect("tier");
    assert_eq!(tier, "ranking");
    assert!(harness.tiers().await.contains(&(101, 3, "ranking".to_owned())));
}

#[test]
fn rankings_read_their_entries() {
    let ranking = parse_ranking(&json!({"items": [
        {"video_id": 117, "title": "高三爱情故事", "tags": ["校园"], "episode_count": 48, "cate_name": "短剧", "rank": 1},
        {"title": "no id"},
    ], "type": "hot"}));
    assert_eq!(ranking.len(), 1);
    assert_eq!(
        (ranking[0].id, ranking[0].episode_count, ranking[0].category.as_deref()),
        (117, 48, Some("短剧"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_in_house_series_goes_into_the_folder_of_its_type() {
    let site = two_series_site();
    let mut original = series_json(117, "高三爱情故事", &["校园"], &[(1, 1)]);
    original["breadcrumb"] = json!([{"name": "黄果原创", "url": "/original/"}]);
    original["tracking"] = json!({"drama_type_id": "25", "drama_type_name": "AI成人漫剧"});
    site.series.lock().expect("series").insert(117, original);
    site.rankings
        .lock()
        .expect("rankings")
        .insert("hot".to_owned(), vec![entry(117, "高三爱情故事", &["校园"], 1)]);
    let harness = Harness::start(site).await;
    let runner = Arc::new(FakeRunner::default());
    harness.run(harness.config(), &runner).update().await.expect("run");
    let folder = harness.root.path().join("漫剧").join("高三爱情故事");
    assert!(
        folder.join("高三爱情故事 S01E01.mp4").is_file(),
        "the type id wins over the ranking's 短剧 and the breadcrumb"
    );
    assert_eq!(harness.series_row(117).await.0, "高三爱情故事");
    assert!(!harness.root.path().join("黄果原创").exists());
}

#[test]
fn media_goes_direct_unless_asked_to_use_the_proxy() {
    let mut cfg = settings::Huangguo::defaults();
    cfg.proxy = "http://us.proxy.svc.cluster.local".to_owned();
    assert_eq!(media_proxy(&cfg), "", "direct by default");
    cfg.proxy_media = true;
    assert_eq!(media_proxy(&cfg), "http://us.proxy.svc.cluster.local");
}

#[tokio::test(flavor = "multi_thread")]
async fn series_saved_before_posters_were_kept_get_them_later() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner::default());
    harness.run(harness.config(), &runner).update().await.expect("first run");
    let downloads = runner.calls().len();
    // As a series saved before details and posters were kept looks.
    sqlx::query("UPDATE huangguo_series SET details_saved = FALSE, plot = ''")
        .execute(harness.db.db().pool())
        .await
        .expect("forget");
    sqlx::query("DELETE FROM huangguo_images WHERE ep_num = 0")
        .execute(harness.db.db().pool())
        .await
        .expect("forget posters");

    // The site has not changed, but the series still owe their details: read once more.
    harness.run(harness.config(), &runner).update().await.expect("second run");
    assert_eq!(runner.calls().len(), downloads, "nothing is downloaded again");
    assert!(harness.details(101).await.4, "marked saved");
    assert_eq!(harness.details(101).await.0, "她 & 他 <夜色>");
    assert!(harness.images().await.iter().any(|(id, ep, _, _)| (*id, *ep) == (101, 0)));

    // Then they are unchanged again: only the lists are read.
    let seen_before = harness.web.seen().len();
    harness.run(harness.config(), &runner).update().await.expect("third run");
    assert!(
        !harness.web.seen()[seen_before..]
            .iter()
            .any(|seen| seen.path().starts_with("/api/videos/10")),
        "no series is read again"
    );
}

async fn poster_misses(harness: &Harness, id: i64) -> i32 {
    sqlx::query_scalar("SELECT poster_misses FROM huangguo_series WHERE video_id = $1")
        .bind(id)
        .fetch_one(harness.db.db().pool())
        .await
        .expect("poster misses")
}

fn reads_series(harness: &Harness, from: usize, id: i64) -> bool {
    harness.web.seen()[from..]
        .iter()
        .any(|seen| seen.path() == format!("/api/videos/{id}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cover_the_site_has_not_made_yet_is_tried_again_next_run() {
    let site = two_series_site();
    site.empty_covers.store(true, std::sync::atomic::Ordering::Relaxed);
    let harness = Harness::start(site).await;
    let runner = Arc::new(FakeRunner::default());
    harness.run(harness.config(), &runner).update().await.expect("first run");
    assert!(harness.images().await.iter().all(|(_, ep, _, _)| *ep != 0), "no poster");
    assert!(!harness.details(101).await.4, "still owes its poster");
    assert_eq!(poster_misses(&harness, 101).await, 1);
    let downloads = runner.calls().len();

    // The site still has no cover: the series is read again and the miss counted.
    let seen = harness.web.seen().len();
    harness.run(harness.config(), &runner).update().await.expect("second run");
    assert!(reads_series(&harness, seen, 101));
    assert_eq!(poster_misses(&harness, 101).await, 2);

    // The cover shows up: the poster is saved and the series is left alone after that.
    harness.site.empty_covers.store(false, std::sync::atomic::Ordering::Relaxed);
    harness.run(harness.config(), &runner).update().await.expect("third run");
    assert!(harness.images().await.iter().any(|(id, ep, _, _)| (*id, *ep) == (101, 0)));
    assert!(harness.details(101).await.4);
    assert_eq!(poster_misses(&harness, 101).await, 0);
    let seen = harness.web.seen().len();
    harness.run(harness.config(), &runner).update().await.expect("fourth run");
    assert!(!reads_series(&harness, seen, 101), "unchanged again");
    assert_eq!(runner.calls().len(), downloads, "nothing is downloaded again");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_poster_missing_for_twelve_runs_waits_for_the_next_episode() {
    let site = two_series_site();
    site.empty_covers.store(true, std::sync::atomic::Ordering::Relaxed);
    let harness = Harness::start(site).await;
    let runner = Arc::new(FakeRunner::default());
    harness.run(harness.config(), &runner).update().await.expect("first run");
    sqlx::query("UPDATE huangguo_series SET poster_misses = 11")
        .execute(harness.db.db().pool())
        .await
        .expect("eleven misses");

    // The twelfth miss: given up on, so the next run leaves the series alone.
    harness.run(harness.config(), &runner).update().await.expect("twelfth miss");
    assert!(harness.details(101).await.4, "no longer owed");
    assert_eq!(poster_misses(&harness, 101).await, i32::try_from(POSTER_TRIES).expect("tries"));
    let seen = harness.web.seen().len();
    harness.run(harness.config(), &runner).update().await.expect("quiet run");
    assert!(!reads_series(&harness, seen, 101));

    // A new episode brings it back, and with the cover there by then, its poster.
    harness.site.empty_covers.store(false, std::sync::atomic::Ordering::Relaxed);
    {
        let mut listing = harness.site.listing.lock().expect("listing");
        listing[0] = listed(101, "巨乳妈妈", &["都市"], 3);
        let mut series = harness.site.series.lock().expect("series");
        series.insert(101, series_json(101, "巨乳妈妈", &["都市", "乱伦"], &[(1, 1), (2, 1), (3, 1)]));
    }
    harness.run(harness.config(), &runner).update().await.expect("new episode");
    assert!(harness.images().await.iter().any(|(id, ep, _, _)| (*id, *ep) == (101, 0)));
}

// ---------- what the Emby plugin reads ----------

#[tokio::test(flavor = "multi_thread")]
async fn a_run_keeps_the_details_the_poster_and_a_thumbnail_per_episode_in_the_database() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner::default());
    let mut cfg = config(harness.root.path());
    cfg.proxy = "http://us.proxy.svc.cluster.local".to_owned();
    harness.run(cfg, &runner).update().await.expect("run");

    assert_eq!(
        harness.details(101).await,
        (
            "她 & 他 <夜色>".to_owned(),
            Some(9.5),
            "2026-11-25 14:59:54".to_owned(),
            false,
            true
        )
    );
    let images = harness.images().await;
    assert_eq!(
        images.iter().map(|(id, ep, kind, _)| (*id, *ep, kind.as_str())).collect::<Vec<_>>(),
        vec![
            (101, 0, "image/jpeg"),
            (101, 1, "image/jpeg"),
            (101, 2, "image/jpeg"),
            (103, 0, "image/jpeg"),
            (103, 1, "image/jpeg"),
        ]
    );
    assert_eq!(images[0].3, JPEG, "the decrypted cover");

    // Taken from the downloads, a tenth of the way in, never from the network.
    let thumbnails = runner.thumbnails();
    assert_eq!(thumbnails.len(), 3);
    let first = &thumbnails[0];
    let input = &first[first.iter().position(|arg| arg == "-i").expect("-i") + 1];
    assert!(input.ends_with("短剧/巨乳妈妈/巨乳妈妈 S01E01.mp4"), "{input}");
    assert!(first.windows(2).any(|pair| pair == ["-ss", "48.000"]), "{first:?}");
    assert!(first.windows(2).any(|pair| pair == ["-frames:v", "1"]), "{first:?}");
    assert!(!first.iter().any(|arg| arg == "-headers" || arg == "-http_proxy"), "{first:?}");

    // Nothing is owed any more: the next run takes no thumbnail and reads no series.
    let seen_before = harness.web.seen().len();
    harness
        .run(config(harness.root.path()), &runner)
        .update()
        .await
        .expect("second run");
    assert_eq!(runner.thumbnails().len(), 3);
    assert!(
        !harness.web.seen()[seen_before..]
            .iter()
            .any(|seen| seen.path().starts_with("/api/videos/10")),
        "no series is read again"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn thumbnails_owed_after_the_upload_come_from_the_stream() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner {
        fail_thumbnails: true,
        ..FakeRunner::default()
    });
    harness.run(config(harness.root.path()), &runner).update().await.expect("first run");
    assert_eq!(harness.images().await.len(), 2, "only the posters");
    // The cloud upload takes the files away.
    for (_, _, path) in harness.episodes().await {
        std::fs::remove_file(path).expect("uploaded");
    }

    let runner = Arc::new(FakeRunner::default());
    let mut cfg = config(harness.root.path());
    cfg.proxy = "http://us.proxy.svc.cluster.local".to_owned();
    cfg.proxy_media = true;
    harness.run(cfg, &runner).update().await.expect("second run");
    assert!(runner.calls().is_empty(), "nothing is downloaded again");
    let thumbnails = runner.thumbnails();
    assert_eq!(thumbnails.len(), 3);
    let input = &thumbnails[0][thumbnails[0].iter().position(|arg| arg == "-i").expect("-i") + 1];
    assert!(input.starts_with("https://hls.example.cn/videos5/"), "{input}");
    assert!(
        thumbnails[0]
            .windows(2)
            .any(|pair| pair == ["-headers", "Referer: https://huangguoai.com/\r\n"]),
        "{:?}",
        thumbnails[0]
    );
    assert!(
        thumbnails[0]
            .windows(2)
            .any(|pair| pair == ["-http_proxy", "http://us.proxy.svc.cluster.local"])
    );
    assert_eq!(harness.images().await.len(), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thumbnail_that_keeps_failing_is_given_up_after_three_tries() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner {
        fail_thumbnails: true,
        ..FakeRunner::default()
    });
    for _ in 0..4 {
        harness.run(config(harness.root.path()), &runner).update().await.expect("run");
    }
    assert_eq!(runner.calls().len(), 3, "the episodes themselves are saved once");
    assert_eq!(runner.thumbnails().len(), 3 * 3);
    assert_eq!(harness.images().await.len(), 2, "only the posters");
}

#[test]
fn the_thumbnail_command_reads_a_stream_through_the_proxy_with_the_referer() {
    let command = build_thumbnail_command(
        "https://a/x.m3u8",
        thumbnail_at(484),
        Path::new("/tmp/t.jpg"),
        Some(("https://huangguoai.com/", "http://proxy")),
    );
    assert_eq!(command[0], "ffmpeg");
    assert!(command.windows(2).any(|pair| pair == ["-ss", "48.400"]));
    assert!(command.windows(2).any(|pair| pair == ["-http_proxy", "http://proxy"]));
    let input = command.iter().position(|arg| arg == "-i").expect("-i");
    let headers = command.iter().position(|arg| arg == "-headers").expect("-headers");
    assert!(headers < input, "input options come before -i");
    assert_eq!(command.last().map(String::as_str), Some("/tmp/t.jpg"));
    let local = build_thumbnail_command("/v/a.mp4", thumbnail_at(0), Path::new("/tmp/t.jpg"), None);
    assert!(local.windows(2).any(|pair| pair == ["-ss", "0.000"]));
    assert!(!local.iter().any(|arg| arg == "-headers" || arg == "-http_proxy"));
}

#[tokio::test(flavor = "multi_thread")]
async fn thumbnails_per_run_bounds_the_backfill_and_zero_takes_none() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner {
        fail_thumbnails: true,
        ..FakeRunner::default()
    });
    let mut cfg = config(harness.root.path());
    cfg.thumbnails_per_run = 0;
    harness.run(cfg.clone(), &runner).update().await.expect("first run");
    assert_eq!(runner.thumbnails().len(), 3, "one try right after each download, no backfill at 0");

    let runner = Arc::new(FakeRunner::default());
    harness.run(cfg.clone(), &runner).update().await.expect("no backfill");
    assert!(runner.thumbnails().is_empty());

    cfg.thumbnails_per_run = 2;
    harness.run(cfg.clone(), &runner).update().await.expect("two owed");
    assert_eq!(runner.thumbnails().len(), 2);
    harness.run(cfg, &runner).update().await.expect("the last one");
    assert_eq!(runner.thumbnails().len(), 3);
    assert_eq!(harness.images().await.len(), 2 + 3, "posters and every thumbnail");
}

// ---------- entries without an episode count ----------

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_without_an_episode_count_borrows_the_listing_count_and_is_not_read_again() {
    let harness = Harness::start(two_series_site()).await;
    // A ranking entry that does not say how many episodes the series has.
    harness.site.rankings.lock().expect("rankings").insert(
        "hot".to_owned(),
        vec![json!({"video_id": 101, "title": "巨乳妈妈", "tags": ["都市"]})],
    );
    let runner = Arc::new(FakeRunner::default());
    harness.run(harness.config(), &runner).update().await.expect("first run");
    assert_eq!(harness.series_tier(101).await, "ranking");
    assert_eq!(harness.series_row(101).await.1, 2, "the count the category listing gives");

    // Nothing changed: the series is skipped like any unchanged one.
    let seen_before = harness.web.seen().len();
    harness.run(harness.config(), &runner).update().await.expect("second run");
    assert!(
        !harness.web.seen()[seen_before..]
            .iter()
            .any(|seen| seen.path() == "/api/videos/101"),
        "the series is not read again"
    );
}

// ---------- the back catalogue ----------

#[tokio::test(flavor = "multi_thread")]
async fn the_back_catalogue_comes_last_and_only_when_asked_for() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner::default());
    // 101 (2 episodes) and 103 (1 playable) are new; 104 went up in August.
    let mut cfg = harness.config();
    cfg.backlog = true;
    cfg.max_episodes_per_run = 3;
    harness.run(cfg.clone(), &runner).update().await.expect("first run");
    let streams: Vec<String> = runner.calls().iter().filter_map(|call| call.last().cloned()).collect();
    assert_eq!(streams.len(), 3);
    assert!(
        streams.iter().all(|stream| !stream.contains("/104/")),
        "the budget goes to the new series first: {streams:?}"
    );

    harness.run(cfg.clone(), &runner).update().await.expect("second run");
    let last = runner.calls().last().and_then(|call| call.last().cloned()).expect("a download");
    assert!(last.contains("/videos5/104/"), "{last}");
    assert!(harness.tiers().await.contains(&(104, 1, "backlog".to_owned())));
    assert_eq!(harness.series_tier(104).await, "backlog");

    // Without the switch the old series stays out.
    let other = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner::default());
    other.run(other.config(), &runner).update().await.expect("run");
    assert!(!other.tiers().await.iter().any(|(id, _, _)| *id == 104));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_back_catalogue_series_stays_back_catalogue_until_a_ranking_names_it() {
    let harness = Harness::start(two_series_site()).await;
    let runner = Arc::new(FakeRunner::default());
    let mut cfg = harness.config();
    cfg.backlog = true;
    harness.run(cfg.clone(), &runner).update().await.expect("first run");
    assert_eq!(harness.series_tier(104).await, "backlog");

    // A new episode: the category listing does not make it a new series.
    harness
        .site
        .series
        .lock()
        .expect("series")
        .insert(104, series_json(104, "老剧", &["都市"], &[(1, 1), (2, 1)]));
    *harness.site.listing.lock().expect("listing") = vec![listed_at(104, "老剧", &["都市"], 2, "2026-08-07 19:16:47")];
    harness.run(cfg.clone(), &runner).update().await.expect("second run");
    assert!(harness.tiers().await.contains(&(104, 2, "backlog".to_owned())));
    assert_eq!(harness.series_tier(104).await, "backlog");

    // A ranking moves it up.
    harness
        .site
        .rankings
        .lock()
        .expect("rankings")
        .insert("hot".to_owned(), vec![entry(104, "老剧", &["都市"], 3)]);
    harness
        .site
        .series
        .lock()
        .expect("series")
        .insert(104, series_json(104, "老剧", &["都市"], &[(1, 1), (2, 1), (3, 1)]));
    harness.run(cfg, &runner).update().await.expect("third run");
    assert_eq!(harness.series_tier(104).await, "ranking");
}

/// A proxy address nothing listens on, so every connection to it is refused.
fn refusing_proxy() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_connection_waits_out_a_proxy_restart_once_per_run() {
    let http = HttpClient::new(&client_options(&refusing_proxy())).expect("client");
    let sleeper = RecordingSleeper::new();
    let api = Api::new(http, "https://huangguoai.example", sleeper.sleeper(), 0.0);

    let error = api.categories().await.expect_err("refused");
    assert_eq!(error.class_name(), "ConnectError");
    assert_eq!(sleeper.delays(), vec![15.0, 30.0, 45.0, 60.0]);

    // The run has seen the proxy stay down: the next request tries once and gives up.
    let error = api.series(101).await.expect_err("still refused");
    assert_eq!(error.class_name(), "ConnectError");
    assert_eq!(sleeper.delays().len(), 4);
}
