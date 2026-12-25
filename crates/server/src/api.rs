//! JSON API for the local inbox UI. Binds to localhost only (see `serve`).

use crate::agent;
use crate::catalog::{Applied, Report};
use crate::config::{self, Config};
use crate::dedup;
use crate::guard;
use crate::hosts;
use crate::images::ImageCache;
use crate::metainfo::{self, Metainfo};
use crate::moves;
use crate::older;
use crate::perf::{self, Perf};
use crate::queries::{Filter, Mark, Sort, TorrentRow, View};
use crate::queue::{DownloadRun, Gaps, Kind, Queue};
use crate::refresh;
use crate::starter::{self, Starter};
use crate::store::Store;
use crate::sync::{self, HARD_MAX_PAGES, Outcome};
use crate::top;
use crate::tracker;
use crate::transmission::{self, Transmission};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bbt_domain::{Details, parse_details_page, parse_list_page};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use tokio::sync::Mutex;

pub struct AppState {
    pub(crate) db_path: String,
    pub(crate) store: Mutex<Store>,
    /// Held for the whole duration of a sync so two can never overlap.
    pub(crate) sync_lock: Mutex<()>,
    /// `None` disables all tracker access (tests).
    pub(crate) config: Option<Config>,
    /// One client for sync, details and downloads, so the request gap applies to all.
    /// Downloads get it first (see `queue`).
    pub(crate) tracker: Queue,
    /// Timings, kept in `perf.log` next to the database.
    pub(crate) perf: Arc<Perf>,
    /// Posters and screenshots, saved next to the database.
    images: Arc<ImageCache>,
    /// The .torrent file of every torrent in the catalog, next to the database.
    pub(crate) torrents_dir: std::path::PathBuf,
    /// The torrent client's remote control. `None`: downloads are saved as files for
    /// its watch folder, and no file can be left out.
    pub(crate) transmission: Option<Transmission>,
    /// Work waiting for `bbt-server agent`, which can reach the disks.
    pub(crate) agent: agent::Board,
    /// Asks the Mac to start `bbt-server agent`, where that was set up.
    pub(crate) starter: Starter,
    /// Freeing the room of files held twice: the run in hand, or the last one.
    pub(crate) dedup: dedup::Runs,
    /// Moving torrents: the run in hand, or the last one.
    pub(crate) moves: moves::Runs,
}

impl AppState {
    pub fn new(db_path: &str, config: Option<Config>) -> anyhow::Result<Arc<Self>> {
        Self::build(db_path, config, Gaps::default(), None)
    }

    /// [`AppState::new`] for a server that can reach the torrent client.
    pub fn with_client(
        db_path: &str,
        config: Option<Config>,
        transmission: Option<Transmission>,
    ) -> anyhow::Result<Arc<Self>> {
        Self::build(db_path, config, Gaps::default(), transmission)
    }

    /// [`AppState::new`] with other request gaps, so tests don't wait for seconds.
    #[cfg(test)]
    pub(crate) fn with_gaps(
        db_path: &str,
        config: Option<Config>,
        gaps: Gaps,
    ) -> anyhow::Result<Arc<Self>> {
        Self::build(db_path, config, gaps, None)
    }

    pub(crate) fn build(
        db_path: &str,
        config: Option<Config>,
        gaps: Gaps,
        transmission: Option<Transmission>,
    ) -> anyhow::Result<Arc<Self>> {
        let beside = std::path::Path::new(db_path)
            .parent()
            .unwrap_or(std::path::Path::new("."));
        let dir = beside.join("images");
        let torrents_dir = beside.join("torrents");
        let tracker = config.as_ref().and_then(|c| {
            reqwest::Url::parse(&c.base_url)
                .ok()?
                .host_str()
                .map(str::to_ascii_lowercase)
        });
        let cap_mb = config
            .as_ref()
            .map_or(config::DEFAULT_IMAGE_CACHE_MB, |c| c.image_cache_mb);
        let images = ImageCache::open(dir, tracker, cap_mb << 20)?;
        let perf = Perf::beside(db_path);
        Ok(Arc::new(Self {
            images,
            torrents_dir,
            transmission,
            agent: agent::Board::default(),
            starter: Starter::beside(db_path),
            dedup: dedup::Runs::default(),
            moves: moves::Runs::default(),
            db_path: db_path.into(),
            store: Mutex::new(Store::open(db_path)?),
            sync_lock: Mutex::new(()),
            config,
            tracker: Queue::new(gaps, perf.clone()),
            perf,
        }))
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/style.css", get(style))
        .route("/app.js", get(script))
        .route("/icon.svg", get(icon_svg))
        .route("/icon-180.png", get(icon_180))
        .route("/icon-512.png", get(icon_512))
        .route("/manifest.webmanifest", get(manifest))
        .route("/img", get(image))
        .route("/api/summary", get(summary))
        .route("/api/torrents", get(torrents))
        .route("/api/marks", post(set_marks))
        .route("/api/ratings", post(set_ratings))
        .route("/api/visit", post(visit))
        .route("/api/prefs", get(get_prefs).put(put_prefs))
        .route("/api/sync", get(sync_status).post(run_sync))
        .route("/api/older", post(load_older))
        .route("/api/top", post(refresh_top))
        .route("/api/refresh/resume", post(resume_refresh))
        .route("/api/refresh/pause", post(pause_refresh))
        .route("/api/syncpage", get(sync_page))
        .route("/api/backfill", post(start_backfill))
        .route("/api/backfill/stop", post(stop_backfill))
        .route("/api/rank/models", get(rank_models))
        .route("/api/rank/report", get(rank_report))
        .route("/api/torrents/{id}/details", get(details))
        .route("/api/details/saved", post(saved_details))
        .route("/api/torrents/{id}/download", get(download))
        .route("/api/torrents/{id}/check", post(check))
        .route("/api/torrents/{id}/send", post(send))
        .route("/api/torrents/{id}/file", get(kept_file))
        .route("/api/torrents/{id}/refresh", post(refresh))
        .route("/api/torrents/{id}/history", get(history))
        .route("/api/activity", get(activity))
        .route("/api/perf", get(perf_summary).post(perf_report))
        .route("/api/now", get(now_summary))
        .route("/api/agent", get(agent_state))
        .route("/api/agent/start", post(agent_start))
        .route("/api/agent/next", post(agent_next))
        .route("/api/agent/done", post(agent_done))
        .route("/api/agent/beat", post(agent_beat))
        .route("/api/agent/scan", post(agent_scan))
        .route("/api/dedup", get(dedup_page).post(dedup_start))
        .route("/api/dedup/stop", post(dedup_stop))
        .route("/api/moves", get(moves_page).post(moves_start))
        .route("/api/moves/stop", post(moves_stop))
        .route("/api/catalog", get(catalog))
        .route("/api/catalog/forget", post(catalog_forget))
        .route("/api/catalog/known", get(catalog_known))
        .route(
            "/api/catalog/torrents",
            post(catalog_keep).layer(DefaultBodyLimit::max(CATALOG_BODY_MAX)),
        )
        .route(
            "/api/catalog/scan",
            post(catalog_scan).layer(DefaultBodyLimit::max(CATALOG_BODY_MAX)),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            guard::check,
        ))
        .with_state(state)
}

pub struct ApiError(pub(crate) StatusCode, pub(crate) String);

impl ApiError {
    fn bad_request(msg: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, msg.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<tracker::Error> for ApiError {
    fn from(e: tracker::Error) -> Self {
        Self(StatusCode::BAD_GATEWAY, format!("tracker: {e}"))
    }
}

impl From<transmission::Error> for ApiError {
    fn from(e: transmission::Error) -> Self {
        // Said as it is: the browser shows these words.
        Self(StatusCode::BAD_GATEWAY, e.to_string())
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

// The UI is embedded so the binary runs on its own. `no-cache` makes the browser
// revalidate every load, so a rebuilt server is picked up on a plain refresh.
const NO_CACHE: (header::HeaderName, &str) = (header::CACHE_CONTROL, "no-cache");

const PAGE: &str = include_str!("../ui/index.html");
const STYLE: &str = include_str!("../ui/style.css");
const SCRIPT: &str = include_str!("../ui/app.js");

/// Names this build's UI. A browser that has it already gets a 304, not the files again,
/// and keeps what it compiled from the script.
static UI_TAG: LazyLock<String> = LazyLock::new(|| {
    let mut hash = Sha256::new();
    for file in [PAGE, STYLE, SCRIPT] {
        hash.update(file);
    }
    let hex: String = hash.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("\"{hex}\"")
});

fn ui_file(asked: &HeaderMap, kind: &'static str, body: &'static str) -> Response {
    let tag = UI_TAG.as_str();
    let has_it = asked
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|tags| tags.contains(tag));
    let headers = [NO_CACHE, (header::ETAG, tag)];
    if has_it {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }
    (headers, [(header::CONTENT_TYPE, kind)], body).into_response()
}

async fn index(asked: HeaderMap) -> Response {
    ui_file(&asked, "text/html; charset=utf-8", PAGE)
}

async fn style(asked: HeaderMap) -> Response {
    ui_file(&asked, "text/css; charset=utf-8", STYLE)
}

async fn script(asked: HeaderMap) -> Response {
    ui_file(&asked, "text/javascript; charset=utf-8", SCRIPT)
}

/// Icons and the manifest let a phone add bbt to its home screen as an app.
const ICON_CACHE: (header::HeaderName, &str) = (header::CACHE_CONTROL, "max-age=86400");

async fn icon_svg() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/svg+xml"), ICON_CACHE],
        include_str!("../ui/icon.svg"),
    )
}

async fn icon_180() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/png"), ICON_CACHE],
        include_bytes!("../ui/icon-180.png").as_slice(),
    )
}

async fn icon_512() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/png"), ICON_CACHE],
        include_bytes!("../ui/icon-512.png").as_slice(),
    )
}

async fn manifest() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            NO_CACHE,
        ],
        include_str!("../ui/manifest.webmanifest"),
    )
}

#[derive(Deserialize)]
struct SummaryQuery {
    from: Option<i64>,
}

async fn summary(
    State(s): State<Arc<AppState>>,
    Query(q): Query<SummaryQuery>,
) -> ApiResult<Value> {
    let store = s.store.lock().await;
    let sum = store.summary(q.from)?;
    let now = chrono::Utc::now().timestamp();
    Ok(Json(json!({
        "counts": sum,
        "last_sync": store.last_sync()?,
        "last_visit": store.get("last_visit")?.and_then(|v| v.parse::<i64>().ok()),
        "coverage_from": older::coverage_from(&store)?,
        "refresh": refresh::status(
            &store,
            &s.config.as_ref().map_or(refresh::Settings::off(), |c| c.refresh),
            now,
        )?,
        "ratio": {
            "count": store.count_ratio(now)?,
        },
        "top": {
            "count": store.count_top_seeded()?,
            "fetched_at": store.get(top::FETCHED_KEY)?.and_then(|v| v.parse::<i64>().ok()),
        },
        "categories": s.config.as_ref().map_or(Vec::new(), |c| {
            c.site
                .categories
                .iter()
                .map(|(id, name)| json!({"id": id, "name": name}))
                .collect()
        }),
        // `{id}` and `{hash_id}` are filled in by the UI.
        "details_url": s.config.as_ref().map(|c| format!(
            "{}/{}",
            c.base_url.trim_end_matches('/'),
            c.site.details_template()
        )),
    })))
}

#[derive(Deserialize, Default)]
struct TorrentsQuery {
    view: Option<String>,
    from: Option<i64>,
    /// Comma-separated category ids.
    cats: Option<String>,
    q: Option<String>,
    free: Option<bool>,
    sticky: Option<bool>,
    sort: Option<String>,
    limit: Option<u32>,
}

impl TorrentsQuery {
    fn into_filter(self) -> Result<Filter, ApiError> {
        let view = match self.view.as_deref() {
            None => View::New,
            Some(v) => View::parse(v)
                .ok_or_else(|| ApiError::bad_request(format!("unknown view {v:?}")))?,
        };
        let sort = match self.sort.as_deref() {
            None => Sort::Newest,
            Some(v) => Sort::parse(v)
                .ok_or_else(|| ApiError::bad_request(format!("unknown sort {v:?}")))?,
        };
        let categories = self
            .cats
            .as_deref()
            .unwrap_or("")
            .split(',')
            .filter(|c| !c.trim().is_empty())
            .map(|c| {
                c.trim()
                    .parse::<u16>()
                    .map_err(|_| ApiError::bad_request(format!("bad category {c:?}")))
            })
            .collect::<Result<_, _>>()?;
        Ok(Filter {
            view,
            from: self.from,
            categories,
            search: self.q,
            free_only: self.free.unwrap_or(false),
            include_sticky: self.sticky.unwrap_or(false),
            sort,
            limit: self.limit.unwrap_or(0),
        })
    }
}

#[derive(Serialize)]
struct TorrentsList {
    torrents: Vec<TorrentRow>,
}

async fn torrents(
    State(s): State<Arc<AppState>>,
    Query(q): Query<TorrentsQuery>,
) -> ApiResult<TorrentsList> {
    let filter = q.into_filter()?;
    let torrents = s.store.lock().await.list_torrents(&filter)?;
    // Written out as it is: by way of a `Value`, 5000 rows take twice as long.
    Ok(Json(TorrentsList { torrents }))
}

#[derive(Deserialize)]
struct MarksBody {
    ids: Vec<u64>,
    /// `null` moves the torrents back to New.
    mark: Option<Mark>,
}

#[derive(Serialize)]
struct Previous {
    id: u64,
    mark: Option<Mark>,
}

async fn set_marks(
    State(s): State<Arc<AppState>>,
    Json(body): Json<MarksBody>,
) -> ApiResult<Value> {
    if body.ids.is_empty() {
        return Err(ApiError::bad_request("ids is empty"));
    }
    let now = chrono::Utc::now().timestamp();
    let mut store = s.store.lock().await;
    // Where each ranking model had these torrents, before the mark takes them out of New.
    if let Err(e) = crate::evaluate::log_marks(&store, &body.ids, body.mark, now) {
        eprintln!("ranking log: {e:#}");
    }
    let previous: Vec<Previous> = store
        .set_marks(&body.ids, body.mark, now)?
        .into_iter()
        .map(|(id, mark)| Previous { id, mark })
        .collect();
    Ok(Json(json!({ "previous": previous })))
}

/// Every mark change of one torrent, newest first (`mark: null` is back to New).
async fn history(State(s): State<Arc<AppState>>, Path(id): Path<u64>) -> ApiResult<Value> {
    let changes: Vec<Value> = s
        .store
        .lock()
        .await
        .mark_history(id)?
        .into_iter()
        .map(|(mark, at)| json!({ "mark": mark, "at": at }))
        .collect();
    Ok(Json(json!({ "changes": changes })))
}

#[derive(Deserialize)]
struct ActivityQuery {
    /// The browser's time zone, in seconds east of UTC.
    #[serde(default)]
    offset: i64,
    #[serde(default = "default_activity_days")]
    days: i64,
}

fn default_activity_days() -> i64 {
    84
}

/// Torrents sorted per day over the last `days` days, counted in the browser's zone.
/// `today` is the current day number, so the UI can lay out empty days too.
async fn activity(
    State(s): State<Arc<AppState>>,
    Query(q): Query<ActivityQuery>,
) -> ApiResult<Value> {
    if !(-14 * 3600..=14 * 3600).contains(&q.offset) {
        return Err(ApiError::bad_request(
            "offset must be within 14 hours of UTC",
        ));
    }
    let days = q.days.clamp(1, 371);
    let today = (chrono::Utc::now().timestamp() + q.offset).div_euclid(86_400);
    let since = (today - days + 1) * 86_400 - q.offset;
    let counts: Vec<Value> = s
        .store
        .lock()
        .await
        .sorted_per_day(since, q.offset)?
        .into_iter()
        .map(|(day, n)| json!({ "day": day, "n": n }))
        .collect();
    Ok(Json(json!({ "today": today, "days": counts })))
}

/// UI preferences kept in the database so they survive browser storage being cleared.
#[derive(Serialize, Deserialize, Default)]
struct Prefs {
    /// Selected category ids; `None` means never chosen (show all).
    categories: Option<Vec<u16>>,
}

async fn get_prefs(State(s): State<Arc<AppState>>) -> ApiResult<Prefs> {
    let raw = s.store.lock().await.get("prefs")?;
    Ok(Json(
        raw.and_then(|r| serde_json::from_str(&r).ok())
            .unwrap_or_default(),
    ))
}

async fn put_prefs(State(s): State<Arc<AppState>>, Json(p): Json<Prefs>) -> ApiResult<Prefs> {
    let json = serde_json::to_string(&p).map_err(|e| anyhow::anyhow!(e))?;
    s.store.lock().await.set("prefs", &json)?;
    Ok(Json(p))
}

#[derive(Deserialize)]
struct RatingsBody {
    ids: Vec<u64>,
    /// 1–5, or `null` to clear.
    stars: Option<u8>,
}

async fn set_ratings(
    State(s): State<Arc<AppState>>,
    Json(body): Json<RatingsBody>,
) -> ApiResult<Value> {
    if body.ids.is_empty() {
        return Err(ApiError::bad_request("ids is empty"));
    }
    if let Some(n) = body.stars
        && !(1..=5).contains(&n)
    {
        return Err(ApiError::bad_request(format!(
            "stars must be 1 to 5, got {n}"
        )));
    }
    let now = chrono::Utc::now().timestamp();
    let previous: Vec<Value> = s
        .store
        .lock()
        .await
        .set_ratings(&body.ids, body.stars, now)?
        .into_iter()
        .map(|(id, stars)| json!({ "id": id, "stars": stars }))
        .collect();
    Ok(Json(json!({ "previous": previous })))
}

/// Record a visit and return the previous one, for "since last visit".
async fn visit(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let store = s.store.lock().await;
    let previous = store.get("last_visit")?.and_then(|v| v.parse::<i64>().ok());
    store.set("last_visit", &chrono::Utc::now().timestamp().to_string())?;
    Ok(Json(json!({ "previous": previous })))
}

async fn sync_status(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let store = s.store.lock().await;
    let now = chrono::Utc::now().timestamp();
    Ok(Json(json!({
        "running": s.sync_lock.try_lock().is_err(),
        "last_sync": store.last_sync()?,
        "cooldown_seconds": sync::cooldown_left(store.last_sync_attempt()?, now).unwrap_or(0),
        "max_pages": HARD_MAX_PAGES,
    })))
}

async fn run_sync(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let Some(cfg) = s.config.as_ref() else {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "syncing is disabled".into(),
        ));
    };
    let Ok(_guard) = s.sync_lock.try_lock() else {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "a sync is already running".into(),
        ));
    };
    // Separate connection so the UI stays responsive while sync waits between pages.
    let mut store = Store::open(&s.db_path)?;
    let before = {
        let mut client = s.tracker.peek().await;
        if client.is_none() {
            *client = Some(config::client(&store, cfg)?);
        }
        client.as_ref().expect("client was just set").requests()
    };
    let mut source = SharedTracker::new(&s.tracker, cfg, Kind::Sync, tracker::Site::list_page);
    let now = chrono::Utc::now().timestamp();
    let outcome = sync::run(&mut store, &mut source, HARD_MAX_PAGES, now).await;
    let requests = {
        let client = s.tracker.peek().await;
        let client = client.as_ref().expect("client was just set");
        store.set("cookies", &client.cookie_header())?;
        client.requests() - before // includes any details read between pages
    };
    let end = chrono::Utc::now().timestamp();
    match &outcome {
        Ok(Outcome::Done(r)) => crate::activity::record(
            &store,
            now,
            end,
            "sync",
            r.pages,
            r.new_count,
            r.stop.describe(),
        )?,
        Err(e) => {
            crate::activity::record(&store, now, end, "sync", 0, 0, &format!("stopped: {e:#}"))?
        }
        _ => {}
    }
    Ok(Json(match outcome? {
        Outcome::CoolingDown { seconds_left } => json!({
            "status": "cooling_down",
            "seconds_left": seconds_left,
        }),
        Outcome::Done(r) => json!({
            "status": "done",
            "pages": r.pages,
            "requests": requests,
            "seen": r.seen,
            "new_count": r.new_count,
            "stop": r.stop.describe(),
            "complete": r.stop == sync::Stop::ReachedCutoff,
        }),
    }))
}

/// List pages read through the shared client, which is taken for one page at a time
/// rather than for the whole job: a details read waits for a page, not for the sync,
/// and a download goes before the pages still to come (see `queue`).
pub(crate) struct SharedTracker<'a> {
    tracker: &'a Queue,
    cfg: &'a Config,
    /// What the pages are read for: `Kind::Sync`, `Kind::Top` and so on.
    kind: Kind,
    /// Which list: `Site::list_page` or `Site::top_seeded_page`.
    page: fn(&tracker::Site, u32) -> String,
}

impl<'a> SharedTracker<'a> {
    pub(crate) fn new(
        tracker: &'a Queue,
        cfg: &'a Config,
        kind: Kind,
        page: fn(&tracker::Site, u32) -> String,
    ) -> Self {
        Self {
            tracker,
            cfg,
            kind,
            page,
        }
    }
}

impl sync::PageSource for SharedTracker<'_> {
    async fn fetch_page(&mut self, n: u32) -> tracker::Result<bbt_domain::ListPage> {
        let html = {
            let mut turn = self.tracker.turn(self.kind, None).await;
            turn.client()
                .fetch_html(&(self.page)(&self.cfg.site, n), &self.cfg.creds)
                .await?
        }; // the tracker is free again
        Ok(parse_list_page(&html))
    }
}

/// Read the tracker's most seeded list again (a few pages), unless it was read within
/// the cooldown. Either way the UI then lists `view=top`.
async fn refresh_top(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let Some(cfg) = s.config.as_ref() else {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "tracker access is disabled".into(),
        ));
    };
    let Ok(_guard) = s.sync_lock.try_lock() else {
        return Err(ApiError(StatusCode::CONFLICT, "a sync is running".into()));
    };
    let mut store = Store::open(&s.db_path)?;
    {
        let mut client = s.tracker.peek().await;
        if client.is_none() {
            *client = Some(config::client(&store, cfg)?);
        }
    }
    let now = chrono::Utc::now().timestamp();
    // One turn with the client per page, like a sync, so a download isn't kept
    // waiting for the whole list.
    let mut source = SharedTracker::new(&s.tracker, cfg, Kind::Top, tracker::Site::top_seeded_page);
    let outcome = top::refresh(&mut store, &mut source, now).await;
    if let Some(c) = s.tracker.peek().await.as_ref() {
        store.set("cookies", &c.cookie_header())?;
    }
    if let Ok(top::Outcome::Done { pages, count }) = &outcome {
        let end = chrono::Utc::now().timestamp();
        crate::activity::record(
            &store,
            now,
            end,
            "top",
            *pages,
            0,
            &format!("{count} torrents"),
        )?;
    }
    Ok(Json(match outcome? {
        top::Outcome::CoolingDown { seconds_left } => json!({
            "status": "cooling_down",
            "seconds_left": seconds_left,
        }),
        top::Outcome::Done { pages, count } => json!({
            "status": "done",
            "pages": pages,
            "count": count,
        }),
    }))
}

fn refresh_settings(s: &AppState) -> refresh::Settings {
    s.config
        .as_ref()
        .map_or(refresh::Settings::off(), |c| c.refresh)
}

/// Stop background work until Resume.
async fn pause_refresh(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let store = s.store.lock().await;
    let now = chrono::Utc::now().timestamp();
    refresh::pause_by_user(&store, now)?;
    Ok(Json(refresh::status(&store, &refresh_settings(&s), now)?))
}

/// Everything the sync page shows.
async fn sync_page(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    // Its own connection: the per-day counts read every torrent.
    let store = Store::open(&s.db_path)?;
    let now = chrono::Utc::now().timestamp();
    let from = older::coverage_from(&store)?;
    let week = store.count_uploaded_since(now - 7 * 86_400)?;
    Ok(Json(json!({
        "now": now,
        "refresh": refresh::status(&store, &refresh_settings(&s), now)?,
        "sync": {
            "running": s.sync_lock.try_lock().is_err(),
            "last_sync": store.last_sync()?,
            "cooldown_seconds": sync::cooldown_left(store.last_sync_attempt()?, now).unwrap_or(0),
        },
        "top_fetched_at": store.get(top::FETCHED_KEY)?.and_then(|v| v.parse::<i64>().ok()),
        "coverage": {
            "from": from,
            "torrents": from.map(|f| store.count_uploaded_since(f)).transpose()?,
            "uploads_per_day": week as f64 / 7.0,
            "days": crate::activity::coverage_days(&store, from.unwrap_or(now), now)?,
        },
        "backfill": crate::backfill::load(&store)?,
        "budget": {
            "left": older::pages_left(&store, now)?,
            "per_day": older::DAILY_PAGE_BUDGET,
            "max_days_back": crate::backfill::MAX_DAYS_BACK,
        },
        "activity": crate::activity::recent(&store, 50)?,
    })))
}

#[derive(Deserialize)]
struct BackfillBody {
    /// Load until bbt has every upload from this time on.
    target: i64,
}

async fn start_backfill(
    State(s): State<Arc<AppState>>,
    Json(body): Json<BackfillBody>,
) -> ApiResult<Value> {
    if s.config.is_none() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "tracker access is disabled".into(),
        ));
    }
    let store = s.store.lock().await;
    let now = chrono::Utc::now().timestamp();
    let b = crate::backfill::start(&store, body.target, now)
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(json!({ "backfill": b })))
}

async fn stop_backfill(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let store = s.store.lock().await;
    let now = chrono::Utc::now().timestamp();
    let b = crate::backfill::stop(&store, now)?;
    if let Some(b) = &b {
        crate::activity::record(
            &store,
            b.started_at,
            now,
            "backfill",
            b.pages,
            b.added,
            "stopped by you",
        )?;
    }
    Ok(Json(json!({ "backfill": b })))
}

/// The ranking models, for the sort menu.
async fn rank_models() -> Json<Value> {
    Json(json!({
        "models": crate::rank::MODELS
            .iter()
            .filter(|m| !m.baseline)
            .map(|m| json!({ "name": m.name, "label": m.label, "about": m.about }))
            .collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
struct ReportQuery {
    days: Option<i64>,
}

/// How each ranking model does against your marks (see `evaluate`).
async fn rank_report(
    State(s): State<Arc<AppState>>,
    Query(q): Query<ReportQuery>,
) -> ApiResult<crate::evaluate::Report> {
    // Its own connection: the backtests read every mark and snapshot.
    let store = Store::open(&s.db_path)?;
    let days = q.days.map(|d| d.max(1));
    Ok(Json(crate::evaluate::report(
        &store,
        chrono::Utc::now().timestamp(),
        days,
    )?))
}

/// Start background refreshing again after it stopped on something odd.
async fn resume_refresh(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let store = s.store.lock().await;
    refresh::resume(&store)?;
    let set = s
        .config
        .as_ref()
        .map_or(refresh::Settings::off(), |c| c.refresh);
    Ok(Json(refresh::status(
        &store,
        &set,
        chrono::Utc::now().timestamp(),
    )?))
}

/// Load exactly one older tracker list page (the user scrolled to the end).
async fn load_older(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let Some(cfg) = s.config.as_ref() else {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "tracker access is disabled".into(),
        ));
    };
    let Ok(_guard) = s.sync_lock.try_lock() else {
        return Err(ApiError(StatusCode::CONFLICT, "a sync is running".into()));
    };
    let now = chrono::Utc::now().timestamp();
    let mut store = Store::open(&s.db_path)?;
    {
        let mut client = s.tracker.peek().await;
        if client.is_none() {
            *client = Some(config::client(&store, cfg)?);
        }
    }
    let mut source = SharedTracker::new(&s.tracker, cfg, Kind::Older, tracker::Site::list_page);
    let result = older::load_one(&mut store, &mut source, now).await;
    if let Some(c) = s.tracker.peek().await.as_ref() {
        store.set("cookies", &c.cookie_header())?;
    }
    let loaded = result?;
    if let older::Loaded::Page { page, added, .. } = &loaded {
        crate::activity::record(
            &store,
            now,
            now,
            "older",
            1,
            *added,
            &format!("page {page}"),
        )?;
    }
    Ok(Json(match loaded {
        older::Loaded::NoBudget => json!({ "status": "budget", "budget_left": 0 }),
        older::Loaded::Page {
            page,
            added,
            outcome,
            frontier,
            budget_left,
        } => json!({
            "status": "done",
            "page": page,
            "added": added,
            "outcome": outcome.as_str(),
            "frontier": frontier,
            "budget_left": budget_left,
        }),
    }))
}

/// Who a details page is read for: that decides its turn with the tracker client.
#[derive(Clone, Copy)]
enum Reader<'a> {
    Screenshots,
    Counts,
    /// The page carries the download link, so it is the download's first request.
    Download(&'a DownloadRun<'a>),
}

/// Read the torrent's details page from the tracker (one request, through the shared
/// client) and save the live counts it shows. Screenshot links are left unresolved:
/// see `fetch_details`.
async fn read_details_page(s: &AppState, id: u64, reader: Reader<'_>) -> Result<Details, ApiError> {
    let Some(cfg) = s.config.as_ref() else {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "tracker access is disabled".into(),
        ));
    };
    let hash_id = {
        let store = s.store.lock().await;
        store
            .torrent_ref(id)?
            .ok_or_else(|| {
                ApiError(
                    StatusCode::NOT_FOUND,
                    format!("torrent {id} is not in the database"),
                )
            })?
            .0
    };
    let (result, cookies) = {
        let mut turn = match reader {
            Reader::Screenshots => s.tracker.turn(Kind::Details, Some(id)).await,
            Reader::Counts => s.tracker.turn(Kind::Counts, Some(id)).await,
            Reader::Download(run) => run.turn("details").await,
        };
        if turn.is_none() {
            turn.put(config::client(&*s.store.lock().await, cfg)?);
        }
        let client = turn.client();
        let result = client
            .fetch_html(&cfg.site.details_page(id, hash_id), &cfg.creds)
            .await;
        (result, client.cookie_header())
    }; // the tracker is free again: saving the cookies doesn't keep the next asker waiting
    s.store.lock().await.set("cookies", &cookies)?;
    let details = parse_details_page(&result?);
    if let Some(c) = &details.counts {
        let now = chrono::Utc::now().timestamp();
        // the page is fresher than the last list sync
        s.store.lock().await.save_counts(id, c, now)?;
    }
    Ok(details)
}

/// The details page plus the images behind its screenshot links (image hosts, not the
/// tracker), saved so the next look is served from the cache.
async fn fetch_details(s: &AppState, id: u64) -> Result<Details, ApiError> {
    let mut details = read_details_page(s, id, Reader::Screenshots).await?;
    let base = &s
        .config
        .as_ref()
        .expect("checked by read_details_page")
        .base_url;
    for image in hosts::resolve(&details.screenshot_links, base).await {
        if !details.images.contains(&image) {
            details.images.push(image);
        }
    }
    let now = chrono::Utc::now().timestamp();
    s.store.lock().await.save_images(id, &details.images, now)?;
    s.images.warm(details.images.clone()); // ready before they are shown
    Ok(details)
}

#[derive(Deserialize)]
struct ImageQuery {
    u: String,
}

/// A poster or screenshot from the local copy, read from its host the first time.
/// The browser keeps it for good. If this machine can't get it, the browser is sent
/// to the host instead, as before the copies existed.
async fn image(State(s): State<Arc<AppState>>, Query(q): Query<ImageQuery>) -> Response {
    if !(q.u.starts_with("https://") || q.u.starts_with("http://")) {
        return ApiError::bad_request("not a web address").into_response();
    }
    match s.images.get(&q.u).await {
        Some(img) => (
            [
                (header::CONTENT_TYPE, img.kind),
                (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            ],
            img.bytes,
        )
            .into_response(),
        None => (
            StatusCode::TEMPORARY_REDIRECT,
            [
                (header::LOCATION, q.u.as_str()),
                (header::CACHE_CONTROL, "no-store"),
            ],
        )
            .into_response(),
    }
}

/// Counts just read from a details page, in the shape the list uses.
fn counts_json(d: &Details) -> Value {
    d.counts.map_or(Value::Null, |c| {
        json!({
            "seeders": c.seeders,
            "leechers": c.leechers,
            "snatched": c.snatched,
            "stats_at": chrono::Utc::now().timestamp(),
        })
    })
}

#[derive(Deserialize)]
struct DetailsQuery {
    /// Answer from the cache only: `images` is null when nothing is saved yet.
    #[serde(default)]
    saved: bool,
}

/// Images from the details page, fetched once and then served from the cache.
/// A fresh fetch also brings the torrent's live counts.
async fn details(
    State(s): State<Arc<AppState>>,
    Path(id): Path<u64>,
    Query(q): Query<DetailsQuery>,
) -> ApiResult<Value> {
    if let Some(images) = s.store.lock().await.cached_images(id)? {
        return Ok(Json(json!({ "images": images, "cached": true })));
    }
    if q.saved {
        return Ok(Json(json!({ "images": null, "cached": false })));
    }
    let d = fetch_details(&s, id).await?;
    Ok(Json(
        json!({ "images": d.images, "cached": false, "counts": counts_json(&d) }),
    ))
}

#[derive(Deserialize)]
struct IdsBody {
    ids: Vec<u64>,
}

/// The saved images of many torrents at once, by torrent id; those with nothing saved
/// are left out. Never a tracker request.
async fn saved_details(
    State(s): State<Arc<AppState>>,
    Json(body): Json<IdsBody>,
) -> ApiResult<Value> {
    let saved = s.store.lock().await.cached_images_of(&body.ids)?;
    Ok(Json(json!({ "images": saved })))
}

/// Counts read under this many seconds ago are not read again.
const REFRESH_COOLDOWN_SECS: i64 = 60;

/// Read the details page again for live counts (one tracker request, on request only).
async fn refresh(State(s): State<Arc<AppState>>, Path(id): Path<u64>) -> ApiResult<Value> {
    let stats_at = s.store.lock().await.stats_at(id)?.ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            format!("torrent {id} is not in the database"),
        )
    })?;
    if chrono::Utc::now().timestamp() - stats_at < REFRESH_COOLDOWN_SECS {
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "Counts were updated under a minute ago.".into(),
        ));
    }
    // Only the counts are wanted: the image hosts behind the screenshots are not asked.
    let d = read_details_page(&s, id, Reader::Counts).await?;
    Ok(Json(json!({ "counts": counts_json(&d) })))
}

/// Fetch a fresh signed link from the details page, then pass the .torrent through.
async fn download(
    State(s): State<Arc<AppState>>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let (bytes, _) = fetch_and_keep(&s, id).await?;
    torrent_response(&s, id, bytes).await
}

/// Get torrent `id`'s .torrent file from the tracker, by a fresh signed link from its
/// details page, and keep a copy for the catalog, tied to the torrent. A file bbt
/// can't read comes back without its metainfo and is not kept.
async fn fetch_and_keep(s: &AppState, id: u64) -> Result<(Vec<u8>, Option<Metainfo>), ApiError> {
    // From here to the file this download's requests go before any other, and list
    // reading waits (see `queue`).
    let run = s.tracker.download(id);
    // Only the signed link is wanted: the image hosts behind the screenshots are not asked.
    let d = read_details_page(s, id, Reader::Download(&run)).await?;
    let path = d.download_path.ok_or_else(|| {
        ApiError(
            StatusCode::BAD_GATEWAY,
            "no download link on the details page".into(),
        )
    })?;
    let file = match fetch_torrent_file(&run, &path).await {
        Ok(file) => file,
        Err(e) => {
            keep_unexpected_page(s, id, &e);
            return Err(e.into());
        }
    };
    run.done();
    let meta = metainfo::parse(&file.bytes).ok();
    if let Some(meta) = &meta
        && let Err(e) = keep_torrent_file(s, meta, &file.bytes, Some(id)).await
    {
        eprintln!("download {id}: couldn't keep the .torrent file: {e:#}");
    }
    Ok((file.bytes, meta))
}

/// A .torrent file for the browser to save, named after the torrent's title.
async fn torrent_response(s: &AppState, id: u64, bytes: Vec<u8>) -> Result<Response, ApiError> {
    let title = s
        .store
        .lock()
        .await
        .torrent_ref(id)?
        .map(|(_, t)| t)
        .unwrap_or_default();
    let disposition = format!(
        "attachment; filename=\"tracker-{id}.torrent\"; filename*=UTF-8''{}.torrent",
        percent_encode(&title)
    );
    let mut resp = bytes.into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(TORRENT_TYPE));
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).map_err(|e| anyhow::anyhow!(e))?,
    );
    Ok(resp)
}

/// The .torrent file kept when torrent `id` was last downloaded or checked, with its
/// metainfo. `None` when there is none bbt can read.
async fn kept_torrent(s: &AppState, id: u64) -> anyhow::Result<Option<(Vec<u8>, Metainfo)>> {
    let Some(hash) = s.store.lock().await.kept_download(id)? else {
        return Ok(None);
    };
    let file = s.torrents_dir.join(format!("{hash}.torrent"));
    let Ok(bytes) = tokio::fs::read(&file).await else {
        return Ok(None);
    };
    Ok(metainfo::parse(&bytes)
        .ok()
        .filter(|meta| meta.info_hash == hash)
        .map(|meta| (bytes, meta)))
}

/// How long the check waits for the torrent client before going on without it.
const CLIENT_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

/// Nothing is asked of the caller; the body only has to be JSON, which a web page
/// open in the browser can't post to bbt without asking first.
#[derive(Deserialize)]
struct CheckBody {}

/// The download check: get torrent `id`'s .torrent file (the kept one, else from the
/// tracker) and say which of its files you have. Nothing goes to the torrent client.
async fn check(
    State(s): State<Arc<AppState>>,
    Path(id): Path<u64>,
    Json(CheckBody {}): Json<CheckBody>,
) -> ApiResult<Value> {
    let (meta, kept) = match kept_torrent(&s, id).await? {
        Some((_, meta)) => (meta, true),
        None => match fetch_and_keep(&s, id).await? {
            (_, Some(meta)) => (meta, false),
            (_, None) => {
                return Err(ApiError(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "bbt can't read this .torrent file, so it can't check it".into(),
                ));
            }
        },
    };
    // Where the client would save it: a copy on that drive can be used as it is.
    let mut into = None;
    let client = match &s.transmission {
        None => json!({ "on": false }),
        Some(client) => {
            let asked = tokio::time::timeout(CLIENT_WAIT, async {
                tokio::try_join!(client.find(&meta.info_hash), client.room())
            });
            match asked.await {
                Ok(Ok((has, room))) => {
                    into = Some(room.folder.clone());
                    json!({ "on": true, "has": has, "room": room })
                }
                Ok(Err(e)) => json!({ "on": true, "error": e.to_string() }),
                Err(_) => {
                    json!({ "on": true, "error": transmission::Error::Unreachable.to_string() })
                }
            }
        }
    };
    let (found, scanned_at) = {
        let store = s.store.lock().await;
        let found = store.check(&meta.info_hash, id, into.as_deref())?;
        (found, store.scanned_at()?)
    };
    let found = found.ok_or_else(|| anyhow::anyhow!("the .torrent file was not kept"))?;
    let mut v = serde_json::to_value(found).map_err(|e| anyhow::anyhow!(e))?;
    // What "you have" rests on: nothing is a copy before the first scan.
    v["scanned_at"] = json!(scanned_at);
    // No tracker request was made: the file was kept from an earlier check.
    v["kept"] = json!(kept);
    v["transmission"] = client;
    // Without the helper a copy can't be put in place for the client.
    v["agent"] = s.helper();
    Ok(Json(v))
}

#[derive(Deserialize)]
struct SendBody {
    /// The torrent the check was of.
    hash: String,
    /// Files to leave out, by their place in the torrent.
    #[serde(default)]
    skip: Vec<u32>,
    /// Files to seed from the copy you have, instead of downloading them.
    #[serde(default)]
    reuse: Vec<u32>,
}

/// Hand a checked torrent to the torrent client, leaving out the files at `skip` and
/// putting your own copy in place for those at `reuse`. Padding goes the way of the
/// file before it.
async fn send(
    State(s): State<Arc<AppState>>,
    Path(id): Path<u64>,
    Json(body): Json<SendBody>,
) -> ApiResult<Value> {
    let Some(client) = &s.transmission else {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "Transmission's address is not set (TRANSMISSION_RPC_URL in .env).".into(),
        ));
    };
    let kept = kept_torrent(&s, id).await?;
    let Some((bytes, meta)) = kept.filter(|(_, meta)| meta.info_hash == body.hash) else {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "bbt has no checked .torrent file for this: check it again".into(),
        ));
    };
    let skip: HashSet<u32> = body.skip.iter().copied().collect();
    let reuse: BTreeSet<u32> = body.reuse.iter().copied().collect();
    let asked = |idx: &u32| meta.files.get(*idx as usize).is_some_and(|f| !f.pad);
    if !skip.iter().chain(&reuse).all(asked) {
        return Err(ApiError::bad_request("no such file in this torrent"));
    }
    if reuse.iter().any(|idx| skip.contains(idx)) {
        return Err(ApiError::bad_request(
            "a file can't be both left out and taken from your copy",
        ));
    }
    let (mut unwanted, mut wanted, mut left) = (Vec::new(), 0u32, false);
    for (idx, file) in meta.files.iter().enumerate() {
        if !file.pad {
            left = skip.contains(&(idx as u32));
            wanted += u32::from(!left);
        }
        if left {
            unwanted.push(idx as u32);
        }
    }
    if wanted == 0 {
        return Err(ApiError::bad_request(
            "every file is left out, so there is nothing to send",
        ));
    }
    if reuse.is_empty() {
        let added = client.add(&bytes, &unwanted, false).await?;
        return Ok(Json(json!({
            "name": added.name,
            "duplicate": added.duplicate,
            "files": wanted,
            "skipped": skip.len(),
        })));
    }
    let mut sent = send_with_copies(&s, client, id, &bytes, &meta, &unwanted, &reuse).await?;
    sent["files"] = json!(wanted);
    sent["skipped"] = json!(skip.len());
    Ok(Json(sent))
}

/// How long `send` waits for the helper to put the files in place. Each is a new name
/// for space already on disk, so even the biggest takes no time.
const AGENT_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
/// How often bbt asks the client whether it has finished checking the files, and
/// for how long at most.
const SETTLE_EVERY: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(20)
} else {
    std::time::Duration::from_secs(3)
};
const SETTLE_MAX: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// Hand a torrent to the client held back, have the helper put your copy in place
/// for the files at `reuse`, and have the client check them. Then, apart from this
/// request, wait for the check (see `settle`).
///
/// Once the client has the torrent nothing here fails the request: what went wrong
/// with a file is said beside it, and the torrent is left held back.
async fn send_with_copies(
    s: &Arc<AppState>,
    client: &Transmission,
    id: u64,
    bytes: &[u8],
    meta: &Metainfo,
    unwanted: &[u32],
    reuse: &BTreeSet<u32>,
) -> Result<Value, ApiError> {
    if !s.agent.on() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            agent::Missed::Away.to_string(),
        ));
    }
    // Which copy each file is taken from is looked up again here, never taken from
    // the browser.
    let room = client.room().await?;
    let check = {
        s.store
            .lock()
            .await
            .check(&meta.info_hash, id, Some(&room.folder))?
    };
    let check = check.ok_or_else(|| anyhow::anyhow!("the .torrent file was not kept"))?;
    let mut sources: HashMap<u32, agent::Source> = HashMap::new();
    for idx in reuse {
        let copy = (check.files.iter())
            .find(|f| f.idx == *idx)
            .and_then(|f| f.copy.as_ref())
            .filter(|c| c.usable);
        let Some(copy) = copy else {
            return Err(ApiError(
                StatusCode::CONFLICT,
                format!(
                    "bbt can no longer use your copy of {}. Check again.",
                    meta.files[*idx as usize].path
                ),
            ));
        };
        let (hash, idx_there) = (copy.hash.clone(), copy.idx);
        sources.insert(
            *idx,
            agent::Source {
                hash,
                idx: idx_there,
            },
        );
    }
    let added = client.add(bytes, unwanted, true).await?;
    if added.duplicate {
        return Ok(json!({ "name": added.name, "duplicate": true }));
    }
    let hash = &meta.info_hash;
    // The client's own names for the files: it changes ones some disks can't hold.
    let layout = match client.layout(hash).await {
        Ok(Some(l)) if l.files.len() == meta.files.len() => Ok(l),
        Ok(_) => Err(transmission::Error::Unreadable.to_string()),
        Err(e) => Err(e.to_string()),
    };
    let placed = match layout {
        Err(why) => Err(why),
        Ok(layout) => {
            let (mut work, mut after_copy) = (Vec::new(), false);
            for (idx, file) in meta.files.iter().enumerate() {
                let idx = idx as u32;
                if !file.pad {
                    after_copy = reuse.contains(&idx);
                }
                // Padding after a file is zeros, and shares that file's last piece:
                // made up here, the piece checks out with nothing downloaded.
                if after_copy {
                    work.push(agent::Place {
                        idx,
                        dest: layout.files[idx as usize].name.clone(),
                        size_bytes: file.length,
                        from: sources.get(&idx).cloned(),
                    });
                }
            }
            let place = agent::Work::Place {
                folder: layout.folder,
                files: work,
            };
            match s.agent.run(place, AGENT_WAIT).await {
                Ok(agent::Done::Placed { files }) => Ok(files),
                Ok(agent::Done::Failed { error, .. }) => Err(error),
                Ok(_) => Err(agent::Missed::Silent.to_string()),
                Err(e) => Err(e.to_string()),
            }
        }
    };
    let (mut used, mut failed) = (Vec::new(), Vec::new());
    for idx in reuse {
        let error = match &placed {
            Err(why) => Some(why.clone()),
            Ok(files) => match files.iter().find(|f| f.idx == *idx) {
                Some(file) => file.error.clone(),
                None => Some(agent::Missed::Silent.to_string()),
            },
        };
        match error {
            None => used.push((*idx, sources.remove(idx).expect("looked up above"))),
            Some(error) => failed.push(json!({
                "idx": idx, "path": meta.files[*idx as usize].path, "error": error,
            })),
        }
    }
    let mut starts = false;
    if !used.is_empty() {
        if let Err(e) = client.verify(hash).await {
            eprintln!("use my copy {id}: the client wouldn't check the files: {e}");
        }
        // Held back for the files to be put in place; if the client's own setting
        // is to start what it is given, it starts once they have checked out.
        starts = failed.is_empty() && client.starts_added().await.unwrap_or(false);
        let after = (s.clone(), hash.clone(), meta.piece_length);
        let placed = used.clone();
        tokio::spawn(async move { settle(after.0, after.1, after.2, placed, starts).await });
    }
    Ok(json!({
        "name": added.name,
        "duplicate": false,
        "reused": used.len(),
        "failed": failed,
        "starts": starts,
    }))
}

/// Wait for the client to finish checking the files put in place for torrent `hash`,
/// note the ones it found good (they share their room with your copy: see
/// `catalog`), and, if `start`, start the torrent when all of them are.
///
/// A copy that only matched by size can turn out to be another file. Then the
/// torrent stays held back, so nothing is downloaded that was not asked for.
async fn settle(
    s: Arc<AppState>,
    hash: String,
    piece_length: u64,
    placed: Vec<(u32, agent::Source)>,
    start: bool,
) {
    let Some(client) = &s.transmission else {
        return;
    };
    let until = std::time::Instant::now() + SETTLE_MAX;
    let layout = loop {
        tokio::time::sleep(SETTLE_EVERY).await;
        match client.layout(&hash).await {
            Ok(Some(layout)) if !layout.checking => break layout,
            // Taken out of the client meanwhile.
            Ok(None) => return,
            _ if std::time::Instant::now() > until => return,
            _ => {}
        }
    };
    // A piece at either end can run into the file beside, which may not be there.
    let good = |idx: u32| {
        let file = layout.files.get(idx as usize);
        file.is_some_and(|f| {
            f.have_bytes > 0 && f.size_bytes.saturating_sub(f.have_bytes) <= 2 * piece_length
        })
    };
    let now = chrono::Utc::now().timestamp();
    let mut matched = 0;
    {
        let store = s.store.lock().await;
        for (idx, from) in placed.iter().filter(|(idx, _)| good(*idx)) {
            matched += 1;
            if let Err(e) = store.note_shared(&hash, *idx, (&from.hash, from.idx), now) {
                eprintln!("use my copy {hash}: couldn't note the shared file: {e:#}");
            }
        }
    }
    if matched < placed.len() {
        println!(
            "use my copy {hash}: {} of {} files turned out to differ from your copy; \
             the torrent is held back in the client",
            placed.len() - matched,
            placed.len()
        );
    } else if start && let Err(e) = client.start(&hash).await {
        eprintln!("use my copy {hash}: the client wouldn't start it: {e}");
    }
}

/// Nothing is asked of the helper; the body only has to be JSON (see `CheckBody`).
#[derive(Deserialize)]
struct AgentAsk {}

/// `bbt-server agent` asks for work, and is kept waiting until there is some.
async fn agent_next(
    State(s): State<Arc<AppState>>,
    Json(AgentAsk {}): Json<AgentAsk>,
) -> Json<Value> {
    Json(json!({ "job": s.agent.next(agent::HOLD).await }))
}

/// `bbt-server agent` says how a job went.
async fn agent_done(
    State(s): State<Arc<AppState>>,
    Json(outcome): Json<agent::Outcome>,
) -> Json<Value> {
    Json(json!({ "heard": s.agent.done(outcome) }))
}

/// `bbt-server agent` says it is still at a job, and how far it has read.
async fn agent_beat(State(s): State<Arc<AppState>>, Json(beat): Json<agent::Beat>) -> Json<Value> {
    let heard = s.agent.beat(&beat);
    Json(json!({ "heard": heard, "stop": s.agent.stops(beat.id) }))
}

const HELPER_AWAY: &str = "bbt's helper isn't running. Start it on the Disks page, or on the Mac \
                           that has Transmission (bbt-server agent).";
const NOT_SET_UP: &str = "bbt can't start its helper yet. Once, on the Mac that has Transmission, \
                          run bbt-server agent --install.";
const NOT_PICKED_UP: &str = "bbt asked the Mac to start its helper, and the Mac didn't. Check that \
                             you are logged in there. If you are, set it up again with \
                             bbt-server agent --install.";
/// How long a look at the disks may take.
const SCAN_WAIT: std::time::Duration = std::time::Duration::from_secs(180);

impl AppState {
    /// What the pages need to know of the helper: whether it is there, and if not,
    /// whether a button can start it, or already has.
    fn helper(&self) -> Value {
        let on = self.agent.on();
        json!({
            "on": on,
            "can_start": self.starter.ready(),
            "starting": !on && self.starter.starting(),
        })
    }
}

/// How the helper is, and what it said last if it is not there.
async fn agent_state(State(s): State<Arc<AppState>>) -> Json<Value> {
    let mut v = s.helper();
    if v["on"] == false && v["starting"] == false {
        v["said"] = json!(s.starter.last_words());
    }
    Json(v)
}

/// Ask the Mac to start the helper, and wait until it has taken that up. The helper
/// itself is there later, once it is built and has looked at the disks.
async fn agent_start(
    State(s): State<Arc<AppState>>,
    Json(AgentAsk {}): Json<AgentAsk>,
) -> ApiResult<Value> {
    if !s.agent.on() && !s.starter.starting() {
        if !s.starter.ready() {
            return Err(ApiError(StatusCode::CONFLICT, NOT_SET_UP.into()));
        }
        s.starter.ask().map_err(|e| anyhow::anyhow!(e))?;
    }
    // On its own, so a page that is closed meanwhile leaves no request behind.
    let waiting = s.clone();
    let taken = tokio::spawn(async move {
        let until = std::time::Instant::now() + starter::PICK_UP;
        while waiting.starter.asked() {
            if std::time::Instant::now() >= until {
                waiting.starter.withdraw();
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        true
    });
    if !taken.await.unwrap_or(false) {
        return Err(ApiError(StatusCode::GATEWAY_TIMEOUT, NOT_PICKED_UP.into()));
    }
    Ok(agent_state(State(s)).await)
}

/// Have the helper look at the disks again, and wait for what it found.
async fn agent_scan(
    State(s): State<Arc<AppState>>,
    Json(AgentAsk {}): Json<AgentAsk>,
) -> ApiResult<Value> {
    if !s.agent.on() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            HELPER_AWAY.into(),
        ));
    }
    match s.agent.run(agent::Work::Scan, SCAN_WAIT).await {
        Ok(agent::Done::Ok) => Ok(Json(json!({ "scanned": true }))),
        Ok(agent::Done::Failed { error, .. }) => Err(ApiError(
            StatusCode::BAD_GATEWAY,
            format!("bbt's helper could not look at the disks: {error}."),
        )),
        _ => Err(ApiError(
            StatusCode::GATEWAY_TIMEOUT,
            "bbt's helper took the work and never said how it went.".into(),
        )),
    }
}

/// The files held twice, and what the client says of their torrents now.
async fn held_twice(s: &AppState) -> Result<(Vec<dedup::Group>, Value, Value), ApiError> {
    let (dups, volumes) = {
        let store = s.store.lock().await;
        (store.duplicates()?, store.catalog()?.volumes)
    };
    let mut hashes: Vec<String> = (dups.groups.iter())
        .flat_map(|g| g.files.iter().map(|f| f.hash.clone()))
        .collect();
    hashes.sort_unstable();
    hashes.dedup();
    let (client, doings) = match &s.transmission {
        None => (json!({ "on": false }), None),
        Some(client) => match tokio::time::timeout(CLIENT_WAIT, client.doings(&hashes)).await {
            Ok(Ok(doings)) => (json!({ "on": true }), Some(doings)),
            Ok(Err(e)) => (json!({ "on": true, "error": e.to_string() }), None),
            Err(_) => {
                let e = transmission::Error::Unreachable.to_string();
                (json!({ "on": true, "error": e }), None)
            }
        },
    };
    let totals = json!({
        "group_count": dups.group_count,
        "extra_bytes": dups.extra_bytes,
        "proved_bytes": dups.proved_bytes,
    });
    Ok((
        dedup::plan(&dups, &volumes, doings.as_deref()),
        client,
        totals,
    ))
}

/// The files held twice, what bbt may do with each, and how the run in hand (or the
/// last one) is going.
async fn dedup_page(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let (groups, client, mut v) = held_twice(&s).await?;
    v["groups"] = serde_json::to_value(groups).map_err(|e| anyhow::anyhow!(e))?;
    v["transmission"] = client;
    v["agent"] = s.helper();
    v["run"] = serde_json::to_value(s.dedup.status()).map_err(|e| anyhow::anyhow!(e))?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct DedupBody {
    /// Removed copies go to the Trash. False: they are deleted for good.
    #[serde(default = "yes")]
    trash: bool,
    items: Vec<dedup::Item>,
}

fn yes() -> bool {
    true
}

/// Free the room of the chosen files held twice, apart from this request.
async fn dedup_start(
    State(s): State<Arc<AppState>>,
    Json(body): Json<DedupBody>,
) -> ApiResult<Value> {
    if s.transmission.is_none() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "Transmission's address is not set (TRANSMISSION_RPC_URL in .env).".into(),
        ));
    }
    if !s.agent.on() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            HELPER_AWAY.into(),
        ));
    }
    let (groups, client, _) = held_twice(&s).await?;
    if let Some(why) = client["error"].as_str() {
        return Err(ApiError(StatusCode::BAD_GATEWAY, why.to_string()));
    }
    let steps =
        dedup::steps(&groups, &body.items).map_err(|why| ApiError(StatusCode::CONFLICT, why))?;
    let now = chrono::Utc::now().timestamp();
    if s.moves.running() || !s.dedup.begin(steps, body.trash, now) {
        return Err(ApiError(StatusCode::CONFLICT, BUSY.into()));
    }
    tokio::spawn(dedup::run(s.clone()));
    Ok(Json(json!({ "run": s.dedup.status() })))
}

/// Stop after the pair in hand.
async fn dedup_stop(
    State(s): State<Arc<AppState>>,
    Json(AgentAsk {}): Json<AgentAsk>,
) -> Json<Value> {
    Json(json!({ "stopping": s.dedup.stop() }))
}

const BUSY: &str = "bbt is already working on your files. Wait for it to finish.";

/// The catalog, and what the client says of every torrent in it that it has.
async fn movable(
    s: &AppState,
    client: &Transmission,
) -> Result<
    (
        crate::catalog::Catalog,
        Result<Vec<transmission::Doing>, String>,
    ),
    ApiError,
> {
    let catalog = s.store.lock().await.catalog()?;
    let hashes: Vec<String> = (catalog.held.iter().filter(|h| h.in_client))
        .map(|h| h.hash.clone())
        .collect();
    let doings = match tokio::time::timeout(CLIENT_WAIT, client.doings(&hashes)).await {
        Ok(Ok(doings)) => Ok(doings),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(transmission::Error::Unreachable.to_string()),
    };
    Ok((catalog, doings))
}

/// What can be moved now, and how the run in hand (or the last one) is going. While
/// one is going it is asked for every second, and leaves the torrents out.
async fn moves_page(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let mut v = json!({
        "agent": s.helper(),
        "transmission": { "on": s.transmission.is_some() },
        "run": s.moves.status(),
    });
    if s.moves.running() {
        return Ok(Json(v));
    }
    let Some(client) = &s.transmission else {
        return Ok(Json(v));
    };
    let (catalog, doings) = movable(&s, client).await?;
    if let Err(e) = &doings {
        v["transmission"]["error"] = json!(e);
    }
    let doings = doings.ok();
    let one = |h: &crate::catalog::Held| {
        let doing = doings.iter().flatten().find(|d| d.hash == h.hash);
        let why = moves::why(h, &catalog.volumes, doings.as_deref());
        (
            h.hash.clone(),
            json!({ "doing": doing.map(|d| d.doing), "why": why }),
        )
    };
    v["torrents"] = Value::Object(catalog.held.iter().map(one).collect());
    Ok(Json(v))
}

#[derive(Deserialize)]
struct MovesBody {
    hashes: Vec<String>,
    volume_id: i64,
    /// From the top of the drive, starting with a slash.
    folder: String,
    /// Originals go to the Trash. False: they are deleted once the copy is checked.
    #[serde(default)]
    trash: bool,
}

/// Move the chosen torrents, apart from this request.
async fn moves_start(
    State(s): State<Arc<AppState>>,
    Json(body): Json<MovesBody>,
) -> ApiResult<Value> {
    let Some(client) = &s.transmission else {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "Transmission's address is not set (TRANSMISSION_RPC_URL in .env).".into(),
        ));
    };
    if !s.agent.on() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            HELPER_AWAY.into(),
        ));
    }
    let (catalog, doings) = movable(&s, client).await?;
    let doings = doings.map_err(|why| ApiError(StatusCode::BAD_GATEWAY, why))?;
    let (to, steps) = moves::steps(
        &catalog,
        &doings,
        &body.hashes,
        body.volume_id,
        &body.folder,
    )
    .map_err(|why| ApiError(StatusCode::CONFLICT, why))?;
    let now = chrono::Utc::now().timestamp();
    let busy = s.dedup.status().is_some_and(|run| run.running);
    if busy || !s.moves.begin(to, steps, body.trash, now) {
        return Err(ApiError(StatusCode::CONFLICT, BUSY.into()));
    }
    tokio::spawn(moves::run(s.clone()));
    Ok(Json(json!({ "run": s.moves.status() })))
}

#[derive(Deserialize)]
struct MovesStop {
    /// Give up the copy in hand too, instead of finishing it.
    #[serde(default)]
    now: bool,
}

async fn moves_stop(State(s): State<Arc<AppState>>, Json(body): Json<MovesStop>) -> Json<Value> {
    Json(json!({ "stopping": s.moves.stop(body.now) }))
}

/// The .torrent file kept by the check, for the browser to save: the way round a
/// torrent client that isn't answering. No tracker request.
async fn kept_file(
    State(s): State<Arc<AppState>>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let Some((bytes, _)) = kept_torrent(&s, id).await? else {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "bbt has no .torrent file kept for this".into(),
        ));
    };
    torrent_response(&s, id, bytes).await
}

async fn fetch_torrent_file(
    run: &DownloadRun<'_>,
    path: &str,
) -> tracker::Result<tracker::Download> {
    let step = {
        let mut turn = run.turn("start").await;
        turn.client().start_download(path).await?
    };
    match step {
        tracker::DownloadStep::File(file) => Ok(file),
        tracker::DownloadStep::Wait(pending) => {
            // The client is free during the countdown, for other downloads and for
            // details reads. List reading waits until this download is done.
            run.countdown(pending.wait()).await;
            let mut turn = run.turn("finish").await;
            turn.client().finish_download(&pending).await
        }
    }
}

/// A .torrent file or a scan report can be far bigger than the other requests.
const CATALOG_BODY_MAX: usize = 64 << 20;
const TORRENT_TYPE: &str = "application/x-bittorrent";

/// Save a .torrent file next to the database and add it to the catalog. The file
/// goes first, so every torrent in the catalog has one. Returns whether it is new.
async fn keep_torrent_file(
    s: &AppState,
    meta: &Metainfo,
    bytes: &[u8],
    torrent_id: Option<u64>,
) -> anyhow::Result<bool> {
    let file = s.torrents_dir.join(format!("{}.torrent", meta.info_hash));
    if !tokio::fs::try_exists(&file).await.unwrap_or(false) {
        tokio::fs::create_dir_all(&s.torrents_dir).await?;
        // Under another name until it is whole.
        let part = file.with_extension("part");
        tokio::fs::write(&part, bytes).await?;
        tokio::fs::rename(&part, &file).await?;
    }
    let now = chrono::Utc::now().timestamp();
    s.store.lock().await.keep_torrent(meta, torrent_id, now)
}

/// The drives, every torrent in the catalog, and files held twice.
async fn catalog(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    let store = s.store.lock().await;
    let mut v = serde_json::to_value(store.catalog()?).map_err(|e| anyhow::anyhow!(e))?;
    v["duplicates"] = serde_json::to_value(store.duplicates()?).map_err(|e| anyhow::anyhow!(e))?;
    Ok(Json(v))
}

/// Forget what scans found. Nothing on any disk is touched, nor the kept .torrent files.
async fn catalog_forget(
    State(s): State<Arc<AppState>>,
    Json(AgentAsk {}): Json<AgentAsk>,
) -> ApiResult<Value> {
    if s.moves.running() || s.dedup.status().is_some_and(|run| run.running) {
        return Err(ApiError(StatusCode::CONFLICT, BUSY.into()));
    }
    let forgotten = s.store.lock().await.forget_scans()?;
    Ok(Json(json!({ "forgotten": forgotten })))
}

/// The torrents bbt already holds the .torrent file of, so a scan sends only new ones.
async fn catalog_known(State(s): State<Arc<AppState>>) -> ApiResult<Value> {
    Ok(Json(
        json!({ "hashes": s.store.lock().await.held_hashes()? }),
    ))
}

/// Take a .torrent file from a scan. Only when sent as one: a web page open in the
/// browser can't post this type to bbt without asking first, and bbt never says yes.
async fn catalog_keep(
    State(s): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Value> {
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        != Some(TORRENT_TYPE)
    {
        return Err(ApiError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("send the file as {TORRENT_TYPE}"),
        ));
    }
    let meta = metainfo::parse(&body).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let new = keep_torrent_file(&s, &meta, &body, None).await?;
    Ok(Json(json!({ "hash": meta.info_hash, "new": new })))
}

/// Take in what `bbt-server scan` found on the disks.
async fn catalog_scan(
    State(s): State<Arc<AppState>>,
    Json(report): Json<Report>,
) -> ApiResult<Applied> {
    let now = chrono::Utc::now().timestamp();
    let applied = s.store.lock().await.apply_report(&report, now)?;
    // The helper has just read the client's records: a good moment to see that the
    // client still leaves out what bbt removed.
    dedup::keep_unwanted(&s, now, &mut dedup::Steady::new()).await;
    Ok(Json(applied))
}

/// What waits and what runs at this moment: tracker requests, downloads, and how
/// many pictures are being read from their hosts. Torrent ids only.
async fn now_summary(State(s): State<Arc<AppState>>) -> Json<Value> {
    let mut now = s.tracker.now();
    now["images_fetching"] = json!(s.images.fetching());
    Json(now)
}

/// The timing log in short: what to look at when something was slow (see `perf`).
async fn perf_summary(State(s): State<Arc<AppState>>) -> Json<Value> {
    Json(s.perf.summary(chrono::Utc::now().timestamp()))
}

/// The browser sends a few timings at a time.
const MAX_PERF_EVENTS: usize = 50;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PerfBody {
    events: Vec<perf::Seen>,
}

/// Timings only the browser can measure, for the same log: Download clicks and slow
/// pictures. Numbers only (see `perf::Seen`), so nothing else can be written.
async fn perf_report(
    State(s): State<Arc<AppState>>,
    Json(body): Json<PerfBody>,
) -> ApiResult<Value> {
    if body.events.len() > MAX_PERF_EVENTS {
        return Err(ApiError::bad_request("too many events at once"));
    }
    let logged = body.events.len();
    for event in body.events {
        s.perf.record(perf::Event::Browser(event));
    }
    Ok(Json(json!({ "logged": logged })))
}

/// The last page a download got instead of a file, saved next to the database.
const UNEXPECTED_PAGE_FILE: &str = "last-unexpected-page.html";

/// The UI shows one plain sentence for every odd answer, so write the real one to the
/// log and keep the page: finding the cause then needs no further tracker request.
fn keep_unexpected_page(s: &AppState, id: u64, e: &tracker::Error) {
    eprintln!(
        "download {id} failed: {}",
        tracker::hide_link_values(&e.to_string())
    );
    if let tracker::Error::Unexpected {
        page: Some(page), ..
    } = e
    {
        let file = std::path::Path::new(&s.db_path).with_file_name(UNEXPECTED_PAGE_FILE);
        match std::fs::write(&file, page) {
            Ok(()) => eprintln!("download {id}: page saved as {}", file.display()),
            Err(err) => eprintln!("download {id}: couldn't save the page: {err}"),
        }
    }
}

/// RFC 5987 encoding for `filename*`.
fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::PageSource;
    use crate::tracker::Client;
    use axum::body::Body;
    use axum::http::Request;
    use axum::response::Html;
    use bbt_domain::ListedTorrent;
    use chrono::{TimeZone, Utc};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    /// Tests ask a tracker on this machine, so they need not space their requests.
    const NO_GAPS: Gaps = Gaps {
        download: std::time::Duration::ZERO,
        other: std::time::Duration::ZERO,
    };

    fn torrent(id: u64, at: i64) -> ListedTorrent {
        ListedTorrent {
            id,
            hash_id: id,
            category: 3,
            title: format!("Sample {id}"),
            poster_url: None,
            preview_url: None,
            uploaded_at: Utc.timestamp_opt(at, 0).unwrap(),
            size_bytes: 1,
            files: 1,
            snatched: 0,
            seeders: 0,
            leechers: 0,
            free: None,
            multiplier: None,
            uploader_id: None,
            uploader: None,
            sticky: false,
        }
    }

    async fn app() -> (Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let state = AppState::new(path.to_str().unwrap(), None).unwrap();
        state
            .store
            .lock()
            .await
            .upsert_torrents(&[torrent(1, 100), torrent(2, 200)], 300)
            .unwrap();
        (router(state), dir)
    }

    #[tokio::test]
    async fn an_unchanged_ui_is_not_sent_again() {
        let (app, _dir) = app().await;
        let get = |uri: &str, tag: Option<HeaderValue>| {
            let mut req = Request::builder().uri(uri);
            if let Some(tag) = tag {
                req = req.header(header::IF_NONE_MATCH, tag);
            }
            app.clone().oneshot(req.body(Body::empty()).unwrap())
        };
        for uri in ["/", "/app.js", "/style.css"] {
            let first = get(uri, None).await.unwrap();
            assert_eq!(first.status(), StatusCode::OK);
            assert_eq!(first.headers()[header::CACHE_CONTROL], "no-cache");
            let tag = first.headers()[header::ETAG].clone();
            assert_eq!(
                get(uri, Some(tag)).await.unwrap().status(),
                StatusCode::NOT_MODIFIED
            );
            let old = HeaderValue::from_static("\"0123\"");
            assert_eq!(get(uri, Some(old)).await.unwrap().status(), StatusCode::OK);
        }
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn ids(v: &Value) -> Vec<u64> {
        v["torrents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_u64().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn lists_marks_and_undoes() {
        let (app, _dir) = app().await;
        let (st, v) = call(&app, "GET", "/api/torrents", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(ids(&v), [2, 1]);

        let (st, v) = call(
            &app,
            "POST",
            "/api/marks",
            Some(json!({"ids": [2], "mark": "view_later"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["previous"], json!([{"id": 2, "mark": null}]));

        let (_, v) = call(&app, "GET", "/api/torrents?view=view_later", None).await;
        assert_eq!(ids(&v), [2]);
        assert_eq!(v["torrents"][0]["mark"], "view_later");

        let (_, v) = call(&app, "GET", "/api/summary", None).await;
        assert_eq!(v["counts"]["new"], 1);
        assert_eq!(v["counts"]["view_later"], 1);

        call(
            &app,
            "POST",
            "/api/marks",
            Some(json!({"ids": [2], "mark": null})),
        )
        .await;
        let (_, v) = call(&app, "GET", "/api/torrents?from=150", None).await;
        assert_eq!(ids(&v), [2]);
    }

    #[tokio::test]
    async fn refresh_needs_a_known_torrent_and_waits_a_minute() {
        let (app, dir) = app().await;
        let (st, _) = call(&app, "POST", "/api/torrents/9/refresh", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        // Counts from long ago: it would read the tracker, which tests have turned off.
        let (st, _) = call(&app, "POST", "/api/torrents/1/refresh", None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let c = bbt_domain::Counts {
            seeders: 4,
            leechers: 2,
            snatched: 7,
        };
        store
            .save_counts(1, &c, chrono::Utc::now().timestamp())
            .unwrap();
        let (st, v) = call(&app, "POST", "/api/torrents/1/refresh", None).await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(v["error"], "Counts were updated under a minute ago.");
        let (_, v) = call(&app, "GET", "/api/torrents?view=all", None).await;
        let t = &v["torrents"].as_array().unwrap()[1];
        assert_eq!(
            (t["seeders"].clone(), t["snatched"].clone()),
            (json!(4), json!(7))
        );
    }

    #[tokio::test]
    async fn keeps_mark_history() {
        let (app, _dir) = app().await;
        for mark in [json!("viewed"), json!(null), json!("viewed")] {
            call(
                &app,
                "POST",
                "/api/marks",
                Some(json!({"ids": [1], "mark": mark})),
            )
            .await;
        }
        let (st, v) = call(&app, "GET", "/api/torrents/1/history", None).await;
        assert_eq!(st, StatusCode::OK);
        let marks: Vec<&Value> = v["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| &c["mark"])
            .collect();
        assert_eq!(marks, [&json!("viewed"), &json!(null), &json!("viewed")]);
    }

    #[tokio::test]
    async fn counts_todays_sorting() {
        let (app, _dir) = app().await;
        call(
            &app,
            "POST",
            "/api/marks",
            Some(json!({"ids": [1, 2], "mark": "viewed"})),
        )
        .await;
        let (st, v) = call(&app, "GET", "/api/activity?offset=25200", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["days"], json!([{"day": v["today"], "n": 2}]));
        let (st, _) = call(&app, "GET", "/api/activity?offset=90000", None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn serves_the_home_screen_icon_and_manifest() {
        let (app, _dir) = app().await;
        let (st, v) = call(&app, "GET", "/manifest.webmanifest", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["display"], "standalone");
        for icon in v["icons"].as_array().unwrap() {
            let res = app
                .clone()
                .oneshot(
                    Request::get(icon["src"].as_str().unwrap())
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(
                res.headers()[header::CONTENT_TYPE],
                icon["type"].as_str().unwrap()
            );
        }
    }

    #[tokio::test]
    async fn rejects_bad_input() {
        let (app, _dir) = app().await;
        let (st, v) = call(&app, "GET", "/api/torrents?view=bogus", None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "unknown view \"bogus\"");
        let (st, _) = call(&app, "GET", "/api/torrents?cats=3,x", None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, _) = call(
            &app,
            "POST",
            "/api/marks",
            Some(json!({"ids": [1], "mark": "eaten"})),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        let (st, _) = call(
            &app,
            "POST",
            "/api/marks",
            Some(json!({"ids": [], "mark": null})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn rates_and_validates() {
        let (app, _dir) = app().await;
        let (st, v) = call(
            &app,
            "POST",
            "/api/ratings",
            Some(json!({"ids": [1], "stars": 5})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["previous"], json!([{"id": 1, "stars": null}]));
        let (_, v) = call(&app, "GET", "/api/torrents?sort=rating", None).await;
        assert_eq!(v["torrents"][0]["id"], 1);
        assert_eq!(v["torrents"][0]["rating"], 5);
        let (st, _) = call(
            &app,
            "POST",
            "/api/ratings",
            Some(json!({"ids": [1], "stars": 6})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, _) = call(
            &app,
            "POST",
            "/api/ratings",
            Some(json!({"ids": [1], "stars": null})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }

    #[tokio::test]
    async fn saves_prefs() {
        let (app, _dir) = app().await;
        let (_, v) = call(&app, "GET", "/api/prefs", None).await;
        assert_eq!(v, json!({"categories": null}));
        let body = json!({"categories": [3, 5]});
        let (st, _) = call(&app, "PUT", "/api/prefs", Some(body.clone())).await;
        assert_eq!(st, StatusCode::OK);
        let (_, v) = call(&app, "GET", "/api/prefs", None).await;
        assert_eq!(v, body);
    }

    #[tokio::test]
    async fn visit_returns_previous_time() {
        let (app, _dir) = app().await;
        let (_, v) = call(&app, "POST", "/api/visit", None).await;
        assert_eq!(v["previous"], Value::Null);
        let (_, v) = call(&app, "POST", "/api/visit", None).await;
        assert!(v["previous"].as_i64().unwrap() > 1_700_000_000);
    }

    #[tokio::test]
    async fn serves_cached_details_without_touching_tracker() {
        let (app, dir) = app().await;
        let store = Store::open(dir.path().join("t.db")).unwrap();
        store
            .save_images(1, &["https://a/1.jpg".into()], 5)
            .unwrap();
        let (st, v) = call(&app, "GET", "/api/torrents/1/details", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v, json!({"images": ["https://a/1.jpg"], "cached": true}));

        let (st, v) = call(&app, "GET", "/api/torrents/1/details?saved=true", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["images"], json!(["https://a/1.jpg"]));
        let many = json!({ "ids": [2, 1, 9] });
        let (st, all) = call(&app, "POST", "/api/details/saved", Some(many)).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            all,
            json!({ "images": { "1": v["images"] } }),
            "only what is saved"
        );
        let (st, v) = call(&app, "GET", "/api/torrents/2/details?saved=true", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v, json!({"images": null, "cached": false}));

        let (st, _) = call(&app, "GET", "/api/torrents/2/details", None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let (st, _) = call(&app, "GET", "/api/torrents/2/download", None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn serves_saved_images_for_the_browser_to_keep() {
        let (app, dir) = app().await;
        let url = "https://images.example/p.png";
        let name: String = sha2::Sha256::digest(url.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        std::fs::write(dir.path().join("images").join(name), b"\x89PNG\r\n").unwrap();
        let req = Request::get(format!("/img?u={}", percent_encode(url)))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png");
        assert!(
            resp.headers()[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("immutable")
        );

        let (st, _) = call(&app, "GET", "/img?u=file%3A%2F%2F%2Fetc%2Fpasswd", None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        // Not something this machine may fetch: the browser is sent to the host itself.
        let req = Request::get("/img?u=http%3A%2F%2F127.0.0.1%2Fa.png")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(resp.headers()[header::LOCATION], "http://127.0.0.1/a.png");
    }

    #[tokio::test]
    async fn serves_the_ui() {
        let (app, _dir) = app().await;
        for path in ["/", "/style.css", "/app.js"] {
            let req = Request::builder().uri(path).body(Body::empty()).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-cache", "{path}");
        }
    }

    #[test]
    fn encodes_filenames() {
        assert_eq!(percent_encode("A b/ไ"), "A%20b%2F%E0%B9%84");
    }

    #[tokio::test]
    async fn older_disabled_without_config() {
        let (app, _dir) = app().await;
        let (st, _) = call(&app, "POST", "/api/older", None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn top_disabled_without_config() {
        let (app, _dir) = app().await;
        let (status, _) = call(&app, "POST", "/api/top", None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let (status, body) = call(&app, "GET", "/api/torrents?view=top", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["torrents"], json!([]));
    }

    #[tokio::test]
    async fn sync_disabled_without_config() {
        let (app, _dir) = app().await;
        let (st, _) = call(&app, "POST", "/api/sync", None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let (st, v) = call(&app, "GET", "/api/sync", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["running"], false);
        assert_eq!(v["max_pages"], 12);
    }

    #[tokio::test]
    async fn concurrent_downloads_overlap_countdown_gates() {
        use axum::http::HeaderMap;
        use std::collections::HashMap;
        use std::sync::Mutex as StdMutex;
        use std::time::Duration;

        // Torrent 2 comes as a real .torrent file, torrent 1 as bytes bbt can't read.
        fn file_for(id: &str) -> Vec<u8> {
            match id {
                "2" => metainfo::testing::torrent("two.mkv", &[], 1),
                _ => format!("torrent-{id}").into_bytes(),
            }
        }

        let seen: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let tracker_app = Router::new()
            .route(
                "/details.php",
                get({
                    let seen = seen.clone();
                    move |Query(q): Query<HashMap<String, String>>| {
                        let id = q["id"].clone();
                        seen.lock().unwrap().push(format!("details:{id}"));
                        async move {
                            Html(format!(
                                r#"<a href="download.php?id={id}">{id}.torrent</a>"#
                            ))
                        }
                    }
                }),
            )
            .route(
                "/download.php",
                get({
                    let seen = seen.clone();
                    move |Query(q): Query<HashMap<String, String>>| {
                        let id = q["id"].clone();
                        seen.lock().unwrap().push(format!("gate:{id}"));
                        async move {
                            Html(format!(
                                r#"<html><body><a id="download-button" href="/getfile.php?id={id}">wait</a><script>var s=1;</script></body></html>"#
                            ))
                        }
                    }
                }),
            )
            .route(
                "/getfile.php",
                get({
                    let seen = seen.clone();
                    move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                        let id = q["id"].clone();
                        let referer = headers
                            .get(header::REFERER)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        assert!(
                            referer.ends_with(&format!("/download.php?id={id}")),
                            "unexpected referer: {referer}"
                        );
                        seen.lock().unwrap().push(format!("file:{id}"));
                        async move {
                            (
                                [(header::CONTENT_TYPE, "application/x-bittorrent")],
                                file_for(&id),
                            )
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, tracker_app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("t.db");
        let base_url = format!("http://{addr}");
        let cfg = Config {
            db_path: db_path.to_str().unwrap().into(),
            base_url: base_url.clone(),
            creds: tracker::Credentials {
                username: "u".into(),
                password: "p".into(),
            },
            site: tracker::Site::default(),
            device_id: Some("dev".into()),
            image_cache_mb: config::DEFAULT_IMAGE_CACHE_MB,
            refresh: crate::refresh::Settings::off(),
            hosts: vec!["bbt.home".into()],
        };
        let state = AppState::with_gaps(db_path.to_str().unwrap(), Some(cfg), NO_GAPS).unwrap();
        state
            .store
            .lock()
            .await
            .upsert_torrents(&[torrent(1, 100), torrent(2, 200)], 300)
            .unwrap();
        *state.tracker.peek().await =
            Some(Client::new(&base_url, "did", "dev", Some("uid=1"), Duration::ZERO).unwrap());
        let app = router(state);

        let fetch = |id: u64| {
            let app = app.clone();
            async move {
                let req = Request::get(format!("/api/torrents/{id}/download"))
                    .body(Body::empty())
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let ct = resp.headers()[header::CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .to_string();
                let body = resp.into_body().collect().await.unwrap().to_bytes();
                (status, ct, body)
            }
        };

        let ((st1, ct1, b1), (st2, ct2, b2)) = tokio::join!(fetch(1), fetch(2));
        server.abort();

        assert_eq!(st1, StatusCode::OK);
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(ct1, "application/x-bittorrent");
        assert_eq!(ct2, "application/x-bittorrent");
        assert_eq!(&b1[..], b"torrent-1");
        assert_eq!(&b2[..], &file_for("2")[..]);

        // The real one is now in the catalog as torrent 2, with its file kept; the
        // unreadable one was passed on and nothing more.
        let (_, v) = call(&app, "GET", "/api/catalog", None).await;
        let held = v["held"].as_array().unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(
            (held[0]["name"].as_str(), held[0]["torrent_id"].as_u64()),
            (Some("two.mkv"), Some(2))
        );
        let kept = dir
            .path()
            .join("torrents")
            .join(format!("{}.torrent", held[0]["hash"].as_str().unwrap()));
        assert_eq!(std::fs::read(kept).unwrap(), file_for("2"));

        // Both countdown gates must be fetched before either final file request,
        // proving the tracker lock was released during the countdown wait.
        let log = seen.lock().unwrap();
        let last_gate = log.iter().rposition(|e| e.starts_with("gate:")).unwrap();
        let first_file = log.iter().position(|e| e.starts_with("file:")).unwrap();
        assert!(
            last_gate < first_file,
            "expected both gates before either file fetch, got: {log:?}"
        );
    }

    #[tokio::test]
    async fn unexpected_download_page_is_kept_for_diagnosis() {
        use std::time::Duration;

        const PAGE: &str = "<html><head><title>Error</title></head><body>Daily limit</body></html>";
        let tracker_app = Router::new()
            .route(
                "/details.php",
                get(|| async { Html(r#"<a href="download.php?id=1&amp;token=secret">x</a>"#) }),
            )
            .route("/download.php", get(|| async { Html(PAGE) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, tracker_app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("t.db");
        let cfg = Config {
            db_path: db_path.to_str().unwrap().into(),
            base_url: base_url.clone(),
            creds: tracker::Credentials {
                username: "u".into(),
                password: "p".into(),
            },
            site: tracker::Site::default(),
            device_id: Some("dev".into()),
            image_cache_mb: config::DEFAULT_IMAGE_CACHE_MB,
            refresh: crate::refresh::Settings::off(),
            hosts: vec!["bbt.home".into()],
        };
        let state = AppState::with_gaps(db_path.to_str().unwrap(), Some(cfg), NO_GAPS).unwrap();
        state
            .store
            .lock()
            .await
            .upsert_torrents(&[torrent(1, 100)], 300)
            .unwrap();
        *state.tracker.peek().await =
            Some(Client::new(&base_url, "did", "dev", Some("uid=1"), Duration::ZERO).unwrap());

        let req = Request::get("/api/torrents/1/download")
            .body(Body::empty())
            .unwrap();
        let resp = router(state).oneshot(req).await.unwrap();
        server.abort();

        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let kept = std::fs::read_to_string(dir.path().join(UNEXPECTED_PAGE_FILE)).unwrap();
        assert_eq!(kept, PAGE);
    }

    /// A stand-in tracker on a local port: a details page with a signed download
    /// link, the countdown page (one second), the file, and a list page. `seen` is
    /// what it was asked, in order.
    struct FakeTracker {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        state: Arc<AppState>,
        dir: tempfile::TempDir,
        server: tokio::task::JoinHandle<()>,
    }

    impl FakeTracker {
        async fn start() -> Self {
            use std::collections::HashMap;
            type Q = Query<HashMap<String, String>>;
            let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
            let note = |seen: &Arc<std::sync::Mutex<Vec<String>>>, what: String| {
                seen.lock().unwrap().push(what)
            };
            let tracker_app = Router::new()
                .route(
                    "/details.php",
                    get({
                        let seen = seen.clone();
                        move |Query(q): Q| {
                            let id = q["id"].clone();
                            note(&seen, format!("details:{id}"));
                            async move {
                                Html(format!(
                                    r#"<a href="download.php?id={id}&amp;token=secret{id}">x</a>"#
                                ))
                            }
                        }
                    }),
                )
                .route(
                    "/download.php",
                    get({
                        let seen = seen.clone();
                        move |Query(q): Q| {
                            let id = q["id"].clone();
                            note(&seen, format!("gate:{id}"));
                            async move {
                                Html(format!(
                                    r#"<html><body><a id="download-button" href="/getfile.php?id={id}&amp;token=secret{id}">wait</a><script>var s=0;</script></body></html>"#
                                ))
                            }
                        }
                    }),
                )
                .route(
                    "/getfile.php",
                    get({
                        let seen = seen.clone();
                        move |Query(q): Q| {
                            let id = q["id"].clone();
                            note(&seen, format!("file:{id}"));
                            async move {
                                // Torrent 2's is a real .torrent file; torrent 1's is not.
                                let file = match id.as_str() {
                                    "2" => metainfo::testing::torrent("Sample 2", &[], 5),
                                    _ => format!("torrent-{id}").into_bytes(),
                                };
                                ([(header::CONTENT_TYPE, "application/x-bittorrent")], file)
                            }
                        }
                    }),
                )
                .route(
                    "/browse.php",
                    get({
                        let seen = seen.clone();
                        move || {
                            note(&seen, "list".into());
                            async { Html("<html><body></body></html>") }
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                axum::serve(listener, tracker_app).await.unwrap();
            });
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("t.db");
            let cfg = Config {
                db_path: db_path.to_str().unwrap().into(),
                base_url: base_url.clone(),
                creds: tracker::Credentials {
                    username: "u".into(),
                    password: "p".into(),
                },
                site: tracker::Site::default(),
                device_id: Some("dev".into()),
                image_cache_mb: config::DEFAULT_IMAGE_CACHE_MB,
                refresh: crate::refresh::Settings::off(),
                hosts: vec!["bbt.home".into()],
            };
            let state = AppState::with_gaps(db_path.to_str().unwrap(), Some(cfg), NO_GAPS).unwrap();
            state
                .store
                .lock()
                .await
                .upsert_torrents(&[torrent(1, 100), torrent(2, 200)], 300)
                .unwrap();
            *state.tracker.peek().await = Some(
                Client::new(
                    &base_url,
                    "did",
                    "dev",
                    Some("uid=1"),
                    std::time::Duration::ZERO,
                )
                .unwrap(),
            );
            Self {
                seen,
                state,
                dir,
                server,
            }
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }

        fn perf_log(&self) -> String {
            std::fs::read_to_string(self.dir.path().join(perf::FILE)).unwrap_or_default()
        }
    }

    impl Drop for FakeTracker {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// The value of `key=` on a log line.
    fn field(line: &str, key: &str) -> Option<u64> {
        line.split(' ')
            .find_map(|w| w.strip_prefix(&format!("{key}=")))
            .and_then(|v| v.parse().ok())
    }

    #[tokio::test]
    async fn list_reading_waits_for_a_download_and_both_are_timed() {
        use std::time::Duration;

        let t = FakeTracker::start().await;
        let cfg = t.state.config.as_ref().unwrap();
        let download = async {
            let req = Request::get("/api/torrents/1/download")
                .body(Body::empty())
                .unwrap();
            let resp = router(t.state.clone()).oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            resp.into_body().collect().await.unwrap().to_bytes()
        };
        // Asked while the download counts down, when the client itself is free.
        let list_page = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            SharedTracker::new(&t.state.tracker, cfg, Kind::Watch, tracker::Site::list_page)
                .fetch_page(0)
                .await
                .unwrap();
        };
        let (file, ()) = tokio::join!(download, list_page);
        assert_eq!(&file[..], b"torrent-1");
        assert_eq!(t.seen(), ["details:1", "gate:1", "file:1", "list"]);

        let log = t.perf_log();
        let lines: Vec<&str> = log.lines().collect();
        let events: Vec<&str> = lines.iter().map(|l| l.split_once(' ').unwrap().1).collect();
        let starts = [
            "request kind=download step=details id=1 queue_ms=",
            "request kind=download step=start id=1 queue_ms=",
            "request kind=download step=finish id=1 queue_ms=",
            "download id=1 total_ms=",
            "request kind=watch queue_ms=",
        ];
        assert_eq!(events.len(), starts.len(), "{log}");
        for (event, start) in events.iter().zip(starts) {
            assert!(event.starts_with(start), "{event}");
        }
        let whole = lines[3];
        assert_eq!(field(whole, "ok"), Some(1));
        assert!(field(whole, "countdown_ms").unwrap() >= 1000, "{whole}");
        assert!(field(whole, "total_ms").unwrap() >= 1000, "{whole}");
        // The list page stood back for the rest of the countdown.
        assert!(field(lines[4], "queue_ms").unwrap() >= 500, "{}", lines[4]);
        // Nothing that could name the tracker or the torrent.
        for secret in [
            "secret",
            "token",
            "http",
            "127.0.0.1",
            "php",
            "Sample",
            "?",
            "/",
        ] {
            assert!(!log.contains(secret), "{secret:?} in the log:\n{log}");
        }
    }

    #[tokio::test]
    async fn a_failed_download_is_logged_as_failed() {
        let t = FakeTracker::start().await;
        // Not in the database: no tracker request is made.
        let req = Request::get("/api/torrents/9/download")
            .body(Body::empty())
            .unwrap();
        let resp = router(t.state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(t.seen().is_empty());
        let log = t.perf_log();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains(" download id=9 "), "{log}");
        assert_eq!(field(log.trim(), "ok"), Some(0));
    }

    #[tokio::test]
    async fn top_takes_the_client_a_page_at_a_time() {
        let t = FakeTracker::start().await;
        let app = router(t.state.clone());
        // The stand-in's list is empty, which the most seeded list never is: the read
        // stops there. What matters is that it went through the queue as a top read.
        let (st, _) = call(&app, "POST", "/api/top", None).await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(t.seen(), ["list"]);
        assert!(t.perf_log().contains(" request kind=top "));
    }

    #[tokio::test]
    async fn the_browser_adds_its_timings_and_nothing_else() {
        let (app, dir) = app().await;
        let (st, v) = call(
            &app,
            "POST",
            "/api/perf",
            Some(json!({"events": [
                {"type": "click", "id": 1, "sent_ms": 4, "first_byte_ms": 7000, "saved_ms": 7010, "ok": true},
                {"type": "image", "ms": 4200, "queued_ms": 3900},
            ]})),
        )
        .await;
        assert_eq!((st, v), (StatusCode::OK, json!({"logged": 2})));
        let read = || std::fs::read_to_string(dir.path().join(perf::FILE)).unwrap();
        let log = read();
        assert!(log.contains(" click id=1 sent_ms=4 first_byte_ms=7000 saved_ms=7010 ok=1\n"));
        assert!(log.contains(" image ms=4200 queued_ms=3900\n"));

        for bad in [
            json!({"events": [{"type": "click", "id": 1, "ok": true, "title": "Sample 1"}]}),
            json!({"events": [{"type": "image", "ms": 4000, "url": "https://example.org/a.jpg"}]}),
            json!({"events": [{"type": "image", "ms": "https://example.org/a.jpg"}]}),
            json!({"events": [{"type": "note", "text": "example.org"}]}),
            json!({"events": [], "from": "example.org"}),
        ] {
            let (st, _) = call(&app, "POST", "/api/perf", Some(bad.clone())).await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        }
        let many: Vec<Value> = (0..=MAX_PERF_EVENTS)
            .map(|_| json!({"type": "image", "ms": 4000}))
            .collect();
        let (st, _) = call(&app, "POST", "/api/perf", Some(json!({ "events": many }))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(read(), log, "a refused report wrote something");

        let (st, v) = call(&app, "GET", "/api/perf", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["lines"], 2);
        assert_eq!(v["by_event"]["click"]["first_byte_ms"]["max"], 7000);
        assert_eq!(v["by_event"]["image"]["n"], 1);
        assert_eq!(v["kept_days"], 3);
    }

    /// A server with no tracker and torrent 1's .torrent file kept, as a download
    /// through bbt leaves it. Returns the file and its info-hash too.
    async fn checked_app(
        files: &[(&[&str], u64)],
        client: Option<Transmission>,
    ) -> (Router, Arc<AppState>, tempfile::TempDir, Vec<u8>, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let state = AppState::build(path.to_str().unwrap(), None, NO_GAPS, client).unwrap();
        let listed = [torrent(1, 100), torrent(2, 200)];
        (state.store.lock().await)
            .upsert_torrents(&listed, 300)
            .unwrap();
        let file = metainfo::testing::torrent("New", files, 0);
        let meta = metainfo::parse(&file).unwrap();
        keep_torrent_file(&state, &meta, &file, Some(1))
            .await
            .unwrap();
        (router(state.clone()), state, dir, file, meta.info_hash)
    }

    const BIG: u64 = 40 << 20;

    #[tokio::test]
    async fn the_check_says_which_files_you_have() {
        let files: [(&[&str], u64); 3] = [
            (&["a.mkv"], BIG),
            (&["b.mkv"], BIG + 5),
            (&["cover.jpg"], 1000),
        ];
        let (app, state, _dir, _, hash) = checked_app(&files, None).await;
        // Two torrents you have: one whose file is `a.mkv` under another name, by
        // its piece hashes, and one with a file of `b.mkv`'s size and other content.
        let old = metainfo::testing::torrent("old.mkv", &[], BIG);
        let other = metainfo::testing::torrent_of("other.mkv", &[], BIG + 5, 1);
        let mut held = Vec::new();
        for file in [&old, &other] {
            let meta = metainfo::parse(file).unwrap();
            keep_torrent_file(&state, &meta, file, None).await.unwrap();
            held.push(meta.info_hash);
        }
        // Their .torrent files alone are no copies: no scan has seen them.
        let (st, v) = call(&app, "POST", "/api/torrents/1/check", Some(json!({}))).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            (&v["hash"], &v["name"], &v["kept"]),
            (&json!(hash), &json!("New"), &json!(true))
        );
        let files = v["files"].as_array().unwrap();
        assert_eq!(files.len(), 3);
        assert!(files.iter().all(|f| f["copy"].is_null()));
        assert_eq!(v["transmission"], json!({ "on": false }));
        assert_eq!(v["scanned_at"], Value::Null);

        let report = json!({
            "volumes": [{"mount": "/Volumes/Archive", "name": "Archive", "connected": true},
                        {"mount": "/Volumes/Away", "name": "Away", "connected": false}],
            "torrents": [
                {"hash": held[0], "mount": "/Volumes/Archive", "path": "/Volumes/Archive/dl/old.mkv",
                 "complete": true, "unfinished": [], "missing": []},
                {"hash": held[1], "mount": "/Volumes/Away", "path": "/Volumes/Away/other.mkv",
                 "complete": true, "unfinished": []}],
        });
        call(&app, "POST", "/api/catalog/scan", Some(report)).await;
        let (_, v) = call(&app, "POST", "/api/torrents/1/check", Some(json!({}))).await;
        assert!(v["scanned_at"].as_i64().is_some());
        let a = &v["files"][0];
        assert_eq!(
            (&a["idx"], &a["path"], &a["small"]),
            (&json!(0), &json!("New/a.mkv"), &json!(false))
        );
        assert_eq!(a["copy"]["proved"], true);
        assert_eq!(a["copy"]["drive"], "Archive");
        assert_eq!(a["copy"]["path"], "/Volumes/Archive/dl/old.mkv");
        assert_eq!(
            (&a["copy"]["connected"], &a["copy"]["in_client"]),
            (&json!(true), &json!(true))
        );
        let b = &v["files"][1];
        assert_eq!(
            (&b["copy"]["proved"], &b["copy"]["connected"]),
            (&json!(false), &json!(false))
        );
        assert_eq!(b["copy"]["torrent"], "other.mkv");
        // The cover is far smaller than the rest, and nothing is known about it.
        assert_eq!(
            (&v["files"][2]["small"], &v["files"][2]["copy"]),
            (&json!(true), &Value::Null)
        );
        assert_eq!((&v["same"], &v["release"]), (&Value::Null, &json!([])));

        // The client stops having finished `old.mkv`: it is no copy any more.
        let report = json!({
            "volumes": [{"mount": "/Volumes/Archive", "name": "Archive", "connected": true}],
            "torrents": [{"hash": held[0], "mount": "/Volumes/Archive", "path": "/Volumes/Archive/dl/old.mkv",
                          "complete": false, "unfinished": [0], "missing": []},
                         {"hash": hash, "mount": "/Volumes/Archive", "path": "/Volumes/Archive/dl/New",
                          "complete": false, "unfinished": [0, 1, 2], "missing": [0, 1, 2]}],
        });
        call(&app, "POST", "/api/catalog/scan", Some(report)).await;
        let (_, v) = call(&app, "POST", "/api/torrents/1/check", Some(json!({}))).await;
        assert_eq!(v["files"][0]["copy"], Value::Null);
        // `other.mkv`'s torrent left the client: its copy was there when last seen.
        assert_eq!(v["files"][1]["copy"]["in_client"], false);
        // And the torrent itself has been seen in the client by now.
        assert_eq!(v["same"]["path"], "/Volumes/Archive/dl/New");
        assert_eq!(
            (&v["same"]["in_client"], &v["same"]["complete"]),
            (&json!(true), &json!(false))
        );

        // Nothing kept for torrent 2, and no tracker to ask.
        let (st, _) = call(&app, "POST", "/api/torrents/2/check", Some(json!({}))).await;
        assert_ne!(st, StatusCode::OK);
    }

    #[tokio::test]
    async fn sends_a_checked_torrent_with_files_left_out() {
        let (fake, client) = transmission::testing::start().await;
        let files: [(&[&str], u64); 4] = [
            (&["a.mkv"], 100),
            (&[".pad", "1"], 28),
            (&["b.mkv"], 100),
            (&["c.nfo"], 5),
        ];
        let (app, _state, _dir, file, hash) = checked_app(&files, Some(client)).await;
        let (_, v) = call(&app, "POST", "/api/torrents/1/check", Some(json!({}))).await;
        // Padding is not a file to choose.
        assert_eq!(v["files"].as_array().unwrap().len(), 3);
        assert_eq!(
            v["transmission"],
            json!({ "on": true, "has": null, "room": { "folder": "/dl", "free_bytes": 5000 } })
        );
        // The torrent and the room are asked for side by side, in either order.
        let mut asked = fake.methods();
        asked.sort();
        assert_eq!(asked, ["free-space", "session-get", "torrent-get"]);

        let send = |skip: Value, hash: &str| {
            let body = json!({ "hash": hash, "skip": skip });
            let app = app.clone();
            async move { call(&app, "POST", "/api/torrents/1/send", Some(body)).await }
        };
        let (st, v) = send(json!([0]), &hash).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(
            v,
            json!({ "name": "Added", "duplicate": false, "files": 2, "skipped": 1 })
        );
        let sent = fake.calls.lock().unwrap().last().unwrap().clone();
        assert_eq!(sent["method"], "torrent-add");
        // The padding after a file left out is left out with it.
        assert_eq!(sent["arguments"]["files-unwanted"], json!([0, 1]));
        assert_eq!(sent["arguments"]["metainfo"], transmission::base64(&file));

        // What can't be sent, and reaches the client never.
        let before = fake.calls.lock().unwrap().len();
        for (skip, hash, status) in [
            (json!([1]), hash.as_str(), StatusCode::BAD_REQUEST),
            (json!([9]), hash.as_str(), StatusCode::BAD_REQUEST),
            (json!([0, 2, 3]), hash.as_str(), StatusCode::BAD_REQUEST),
            (
                json!([]),
                "0000000000000000000000000000000000000000",
                StatusCode::NOT_FOUND,
            ),
            (json!([]), "../../x", StatusCode::NOT_FOUND),
        ] {
            assert_eq!(send(skip.clone(), hash).await.0, status, "{skip} {hash}");
        }
        let body = json!({ "hash": hash });
        let (st, _) = call(&app, "POST", "/api/torrents/2/send", Some(body)).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(fake.calls.lock().unwrap().len(), before);

        // The client has it already: it says so, and so does the next check.
        fake.has.lock().unwrap().push(hash.clone());
        let (_, v) = send(json!([]), &hash).await;
        assert_eq!(v["duplicate"], true);
        let (_, v) = call(&app, "POST", "/api/torrents/1/check", Some(json!({}))).await;
        assert_eq!(v["transmission"]["has"]["doing"], "seeding");
        assert_eq!(v["transmission"]["has"]["folder"], "/dl");

        // The kept file, for the browser to save.
        let req = Request::get("/api/torrents/1/file")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let named = resp.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .to_string();
        assert!(named.contains("Sample%201.torrent"), "{named}");
        assert_eq!(
            &resp.into_body().collect().await.unwrap().to_bytes()[..],
            &file[..]
        );
        let (st, _) = call(&app, "GET", "/api/torrents/2/file", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    /// Stands in for `bbt-server agent`: takes each job over the API, keeps it, and
    /// says every file went the way `error` says.
    fn helper(app: &Router, error: Option<&str>) -> Arc<std::sync::Mutex<Vec<Value>>> {
        let error = error.map(str::to_string);
        helper_saying(app, move |job| {
            let files: Vec<Value> = (job["work"]["files"].as_array().unwrap().iter())
                .map(|f| json!({ "idx": f["idx"], "error": error }))
                .collect();
            json!({ "kind": "placed", "files": files })
        })
    }

    /// Stands in for `bbt-server agent`: takes each job over the API, keeps it, and
    /// says of each what `done` makes of it.
    fn helper_saying(
        app: &Router,
        done: impl Fn(&Value) -> Value + Send + 'static,
    ) -> Arc<std::sync::Mutex<Vec<Value>>> {
        let jobs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (app, seen) = (app.clone(), jobs.clone());
        tokio::spawn(async move {
            loop {
                let (st, v) = call(&app, "POST", "/api/agent/next", Some(json!({}))).await;
                assert_eq!(st, StatusCode::OK);
                let job = v["job"].clone();
                if job.is_null() {
                    continue;
                }
                let said = json!({ "id": job["id"], "done": done(&job) });
                seen.lock().unwrap().push(job);
                let (_, v) = call(&app, "POST", "/api/agent/done", Some(said)).await;
                assert_eq!(v["heard"], true);
            }
        });
        jobs
    }

    /// Wait for something that happens apart from the request.
    async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
        for _ in 0..300 {
            if done().await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("never happened: {what}");
    }

    #[tokio::test]
    async fn puts_your_copy_in_place_for_the_client() {
        use crate::catalog::{TorrentSeen, VolumeSeen};
        use std::sync::atomic::Ordering::Relaxed;
        let (fake, client) = transmission::testing::start().await;
        let files: [(&[&str], u64); 4] = [
            (&["a.mkv"], BIG),
            (&[".pad", "1"], 28),
            (&["b.mkv"], BIG + 5),
            (&["c.nfo"], 5),
        ];
        let (app, state, _dir, _, hash) = checked_app(&files, Some(client)).await;
        // You have `a.mkv` under another name, on the disk the client saves to.
        let old = metainfo::testing::torrent("old.mkv", &[], BIG);
        let old_meta = metainfo::parse(&old).unwrap();
        keep_torrent_file(&state, &old_meta, &old, None)
            .await
            .unwrap();
        let report = Report {
            unread: vec![],
            volumes: vec![VolumeSeen {
                mount: "/".into(),
                name: "Macintosh HD".into(),
                connected: true,
                fs: Some("APFS".into()),
                ..Default::default()
            }],
            torrents: vec![TorrentSeen {
                hash: old_meta.info_hash.clone(),
                mount: "/".into(),
                path: "/dl/old.mkv".into(),
                complete: true,
                unfinished: Some(vec![]),
                missing: Some(vec![]),
                ..Default::default()
            }],
        };
        state.store.lock().await.apply_report(&report, 400).unwrap();
        *fake.files.lock().unwrap() = vec![
            json!({ "name": "New/a.mkv", "length": BIG, "bytesCompleted": BIG }),
            json!({ "name": "New/.pad/1", "length": 28, "bytesCompleted": 28 }),
            json!({ "name": "New/b.mkv", "length": BIG + 5, "bytesCompleted": 0 }),
            json!({ "name": "New/c.nfo", "length": 5, "bytesCompleted": 0 }),
        ];
        let send = |body: Value| {
            let app = app.clone();
            async move { call(&app, "POST", "/api/torrents/1/send", Some(body)).await }
        };
        let added = || {
            let methods = fake.methods();
            methods.iter().filter(|m| *m == "torrent-add").count()
        };

        // The copy can be used, but nothing is there to put it in place.
        let (_, v) = call(&app, "POST", "/api/torrents/1/check", Some(json!({}))).await;
        assert_eq!(v["files"][0]["copy"]["usable"], true, "{v}");
        assert_eq!(v["files"][0]["copy"]["idx"], 0);
        assert_eq!(v["agent"]["on"], false);
        let (st, v) = send(json!({ "hash": hash, "reuse": [0] })).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(v["error"].as_str().unwrap().contains("bbt-server agent"));
        assert_eq!(added(), 0);

        let jobs = helper(&app, None);
        until("the helper asks for work", async || state.agent.on()).await;
        let (_, v) = call(&app, "POST", "/api/torrents/1/check", Some(json!({}))).await;
        assert_eq!(v["agent"]["on"], true);
        // What can't be asked for: a file with no copy, padding, both ways at once.
        for (body, status) in [
            (json!({ "reuse": [2] }), StatusCode::CONFLICT),
            (json!({ "reuse": [1] }), StatusCode::BAD_REQUEST),
            (
                json!({ "reuse": [0], "skip": [0] }),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let mut body = body;
            body["hash"] = json!(hash);
            assert_eq!(send(body.clone()).await.0, status, "{body}");
        }
        assert_eq!(added(), 0);

        let (st, v) = send(json!({ "hash": hash, "skip": [2], "reuse": [0] })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(
            v,
            json!({ "name": "Added", "duplicate": false, "files": 2, "skipped": 1,
                "reused": 1, "failed": [], "starts": false })
        );
        // Handed over held back, with the file left out; then where its files go
        // was asked, and the copy checked.
        let calls = fake.calls.lock().unwrap().clone();
        let add = calls.iter().find(|c| c["method"] == "torrent-add").unwrap();
        assert_eq!(add["arguments"]["paused"], true);
        assert_eq!(add["arguments"]["files-unwanted"], json!([2]));
        let after: Vec<String> = fake
            .methods()
            .into_iter()
            .skip_while(|m| m != "torrent-add")
            .collect();
        assert_eq!(
            after[..4],
            [
                "torrent-add",
                "torrent-get",
                "torrent-verify",
                "session-get"
            ]
        );
        // The helper was asked for the file, from the copy bbt knows, and for the
        // padding that shares its last piece.
        assert_eq!(
            jobs.lock().unwrap()[0],
            json!({ "id": 1, "work": { "kind": "place", "folder": "/dl", "files": [
                { "idx": 0, "dest": "New/a.mkv", "size_bytes": BIG,
                  "from": { "hash": old_meta.info_hash, "idx": 0 } },
                { "idx": 1, "dest": "New/.pad/1", "size_bytes": 28, "from": null },
            ] } })
        );
        // The client found it good: the two files are noted as sharing their room.
        let shared = async || {
            let store = state.store.lock().await;
            let of = store.conn.query_row(
                "SELECT of_hash FROM shared_files WHERE hash = ?1 AND idx = 0",
                [&hash],
                |r| r.get::<_, String>(0),
            );
            of.ok()
        };
        until("the shared file is noted", async || {
            shared().await.is_some()
        })
        .await;
        assert_eq!(shared().await, Some(old_meta.info_hash.clone()));
        // The client's own setting is to hold a new torrent back, and so it stays.
        assert!(!fake.methods().contains(&"torrent-start".to_string()));

        // A client that starts what it is given: started once the copy checked out.
        fake.starts.store(true, Relaxed);
        let (_, v) = send(json!({ "hash": hash, "reuse": [0] })).await;
        assert_eq!((&v["reused"], &v["starts"]), (&json!(1), &json!(true)));
        until("the torrent is started", async || {
            fake.methods().contains(&"torrent-start".to_string())
        })
        .await;
    }

    #[tokio::test]
    async fn a_copy_that_could_not_be_used_leaves_the_torrent_held_back() {
        use crate::catalog::{TorrentSeen, VolumeSeen};
        let (fake, client) = transmission::testing::start().await;
        fake.starts
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let files: [(&[&str], u64); 2] = [(&["a.mkv"], BIG), (&["b.mkv"], BIG + 5)];
        let (app, state, _dir, _, hash) = checked_app(&files, Some(client)).await;
        let mut held = Vec::new();
        for file in [
            metainfo::testing::torrent("old.mkv", &[], BIG),
            metainfo::testing::torrent_of("other.mkv", &[], BIG + 5, 1),
        ] {
            let meta = metainfo::parse(&file).unwrap();
            keep_torrent_file(&state, &meta, &file, None).await.unwrap();
            held.push(meta.info_hash);
        }
        let report = Report {
            unread: vec![],
            volumes: vec![VolumeSeen {
                mount: "/".into(),
                name: "Macintosh HD".into(),
                connected: true,
                fs: Some("APFS".into()),
                ..Default::default()
            }],
            torrents: (held.iter())
                .map(|hash| TorrentSeen {
                    hash: hash.clone(),
                    mount: "/".into(),
                    path: "/dl/x".into(),
                    complete: true,
                    unfinished: Some(vec![]),
                    missing: Some(vec![]),
                    ..Default::default()
                })
                .collect(),
        };
        state.store.lock().await.apply_report(&report, 400).unwrap();
        // The client checks them: `a.mkv` is your file, `b.mkv` only had its size.
        *fake.files.lock().unwrap() = vec![
            json!({ "name": "New/a.mkv", "length": BIG, "bytesCompleted": BIG - 262_144 }),
            json!({ "name": "New/b.mkv", "length": BIG + 5, "bytesCompleted": 0 }),
        ];
        let jobs = helper(&app, None);
        until("the helper asks for work", async || state.agent.on()).await;
        let body = json!({ "hash": hash, "reuse": [0, 1] });
        let (_, v) = call(&app, "POST", "/api/torrents/1/send", Some(body.clone())).await;
        assert_eq!(
            (&v["reused"], &v["starts"]),
            (&json!(2), &json!(true)),
            "{v}"
        );
        assert_eq!(
            jobs.lock().unwrap()[0]["work"]["files"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let noted = async || {
            let store = state.store.lock().await;
            let mut rows = store
                .conn
                .prepare("SELECT idx FROM shared_files WHERE hash = ?1 ORDER BY idx")
                .unwrap();
            let found = rows.query_map([&hash], |r| r.get::<_, u32>(0)).unwrap();
            found.collect::<rusqlite::Result<Vec<u32>>>().unwrap()
        };
        until("the check is over", async || !noted().await.is_empty()).await;
        // Only the one that matched shares its room, and nothing was started: the
        // other would be downloaded, which nobody asked for.
        assert_eq!(noted().await, [0]);
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(!fake.methods().contains(&"torrent-start".to_string()));
    }

    #[tokio::test]
    async fn says_which_copy_the_helper_could_not_place() {
        use crate::catalog::{TorrentSeen, VolumeSeen};
        let (fake, client) = transmission::testing::start().await;
        fake.starts
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let files: [(&[&str], u64); 1] = [(&["a.mkv"], BIG)];
        let (app, state, _dir, _, hash) = checked_app(&files, Some(client)).await;
        let old = metainfo::testing::torrent("old.mkv", &[], BIG);
        let old_meta = metainfo::parse(&old).unwrap();
        keep_torrent_file(&state, &old_meta, &old, None)
            .await
            .unwrap();
        let report = Report {
            unread: vec![],
            volumes: vec![VolumeSeen {
                mount: "/".into(),
                name: "Macintosh HD".into(),
                connected: true,
                fs: Some("APFS".into()),
                ..Default::default()
            }],
            torrents: vec![TorrentSeen {
                hash: old_meta.info_hash.clone(),
                mount: "/".into(),
                path: "/dl/old.mkv".into(),
                complete: true,
                unfinished: Some(vec![]),
                missing: Some(vec![]),
                ..Default::default()
            }],
        };
        state.store.lock().await.apply_report(&report, 400).unwrap();
        *fake.files.lock().unwrap() =
            vec![json!({ "name": "New/a.mkv", "length": BIG, "bytesCompleted": 0 })];
        helper(&app, Some("there is already a file at /dl/New/a.mkv"));
        until("the helper asks for work", async || state.agent.on()).await;
        let body = json!({ "hash": hash, "reuse": [0] });
        let (st, v) = call(&app, "POST", "/api/torrents/1/send", Some(body)).await;
        // The client has the torrent, so this is no failure to send: it says what
        // became of the file, and the torrent stays held back.
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            v,
            json!({ "name": "Added", "duplicate": false, "files": 1, "skipped": 0,
                "reused": 0, "starts": false, "failed": [{ "idx": 0, "path": "New/a.mkv",
                    "error": "there is already a file at /dl/New/a.mkv" }] })
        );
        let methods = fake.methods();
        assert!(
            !methods
                .iter()
                .any(|m| m == "torrent-verify" || m == "torrent-start")
        );
    }

    #[tokio::test]
    async fn says_so_when_the_client_is_not_there() {
        let files: [(&[&str], u64); 1] = [(&["a.mkv"], 100)];
        let away = transmission::testing::nowhere().await;
        let (app, _state, _dir, _, hash) = checked_app(&files, Some(away)).await;
        // The check still answers, from the catalog alone.
        let (st, v) = call(&app, "POST", "/api/torrents/1/check", Some(json!({}))).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["transmission"]["on"], true);
        let why = v["transmission"]["error"].as_str().unwrap();
        assert!(why.starts_with("Transmission isn't answering"), "{why}");
        let body = json!({ "hash": hash });
        let (st, v) = call(&app, "POST", "/api/torrents/1/send", Some(body.clone())).await;
        assert_eq!(st, StatusCode::BAD_GATEWAY);
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .starts_with("Transmission isn't answering")
        );

        // And with no address set, sending is not on offer.
        let (app, _state, _dir, _, hash) = checked_app(&files, None).await;
        let body = json!({ "hash": hash });
        let (st, v) = call(&app, "POST", "/api/torrents/1/send", Some(body)).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(v["error"].as_str().unwrap().starts_with("Transmission"));
    }

    #[tokio::test]
    async fn a_check_asks_the_tracker_once() {
        let t = FakeTracker::start().await;
        let app = router(t.state.clone());
        let (st, v) = call(&app, "POST", "/api/torrents/2/check", Some(json!({}))).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(
            (&v["name"], &v["kept"]),
            (&json!("Sample 2"), &json!(false))
        );
        assert_eq!(t.seen(), ["details:2", "gate:2", "file:2"]);
        // The file was kept: checking again asks the tracker nothing.
        let (_, v) = call(&app, "POST", "/api/torrents/2/check", Some(json!({}))).await;
        assert_eq!(v["kept"], true);
        assert_eq!(t.seen().len(), 3);
        // A file bbt can't read can't be checked; the plain download still passes it on.
        let (st, v) = call(&app, "POST", "/api/torrents/1/check", Some(json!({}))).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        // Only a JSON body starts a check: a form on some web page can't.
        let req = Request::post("/api/torrents/2/check")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    async fn post_torrent(app: &Router, content_type: &str, body: Vec<u8>) -> (StatusCode, Value) {
        let req = Request::post("/api/catalog/torrents")
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn a_scan_fills_the_catalog() {
        let (app, dir) = app().await;
        let (_, v) = call(&app, "GET", "/api/catalog", None).await;
        assert_eq!(v["scanned_at"], Value::Null);
        assert!(v["held"].as_array().unwrap().is_empty());

        // "Sample 1" is torrent 1's title, so the catalog ties them together.
        let file = metainfo::testing::torrent("Sample 1", &[], 1);
        let (st, v) = post_torrent(&app, TORRENT_TYPE, file.clone()).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["new"], true);
        let hash = v["hash"].as_str().unwrap().to_string();
        let (_, v) = post_torrent(&app, TORRENT_TYPE, file.clone()).await;
        assert_eq!(v["new"], false);
        assert_eq!(
            std::fs::read(dir.path().join(format!("torrents/{hash}.torrent"))).unwrap(),
            file
        );
        let (_, v) = call(&app, "GET", "/api/catalog/known", None).await;
        assert_eq!(v["hashes"], json!([hash]));

        let report = json!({
            "volumes": [{"mount": "/Volumes/Archive", "name": "Archive", "connected": true, "fs": "ExFAT",
                         "total_bytes": 1000, "free_bytes": 400}],
            "torrents": [{"hash": hash, "mount": "/Volumes/Archive", "path": "/Volumes/Archive/Sample 1",
                          "complete": true, "missing": []}],
        });
        let (st, v) = call(&app, "POST", "/api/catalog/scan", Some(report)).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            (v["torrents"].as_u64(), v["linked"].as_u64()),
            (Some(1), Some(1))
        );

        let (_, v) = call(&app, "GET", "/api/catalog", None).await;
        assert!(v["scanned_at"].as_i64().is_some());
        assert_eq!(v["volumes"][0]["name"], "Archive");
        assert_eq!(v["volumes"][0]["torrents"], 1);
        assert_eq!(v["held"][0]["state"], "found");
        assert_eq!(v["held"][0]["torrent_id"], 1);
        assert_eq!(v["duplicates"]["group_count"], 0);
        // And the list says where torrent 1 is.
        let (_, v) = call(&app, "GET", "/api/torrents?view=all", None).await;
        let rows = v["torrents"].as_array().unwrap();
        let one = rows.iter().find(|t| t["id"] == 1).unwrap();
        assert_eq!(one["disk"][0]["drive"], "Archive");
        assert_eq!(one["disk"][0]["path"], "/Volumes/Archive/Sample 1");
        assert!(
            rows.iter()
                .find(|t| t["id"] == 2)
                .unwrap()
                .get("disk")
                .is_none()
        );
    }

    #[tokio::test]
    async fn only_a_torrent_file_sent_as_one_is_kept() {
        let (app, dir) = app().await;
        let file = metainfo::testing::torrent("a.mkv", &[], 1);
        // What a form on some web page could send.
        let (st, _) = post_torrent(&app, "text/plain", file).await;
        assert_eq!(st, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let (st, v) = post_torrent(&app, TORRENT_TYPE, b"<html>".to_vec()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "not a .torrent file");
        assert!(!dir.path().join("torrents").exists());
    }

    /// A server whose catalog holds one-file torrents of `BIG` bytes each, named as
    /// given and saved on the drive at the mount beside the name, all of which the
    /// client has. Returns their info-hashes.
    async fn twice_app(
        client: Transmission,
        fake: &transmission::testing::Fake,
        held: &[(&str, &str)],
    ) -> (Router, Arc<AppState>, tempfile::TempDir, Vec<String>) {
        use crate::catalog::{TorrentSeen, VolumeSeen};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let state = AppState::build(path.to_str().unwrap(), None, NO_GAPS, Some(client)).unwrap();
        let mut hashes = Vec::new();
        let mut torrents = Vec::new();
        for (n, (name, mount)) in held.iter().enumerate() {
            // The same bytes under each name, a letter apart per pair so sizes differ.
            let size = BIG + (n as u64 / 2);
            let file = metainfo::testing::torrent(name, &[], size);
            let meta = metainfo::parse(&file).unwrap();
            keep_torrent_file(&state, &meta, &file, None).await.unwrap();
            torrents.push(TorrentSeen {
                hash: meta.info_hash.clone(),
                mount: (*mount).into(),
                path: format!("{}/dl/{name}", mount.trim_end_matches('/')),
                added_at: Some(100 + n as i64),
                complete: true,
                unfinished: Some(vec![]),
                missing: Some(vec![]),
                ..Default::default()
            });
            hashes.push(meta.info_hash);
        }
        let drive = |mount: &str, fs: &str| VolumeSeen {
            mount: mount.into(),
            name: if mount == "/" {
                "Macintosh HD"
            } else {
                "Touch"
            }
            .into(),
            connected: true,
            fs: Some(fs.into()),
            writable: Some(true),
            ..Default::default()
        };
        let report = Report {
            unread: vec![],
            volumes: vec![drive("/", "APFS"), drive("/Volumes/Touch", "ExFAT")],
            torrents,
        };
        state.store.lock().await.apply_report(&report, 400).unwrap();
        *fake.has.lock().unwrap() = hashes.clone();
        (router(state.clone()), state, dir, hashes)
    }

    async fn run_ended(app: &Router) -> Value {
        let mut last = Value::Null;
        until("the run ends", async || {
            last = call(app, "GET", "/api/dedup", None).await.1;
            last["run"]["running"] == false
        })
        .await;
        last
    }

    #[tokio::test]
    async fn frees_the_room_of_files_held_twice() {
        let (fake, client) = transmission::testing::start().await;
        let held = [
            ("mac-1.mkv", "/"),
            ("mac-2.mkv", "/"),
            ("touch-1.mkv", "/Volumes/Touch"),
            ("touch-2.mkv", "/Volumes/Touch"),
            ("other-1.mkv", "/Volumes/Touch"),
            ("other-2.mkv", "/Volumes/Touch"),
        ];
        let (app, state, _dir, h) = twice_app(client, &fake, &held).await;
        let key = |n: usize| json!({ "hash": h[n], "idx": 0 });
        let (st, v) = call(&app, "GET", "/api/dedup", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!((&v["group_count"], &v["run"]), (&json!(3), &Value::Null));
        assert_eq!(v["agent"]["on"], false);
        assert_eq!(v["transmission"], json!({ "on": true }));
        let group = |v: &Value, name: &str| {
            let groups = v["groups"].as_array().unwrap();
            let has = |g: &&Value| {
                g["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f["path"] == name)
            };
            groups.iter().find(has).cloned().unwrap_or(Value::Null)
        };
        let mac = group(&v, "mac-1.mkv");
        assert_eq!((&mac["share"], &mac["keep"]), (&json!(true), &json!([])));
        assert_eq!(mac["files"][0]["doing"], "seeding");
        assert_eq!(mac["files"][0]["uploaded"], 9000);
        assert_eq!(mac["files"][0]["at"], "/dl/mac-1.mkv");
        let touch = group(&v, "touch-1.mkv");
        assert_eq!(
            (&touch["share"], &touch["keep"], &touch["files"][0]["drive"]),
            (&json!(false), &json!([0, 1]), &json!("Touch"))
        );
        let asked = json!({ "items": [
            { "keep": key(0), "action": "share" },
            { "keep": key(3), "action": "remove" },
            { "keep": key(4), "action": "remove" },
        ] });
        // Nothing without the helper, and nothing a group doesn't allow.
        let (st, v) = call(&app, "POST", "/api/dedup", Some(asked.clone())).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(v["error"].as_str().unwrap().contains("bbt-server agent"));
        // The helper finds the third pair to differ, and the rest the same.
        let differs = h[5].clone();
        let jobs = helper_saying(&app, move |job| match job["work"]["kind"].as_str() {
            Some("compare") if job["work"]["b"]["hash"] == differs.as_str() => {
                json!({ "kind": "differ", "at": 4096 })
            }
            Some("compare") => json!({ "kind": "same", "ticket": job["id"] }),
            _ => json!({ "kind": "ok" }),
        });
        until("the helper asks for work", async || state.agent.on()).await;
        for wrong in [
            json!({ "items": [{ "keep": key(0), "action": "remove" }] }),
            json!({ "items": [{ "keep": key(2), "action": "share" }] }),
            json!({ "items": [] }),
        ] {
            let (st, v) = call(&app, "POST", "/api/dedup", Some(wrong.clone())).await;
            assert_eq!(st, StatusCode::CONFLICT, "{wrong} {v}");
        }
        assert!(jobs.lock().unwrap().is_empty());
        let (st, v) = call(&app, "POST", "/api/dedup", Some(asked)).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["run"]["trash"], true);
        let v = run_ended(&app).await;
        let steps = v["run"]["steps"].as_array().unwrap();
        let ended: Vec<(&str, &str, bool)> = (steps.iter())
            .map(|s| {
                (
                    s["name"].as_str().unwrap(),
                    s["state"].as_str().unwrap(),
                    s["gone"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            ended,
            [
                ("mac-2.mkv", "done", false),
                ("touch-1.mkv", "done", true),
                ("other-2.mkv", "differ", false)
            ]
        );
        assert_eq!(steps[2]["differ_at"], 4096);
        assert_eq!(steps[1]["drive"], "Touch");
        // What the helper was asked, in order: read, then act, and at the end look
        // at the disks again. The pair that differs is only read.
        let kinds: Vec<String> = (jobs.lock().unwrap().iter())
            .map(|j| j["work"]["kind"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            kinds,
            ["compare", "share", "compare", "remove", "compare", "scan"]
        );
        let job = |n: usize| jobs.lock().unwrap()[n]["work"].clone();
        assert_eq!((&job(0)["a"], &job(0)["b"]), (&key(0), &key(1)));
        assert_eq!(job(1)["give"], "b");
        assert_eq!((&job(2)["a"], &job(2)["b"]), (&key(3), &key(2)));
        assert_eq!(
            job(3),
            json!({ "kind": "remove", "ticket": jobs.lock().unwrap()[2]["id"],
                    "which": "b", "trash": true })
        );
        // The client was told to forget the torrent whose only file went, before
        // the file was removed, and nothing else.
        let calls = fake.calls.lock().unwrap().clone();
        let told: Vec<&Value> = (calls.iter())
            .filter(|c| c["method"] != "torrent-get")
            .collect();
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0]["method"], "torrent-remove");
        assert_eq!(
            told[0]["arguments"],
            json!({ "ids": [h[2]], "delete-local-data": false })
        );
        // Nothing is held twice any more: one pair shares, one is down to a copy,
        // and one is known to be two files.
        assert_eq!(v["group_count"], 0);
        let store = state.store.lock().await;
        let count = |sql: &str| {
            store
                .conn
                .query_row(sql, [], |r| r.get::<_, u32>(0))
                .unwrap()
        };
        assert_eq!(count("SELECT COUNT(*) FROM shared_files"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM unlike_files"), 1);
        // The torrent that lost its only file left the client: nothing to watch over.
        assert_eq!(count("SELECT COUNT(*) FROM removed_files"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM held WHERE NOT in_client"), 1);
    }

    async fn move_ended(app: &Router) -> Value {
        let mut last = Value::Null;
        until("the move ends", async || {
            last = call(app, "GET", "/api/moves", None).await.1;
            last["run"]["running"] == false
        })
        .await;
        last
    }

    fn kinds(jobs: &std::sync::Mutex<Vec<Value>>) -> Vec<String> {
        let kind = |j: &Value| j["work"]["kind"].as_str().unwrap().to_string();
        jobs.lock().unwrap().iter().map(kind).collect()
    }

    const TWO_DRIVES: [(&str, &str); 4] = [
        ("mac-1.mkv", "/"),
        ("mac-2.mkv", "/"),
        ("touch-1.mkv", "/Volumes/Touch"),
        ("touch-2.mkv", "/Volumes/Touch"),
    ];

    async fn volume_id(app: &Router, name: &str) -> Value {
        let (_, v) = call(app, "GET", "/api/catalog", None).await;
        let volumes = v["volumes"].as_array().unwrap();
        volumes.iter().find(|v| v["name"] == name).unwrap()["id"].clone()
    }

    #[tokio::test]
    async fn forgets_what_scans_found() {
        let (fake, client) = transmission::testing::start().await;
        let (app, state, dir, h) = twice_app(client, &fake, &TWO_DRIVES).await;
        {
            let mut store = state.store.lock().await;
            let set = "UPDATE held SET linked_by = 'download' WHERE hash = ?1";
            store.conn.execute(set, [&h[0]]).unwrap();
            store.note_shared(&h[0], 0, (&h[1], 0), 5).unwrap();
            store.note_removed((&h[2], 0), false, 5).unwrap();
        }
        let (st, v) = call(&app, "POST", "/api/catalog/forget", Some(json!({}))).await;
        assert_eq!((st, v), (StatusCode::OK, json!({ "forgotten": 3 })));
        let (_, v) = call(&app, "GET", "/api/catalog", None).await;
        assert_eq!(v["scanned_at"], Value::Null);
        assert_eq!(v["volumes"], json!([]));
        // The one downloaded through bbt stays, without a place.
        let held = v["held"].as_array().unwrap();
        assert_eq!((held.len(), &held[0]["hash"]), (1, &json!(h[0])));
        assert_eq!(
            (&held[0]["path"], &held[0]["in_client"]),
            (&Value::Null, &json!(false))
        );
        // Every .torrent file is kept, and what bbt did itself is remembered.
        let kept = std::fs::read_dir(dir.path().join("torrents")).unwrap();
        assert_eq!(kept.count(), 4);
        let store = state.store.lock().await;
        assert_eq!(store.removed_unnoted().unwrap(), [(h[2].clone(), 0)]);
        let shared = "SELECT COUNT(*) FROM shared_files";
        let shared: u32 = store.conn.query_row(shared, [], |r| r.get(0)).unwrap();
        assert_eq!(shared, 1);
    }

    #[tokio::test]
    async fn moves_torrents_to_another_drive() {
        let (fake, client) = transmission::testing::start().await;
        let (app, state, _dir, h) = twice_app(client, &fake, &TWO_DRIVES).await;
        let touch = volume_id(&app, "Touch").await;
        let (st, v) = call(&app, "GET", "/api/moves", None).await;
        assert_eq!((st, &v["run"]), (StatusCode::OK, &Value::Null));
        assert_eq!(
            v["torrents"][&h[0]],
            json!({ "doing": "seeding", "why": null })
        );
        let asked = json!({ "hashes": [h[0], h[1], h[2]], "volume_id": touch, "folder": "/films" });
        let (st, _) = call(&app, "POST", "/api/moves", Some(asked.clone())).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        // The second torrent's copy fails. The client is slow to write the first's
        // new place down.
        let (bad, tries) = (h[1].clone(), std::sync::atomic::AtomicU32::new(0));
        let jobs = helper_saying(&app, move |job| {
            let work = &job["work"];
            match work["kind"].as_str().unwrap() {
                "carry" if work["hash"] == bad.as_str() => {
                    json!({ "kind": "failed", "error": "there is already a file at /x" })
                }
                "carry" if work["from"] == "/dl" && work["mount"] == "/Volumes/Touch" => {
                    json!({ "kind": "carried", "ticket": job["id"] })
                }
                "carry_off" if tries.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 => {
                    json!({ "kind": "not_yet" })
                }
                _ => json!({ "kind": "ok" }),
            }
        });
        until("the helper asks for work", async || state.agent.on()).await;
        let (st, v) = call(&app, "POST", "/api/moves", Some(asked.clone())).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["run"]["to"]["folder"], "/Volumes/Touch/films");
        // One thing at a time.
        let (st, _) = call(&app, "POST", "/api/moves", Some(asked)).await;
        assert_eq!(st, StatusCode::CONFLICT);
        let v = move_ended(&app).await;
        let steps = v["run"]["steps"].as_array().unwrap();
        let states: Vec<&str> = steps.iter().map(|s| s["state"].as_str().unwrap()).collect();
        assert_eq!(states, ["done", "failed", "done"], "{v}");
        assert_eq!(
            steps[1]["note"],
            "There is already a file at /x. The original is untouched."
        );
        let done = kinds(&jobs);
        assert_eq!(done.iter().filter(|k| *k == "carry_in").count(), 2);
        assert!(done.iter().filter(|k| *k == "carry_off").count() >= 5);
        assert_eq!(done.last().unwrap(), "scan");
        // The original goes for good only because nothing else was asked.
        let taken = jobs.lock().unwrap().clone();
        let off = taken.iter().find(|j| j["work"]["kind"] == "carry_off");
        assert_eq!(off.unwrap()["work"]["trash"], false);
        // The client was told after the copy was in place, never to copy anything
        // itself, and then once more so it lets go of the old files.
        let calls = fake.calls.lock().unwrap().clone();
        let told: Vec<(&Value, &Value)> = (calls.iter())
            .filter(|c| c["method"] == "torrent-set-location")
            .map(|c| (&c["arguments"]["ids"][0], &c["arguments"]["move"]))
            .collect();
        let (one, three) = (json!(h[0]), json!(h[2]));
        assert_eq!(
            told,
            [
                (&one, &json!(false)),
                (&one, &json!(true)),
                (&three, &json!(false)),
                (&three, &json!(true))
            ]
        );
        let (_, v) = call(&app, "GET", "/api/catalog", None).await;
        let rows = v["held"].as_array().unwrap();
        let held = |hash: &str| rows.iter().find(|r| r["hash"] == hash).unwrap().clone();
        assert_eq!(held(&h[0])["path"], "/Volumes/Touch/films/mac-1.mkv");
        assert_eq!(held(&h[0])["volume_id"], touch);
        assert_eq!(held(&h[1])["path"], "/dl/mac-2.mkv");
    }

    #[tokio::test]
    async fn a_scan_right_after_a_move_does_not_undo_it() {
        let (fake, client) = transmission::testing::start().await;
        let (_app, state, _dir, h) = twice_app(client, &fake, &TWO_DRIVES).await;
        let mut store = state.store.lock().await;
        let at = |store: &crate::store::Store| {
            let held = store.catalog().unwrap().held;
            let one = held.into_iter().find(|t| t.hash == h[0]).unwrap();
            (one.path.unwrap(), one.state)
        };
        let touch = (store.catalog().unwrap().volumes.iter())
            .find(|v| v.name == "Touch")
            .unwrap()
            .id;
        store.note_shared(&h[0], 0, (&h[1], 0), 5).unwrap();
        let shared = |store: &crate::store::Store| {
            let held = store.catalog().unwrap().held;
            held.iter().map(|t| t.shared_bytes).sum::<u64>()
        };
        assert_eq!(shared(&store), 2 * BIG);
        store
            .note_moved(&h[0], touch, "/Volumes/Touch/films", 1000)
            .unwrap();
        assert_eq!(shared(&store), 0);
        let found = crate::catalog::State::Found;
        let new = ("/Volumes/Touch/films/mac-1.mkv".to_string(), found);
        assert_eq!(at(&store), new);
        // The client's record still names the old place, where nothing is any more.
        let old = crate::catalog::TorrentSeen {
            hash: h[0].clone(),
            mount: "/".into(),
            path: "/dl/mac-1.mkv".into(),
            complete: true,
            unfinished: Some(vec![]),
            missing: Some(vec![0]),
            ..Default::default()
        };
        let drive = |mount: &str| crate::catalog::VolumeSeen {
            mount: mount.into(),
            name: mount.into(),
            connected: true,
            ..Default::default()
        };
        let report = Report {
            volumes: vec![drive("/")],
            torrents: vec![old],
            unread: vec![],
        };
        store.apply_report(&report, 1060).unwrap();
        assert_eq!(at(&store), new);
        // A drive the scan did not see is no longer there.
        let volumes = store.catalog().unwrap().volumes;
        assert!(volumes.iter().all(|v| v.connected == (v.mount == "/")));
        // Long after, the client's record is right.
        store.apply_report(&report, 1000 + 900).unwrap();
        assert_eq!(at(&store).0, "/dl/mac-1.mkv");
    }

    #[tokio::test]
    async fn renames_within_a_drive_and_keeps_both_when_the_client_refuses() {
        let (fake, client) = transmission::testing::start().await;
        let (app, state, _dir, h) = twice_app(client, &fake, &TWO_DRIVES).await;
        let jobs = helper_saying(&app, |job| match job["work"]["kind"].as_str().unwrap() {
            "carry" if job["work"]["mount"] == "/" => json!({ "kind": "same_drive" }),
            "carry" => json!({ "kind": "carried", "ticket": 7 }),
            _ => json!({ "kind": "ok" }),
        });
        until("the helper asks for work", async || state.agent.on()).await;
        let mac = volume_id(&app, "Macintosh HD").await;
        let asked = json!({ "hashes": [h[0]], "volume_id": mac, "folder": "/keep" });
        call(&app, "POST", "/api/moves", Some(asked)).await;
        let v = move_ended(&app).await;
        assert_eq!(v["run"]["steps"][0]["state"], "done", "{v}");
        assert_eq!(kinds(&jobs), ["carry", "scan"]);
        let calls = fake.calls.lock().unwrap().clone();
        let told = calls.iter().find(|c| c["method"] == "torrent-set-location");
        assert_eq!(
            told.unwrap()["arguments"],
            json!({ "ids": [h[0]], "location": "/keep", "move": true })
        );
        // Turned away: the copy goes, the original stays.
        jobs.lock().unwrap().clear();
        *fake.refuses.lock().unwrap() = Some("torrent-set-location".into());
        let touch = volume_id(&app, "Touch").await;
        let asked = json!({ "hashes": [h[1]], "volume_id": touch, "folder": "/films" });
        let (st, v) = call(&app, "POST", "/api/moves", Some(asked)).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let v = move_ended(&app).await;
        assert_eq!(v["run"]["steps"][0]["state"], "failed");
        assert_eq!(kinds(&jobs), ["carry", "carry_in", "carry_back"]);
    }

    #[tokio::test]
    async fn keeps_the_original_when_the_client_never_notes_the_move() {
        let (fake, client) = transmission::testing::start().await;
        let (app, state, _dir, h) = twice_app(client, &fake, &TWO_DRIVES).await;
        helper_saying(&app, |job| match job["work"]["kind"].as_str().unwrap() {
            "carry" => json!({ "kind": "carried", "ticket": 7 }),
            "carry_off" => json!({ "kind": "not_yet" }),
            _ => json!({ "kind": "ok" }),
        });
        until("the helper asks for work", async || state.agent.on()).await;
        let touch = volume_id(&app, "Touch").await;
        let asked = json!({ "hashes": [h[0]], "volume_id": touch, "folder": "/films" });
        call(&app, "POST", "/api/moves", Some(asked)).await;
        let v = move_ended(&app).await;
        let step = &v["run"]["steps"][0];
        assert_eq!(
            (&step["state"], &step["original_left"]),
            (&json!("done"), &json!(true))
        );
        let note = step["note"].as_str().unwrap();
        assert!(note.contains("still at /dl/mac-1.mkv"), "{note}");
    }

    #[tokio::test]
    async fn stops_a_copy_in_hand() {
        let (fake, client) = transmission::testing::start().await;
        let (app, state, _dir, h) = twice_app(client, &fake, &TWO_DRIVES).await;
        let touch = volume_id(&app, "Touch").await;
        let asked = json!({ "hashes": [h[0], h[1]], "volume_id": touch, "folder": "/films" });
        let next = async || {
            call(&app, "POST", "/api/agent/next", Some(json!({})))
                .await
                .1
        };
        // The helper asks, the move starts, and the helper has its first torrent.
        let (job, _) = tokio::join!(next(), async {
            until("the helper asks for work", async || state.agent.on()).await;
            call(&app, "POST", "/api/moves", Some(asked)).await
        });
        let beat = json!({ "id": job["job"]["id"], "bytes": 5 });
        let (_, v) = call(&app, "POST", "/api/agent/beat", Some(beat.clone())).await;
        assert_eq!(v, json!({ "heard": true, "stop": false }));
        let (_, v) = call(&app, "GET", "/api/moves", None).await;
        assert_eq!(v["run"]["read_bytes"], 5);
        call(
            &app,
            "POST",
            "/api/moves/stop",
            Some(json!({ "now": false })),
        )
        .await;
        let (_, v) = call(&app, "POST", "/api/agent/beat", Some(beat.clone())).await;
        assert_eq!(v["stop"], false);
        call(
            &app,
            "POST",
            "/api/moves/stop",
            Some(json!({ "now": true })),
        )
        .await;
        let (_, v) = call(&app, "POST", "/api/agent/beat", Some(beat.clone())).await;
        assert_eq!(v["stop"], true);
        let said = json!({ "id": job["job"]["id"],
            "done": { "kind": "failed", "error": "you stopped it" } });
        call(&app, "POST", "/api/agent/done", Some(said)).await;
        let v = move_ended(&app).await;
        let steps = &v["run"]["steps"];
        assert_eq!(
            steps[0]["note"],
            "You stopped it. The original is untouched."
        );
        assert_eq!(steps[1]["state"], "skipped");
        // Nobody waits for that job any more: a helper still at it gives up.
        let (_, v) = call(&app, "POST", "/api/agent/beat", Some(beat)).await;
        assert_eq!(v, json!({ "heard": false, "stop": true }));
    }

    #[tokio::test]
    async fn a_torrent_that_holds_more_keeps_the_rest() {
        let (fake, client) = transmission::testing::start().await;
        let held = [("one.mkv", "/Volumes/Touch"), ("two.mkv", "/Volumes/Touch")];
        let (app, state, _dir, h) = twice_app(client, &fake, &held).await;
        // The client says each torrent has a second file that is asked for.
        *fake.wanted.lock().unwrap() = vec![true, true];
        helper_saying(&app, |job| match job["work"]["kind"].as_str() {
            Some("compare") => json!({ "kind": "same", "ticket": 1 }),
            _ => json!({ "kind": "ok" }),
        });
        until("the helper asks for work", async || state.agent.on()).await;
        let asked = json!({ "trash": false, "items": [
            { "keep": { "hash": h[0], "idx": 0 }, "action": "remove" } ] });
        let (st, v) = call(&app, "POST", "/api/dedup", Some(asked)).await;
        assert_eq!((st, &v["run"]["trash"]), (StatusCode::OK, &json!(false)));
        let v = run_ended(&app).await;
        let step = &v["run"]["steps"][0];
        assert_eq!(
            (&step["state"], &step["gone"]),
            (&json!("done"), &json!(false))
        );
        let calls = fake.calls.lock().unwrap().clone();
        let set = calls.iter().find(|c| c["method"] == "torrent-set").unwrap();
        assert_eq!(
            set["arguments"],
            json!({ "ids": [h[1]], "files-unwanted": [0] })
        );
        assert!(!fake.methods().contains(&"torrent-remove".to_string()));
        assert!(
            state
                .store
                .lock()
                .await
                .catalog()
                .unwrap()
                .held
                .iter()
                .all(|t| t.in_client)
        );
        // Killed before it wrote that down, the client comes back wanting the file
        // (the stand-in never stopped saying so). The next scan has bbt tell it again.
        let told = || {
            let calls = fake.calls.lock().unwrap();
            calls
                .iter()
                .filter(|c| c["method"] == "torrent-set")
                .count()
        };
        let seen = |unwanted: Value| {
            json!({
                "volumes": [{"mount": "/Volumes/Touch", "name": "Touch", "connected": true}],
                "torrents": [{"hash": h[1], "mount": "/Volumes/Touch", "path": "/Volumes/Touch/dl/two.mkv",
                    "complete": true, "unfinished": [], "missing": [0], "unwanted": unwanted}],
            })
        };
        assert_eq!(told(), 1);
        let (st, _) = call(&app, "POST", "/api/catalog/scan", Some(seen(json!([])))).await;
        assert_eq!((st, told()), (StatusCode::OK, 2));
        let last = fake.calls.lock().unwrap().last().cloned().unwrap();
        assert_eq!(
            last["arguments"],
            json!({ "ids": [h[1]], "files-unwanted": [0] })
        );
        assert_eq!(
            state.store.lock().await.removed_unnoted().unwrap(),
            [(h[1].clone(), 0)]
        );
        // Between scans bbt asks by the minute, and says it again while the client has
        // it wrong.
        let now = chrono::Utc::now().timestamp();
        let mut steady = dedup::Steady::new();
        dedup::keep_unwanted(&state, now, &mut steady).await;
        assert_eq!((told(), steady.len()), (3, 0));
        // The client leaves the file out: the count starts, and starts anew whenever
        // the client forgets or doesn't answer.
        *fake.wanted.lock().unwrap() = vec![false, true];
        dedup::keep_unwanted(&state, now + 60, &mut steady).await;
        dedup::keep_unwanted(&state, now + 900, &mut steady).await;
        assert_eq!((told(), steady.len()), (3, 1));
        *fake.refuses.lock().unwrap() = Some("torrent-get".into());
        dedup::keep_unwanted(&state, now + 960, &mut steady).await;
        assert!(steady.is_empty());
        *fake.refuses.lock().unwrap() = None;
        dedup::keep_unwanted(&state, now + 1020, &mut steady).await;
        dedup::keep_unwanted(&state, now + 1919, &mut steady).await;
        let unnoted = async || state.store.lock().await.removed_unnoted().unwrap();
        assert_eq!((steady.len(), unnoted().await.len()), (1, 1));
        // A quarter of an hour of that, and the client has it in its records.
        dedup::keep_unwanted(&state, now + 1920, &mut steady).await;
        assert_eq!((told(), steady.len(), unnoted().await.len()), (3, 0, 0));
        // A scan that finds it written there settles it at once.
        let mut store = state.store.lock().await;
        store.note_removed((&h[1], 0), false, now).unwrap();
        drop(store);
        assert_eq!(unnoted().await.len(), 1);
        call(&app, "POST", "/api/catalog/scan", Some(seen(json!([0])))).await;
        assert_eq!(told(), 3);
        assert!(unnoted().await.is_empty());
    }

    #[tokio::test]
    async fn puts_the_client_back_when_a_copy_can_not_be_removed() {
        let (fake, client) = transmission::testing::start().await;
        let held = [
            ("one.mkv", "/Volumes/Touch"),
            ("two.mkv", "/Volumes/Touch"),
            ("three.mkv", "/Volumes/Touch"),
            ("four.mkv", "/Volumes/Touch"),
        ];
        let (app, state, _dir, h) = twice_app(client, &fake, &held).await;
        helper_saying(&app, |job| match job["work"]["kind"].as_str() {
            Some("compare") => json!({ "kind": "same", "ticket": 1 }),
            Some("remove") => json!({ "kind": "failed", "error": "the drive is full of sand" }),
            _ => json!({ "kind": "ok" }),
        });
        until("the helper asks for work", async || state.agent.on()).await;
        let asked = json!({ "items": [
            { "keep": { "hash": h[0], "idx": 0 }, "action": "remove" } ] });
        let (st, _) = call(&app, "POST", "/api/dedup", Some(asked)).await;
        assert_eq!(st, StatusCode::OK);
        let v = run_ended(&app).await;
        let step = &v["run"]["steps"][0];
        assert_eq!(step["state"], "failed");
        let note = step["note"].as_str().unwrap();
        assert!(
            note.starts_with("The drive is full of sand. The copy is still on disk."),
            "{note}"
        );
        assert!(note.contains("has the torrent again"), "{note}");
        // Forgotten, then given back held, where it was.
        let calls = fake.calls.lock().unwrap().clone();
        let add = calls.iter().find(|c| c["method"] == "torrent-add").unwrap();
        assert_eq!(
            (
                &add["arguments"]["paused"],
                &add["arguments"]["download-dir"]
            ),
            (&json!(true), &json!("/dl"))
        );
        // Nothing changed in the catalog, and nothing was looked at again.
        assert_eq!(v["group_count"], 2);
        // The client turns the next one away: nothing is asked of the helper's hands.
        *fake.refuses.lock().unwrap() = Some("torrent-remove".into());
        let asked = json!({ "items": [
            { "keep": { "hash": h[2], "idx": 0 }, "action": "remove" } ] });
        call(&app, "POST", "/api/dedup", Some(asked)).await;
        let v = run_ended(&app).await;
        let step = &v["run"]["steps"][0];
        assert_eq!(step["state"], "failed");
        assert_eq!(step["note"], "Transmission said no: no.");
        assert_eq!(v["group_count"], 2);
    }

    #[tokio::test]
    async fn stops_when_asked_and_when_the_helper_goes() {
        let (fake, client) = transmission::testing::start().await;
        let held = [
            ("one.mkv", "/"),
            ("two.mkv", "/"),
            ("three.mkv", "/"),
            ("four.mkv", "/"),
        ];
        let (app, state, _dir, h) = twice_app(client, &fake, &held).await;
        let asked = json!({ "items": [
            { "keep": { "hash": h[0], "idx": 0 }, "action": "share" },
            { "keep": { "hash": h[2], "idx": 0 }, "action": "share" } ] });
        // A helper that takes the first job and is never heard of again.
        let taker = app.clone();
        let took =
            tokio::spawn(
                async move { call(&taker, "POST", "/api/agent/next", Some(json!({}))).await },
            );
        until("the helper asks for work", async || state.agent.on()).await;
        let (st, _) = call(&app, "POST", "/api/dedup", Some(asked.clone())).await;
        assert_eq!(st, StatusCode::OK);
        // One run at a time; and asked to stop, it says so.
        let (st, _) = call(&app, "POST", "/api/dedup", Some(asked)).await;
        assert_eq!(st, StatusCode::CONFLICT);
        let (_, v) = call(&app, "POST", "/api/dedup/stop", Some(json!({}))).await;
        assert_eq!(v["stopping"], true);
        took.await.unwrap();
        let v = run_ended(&app).await;
        let states: Vec<&str> = (v["run"]["steps"].as_array().unwrap().iter())
            .map(|s| s["state"].as_str().unwrap())
            .collect();
        assert_eq!(states, ["failed", "skipped"]);
        assert!(
            v["run"]["steps"][0]["note"]
                .as_str()
                .unwrap()
                .contains("helper stopped")
        );
        assert_eq!(v["group_count"], 2);
        let (_, v) = call(&app, "POST", "/api/dedup/stop", Some(json!({}))).await;
        assert_eq!(v["stopping"], false);
    }

    #[tokio::test]
    async fn answers_only_its_own_page_and_programs_here() {
        let (app, dir) = app().await;
        std::fs::create_dir_all(dir.path().join("helper/ask")).unwrap();
        let send = async |method: &str, uri: &str, headers: &[(&str, &str)]| {
            let mut req = Request::builder().method(method).uri(uri);
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            let req = req.body(Body::from("{}")).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8(bytes.to_vec()).unwrap())
        };
        let json = ("content-type", "application/json");
        // A site that moved its name here: not the lists, not the helper, not the page.
        let moved = ("host", "bad.example:24781");
        for (method, uri) in [
            ("GET", "/"),
            ("GET", "/api/torrents"),
            ("GET", "/api/catalog"),
            ("POST", "/api/agent/start"),
            ("POST", "/api/dedup"),
        ] {
            let (st, said) = send(method, uri, &[moved, json]).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{method} {uri}");
            assert!(said.contains("BBT_HOSTS"), "{said}");
        }
        assert!(!dir.path().join("helper/ask/start").exists());
        // Another site's page that just sends a request.
        let here = ("host", "127.0.0.1:24781");
        let other = ("sec-fetch-site", "cross-site");
        let (st, said) = send("POST", "/api/visit", &[here, other]).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert!(said.contains("other sites"), "{said}");
        assert_eq!(send("GET", "/", &[here, other]).await.0, StatusCode::OK);
        // bbt's own page, and its helper.
        let own = ("sec-fetch-site", "same-origin");
        let (st, _) = send("POST", "/api/visit", &[here, own]).await;
        assert_eq!(st, StatusCode::OK);
        let helper = [("host", "localhost:24781"), json];
        let beat = send("POST", "/api/agent/done", &helper).await.0;
        assert_eq!(beat, StatusCode::UNPROCESSABLE_ENTITY, "heard, and empty");
    }

    #[tokio::test]
    async fn starts_the_helper_where_that_was_set_up() {
        let (app, dir) = app().await;
        let start = || call(&app, "POST", "/api/agent/start", Some(json!({})));
        let state = async || call(&app, "GET", "/api/agent", None).await.1;
        assert_eq!(state().await["can_start"], false);
        let (st, v) = start().await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert!(v["error"].as_str().unwrap().contains("agent --install"));

        // The Mac takes the request up, and the helper is on its way.
        let (ask, running) = (
            dir.path().join("helper/ask/start"),
            dir.path().join("helper/running"),
        );
        std::fs::create_dir_all(ask.parent().unwrap()).unwrap();
        assert_eq!(state().await["can_start"], true);
        let mac = tokio::spawn({
            let (ask, running) = (ask.clone(), running.clone());
            async move {
                while !ask.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                std::fs::write(&running, "").unwrap();
                std::fs::remove_file(&ask).unwrap();
            }
        });
        let (st, v) = start().await;
        mac.await.unwrap();
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(
            v,
            json!({ "on": false, "can_start": true, "starting": true })
        );
        // Asked for again while it is on its way, it is not started twice.
        assert_eq!(start().await.0, StatusCode::OK);
        assert!(!ask.exists());

        // It stops before it takes any work: bbt passes on what it said.
        std::fs::write(dir.path().join("helper/helper.log"), "Error: no records\n").unwrap();
        std::fs::remove_file(&running).unwrap();
        let v = state().await;
        assert_eq!(v["starting"], false);
        assert_eq!(v["said"], "Error: no records");

        // Once it asks for work it is there, and nothing more is asked of the Mac.
        helper_saying(&app, |_| json!({ "kind": "ok" }));
        until("the helper asks for work", async || {
            state().await["on"] == true
        })
        .await;
        assert_eq!(start().await.1["on"], true);
        assert!(!ask.exists());
    }

    #[tokio::test]
    async fn has_the_helper_look_at_the_disks_again() {
        let (app, _dir) = app().await;
        let (st, v) = call(&app, "POST", "/api/agent/scan", Some(json!({}))).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(v["error"].as_str().unwrap().contains("bbt-server agent"));
        let jobs = helper_saying(&app, |_| json!({ "kind": "ok" }));
        until("the helper asks for work", async || {
            call(&app, "POST", "/api/agent/scan", Some(json!({})))
                .await
                .0
                == StatusCode::OK
        })
        .await;
        assert_eq!(jobs.lock().unwrap()[0]["work"], json!({ "kind": "scan" }));
        // A beat for a job nobody waits for is not heard.
        let (_, v) = call(
            &app,
            "POST",
            "/api/agent/beat",
            Some(json!({ "id": 99, "bytes": 5 })),
        )
        .await;
        assert_eq!(v["heard"], false);
    }
}
