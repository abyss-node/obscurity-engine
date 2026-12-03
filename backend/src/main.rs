// obscurity-engine backend — Axum HTTP server (deployed to Railway).
//
// This file owns only: AppState construction, router assembly, CORS, and
// boot/shutdown. HTTP handlers live in `api.rs` (Phase 1 identity/events/
// me/status) and `handlers.rs` (discovery, tracks, spotify-track, keys).
use axum::{
    routing::{get, post},
    Router,
};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::timeout::TimeoutLayer;
use std::sync::Arc;
use std::time::Duration;

mod api;
mod artist_meta;
mod auth;
mod cache;
mod db;
mod deezer;
mod geo_tags;
mod handlers;
mod lastfm;
mod listenbrainz;
mod metrics;
mod non_music;
mod models;
mod pipeline;
mod ratelimit;
mod split_veto;
mod spotify;
mod utils;

// Outer backstop for the 2026-07-05 incident: one wedged discovery compute
// hung its request forever and, because nothing bounded handler execution
// time, took every other route down with it (Railway still showed "Online").
// This is a coarse limit on top of discovery's own internal budgets — it
// should essentially never fire for a legitimate request (cold computes run
// ~20-25s; heavy users more, but nowhere near this).
const REQUEST_TIMEOUT_SECS: u64 = 120;

use lastfm::LastfmClient;
use listenbrainz::{CandidateSource, ListenBrainzClient};
use spotify::SpotifyClient;

pub struct AppState {
    pub client: Arc<LastfmClient>,
    pub spotify: Option<Arc<SpotifyClient>>,
    // Deezer fan-count veto for South Asian candidates Last.fm undercounts.
    // `None` when DEEZER_VETO=off.
    pub deezer: Option<Arc<deezer::DeezerClient>>,
    // Candidate-generation source (CANDIDATE_SOURCE env). Default `Lastfm` —
    // exactly today's behavior. The lever is flipped in prod only after review.
    pub candidate_source: CandidateSource,
    // ListenBrainz client, wired only when `candidate_source` needs it. `None`
    // for the default `lastfm` source (the blend arm is never constructed).
    pub listenbrainz: Option<Arc<ListenBrainzClient>>,
    // Artist origin lookups (GET /api/artist-meta). Shares the blend arm's
    // MusicBrainz pacer when blend is on, else owns a private client.
    pub artist_meta: artist_meta::ArtistMetaService,
    // Result cache — in-memory by default, Redis-backed when REDIS_URL is set.
    // Keys are namespaced by the callers (`reverse_scrobble:…`, `tracks:…`).
    pub cache: cache::CacheStore,
    // Always-on request counters. Incremented once per handled request; never
    // touch a response. Summarised to the log hourly and at shutdown.
    pub metrics: Arc<metrics::Metrics>,
    // Postgres persistence. `None` when DATABASE_URL is unset (graceful
    // fallback: every feature below hides/no-ops and discovery is unchanged).
    pub db: Option<Arc<db::Db>>,
    // Whether DATABASE_URL / REDIS_URL were set at boot — lets /api/status tell
    // "disabled" (unset) apart from "error" (set-but-unreachable).
    pub db_configured: bool,
    pub redis_configured: bool,
    // Last.fm shared secret for auth.getSession signing. `None` → login is off
    // (POST /api/auth/session returns 503 and the frontend hides the entry).
    pub lastfm_secret: Option<String>,
    // Per-IP token bucket for the write API.
    pub rate_limiter: Arc<ratelimit::RateLimiter>,
}

/// Build the application router (all routes wired to `AppState`). Extracted so
/// integration tests can construct the exact same app; `main` layers CORS on top.
pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(|| async { "ObscurityEngine Backend Alive!" }))
        .route("/api/discovery", get(handlers::discovery_handler))
        .route("/api/discovery/tracks", get(handlers::track_discovery_handler))
        .route("/api/spotify/track", get(handlers::spotify_track_handler))
        .route("/api/keys", post(handlers::contribute_key_handler))
        // ── Phase 1: identity + events + me/* + status ──────────────────────
        .route(
            "/api/auth/session",
            post(api::auth_session_handler).delete(api::auth_logout_handler),
        )
        .route("/api/events", post(api::events_handler))
        .route("/api/me/saved", get(api::me_saved_handler))
        .route(
            "/api/me/data",
            get(api::me_data_handler).delete(api::me_data_delete_handler),
        )
        .route("/api/status", get(api::status_handler))
        .route("/api/artist-meta", get(artist_meta::artist_meta_handler))
        .with_state(state)
        // Coarse outer timeout — see REQUEST_TIMEOUT_SECS above. Applied here
        // (inside build_router) rather than only in main() so it covers every
        // route, including "/", and every caller of build_router (main and
        // the integration tests below build the identical router).
        .layer(TimeoutLayer::new(Duration::from_secs(REQUEST_TIMEOUT_SECS)))
}

/// One blocking liveness probe against the local server: raw std TCP + a
/// hand-rolled HTTP/1.0 GET so it has zero dependence on the tokio runtime or
/// any async client. Returns true if the server sends back ANY bytes.
fn watchdog_probe(addr: &std::net::SocketAddr) -> bool {
    use std::io::{Read, Write};
    let Ok(mut sock) = std::net::TcpStream::connect_timeout(addr, Duration::from_secs(5)) else {
        return false;
    };
    // Read/write timeouts so a starved runtime (connect accepted by the kernel
    // backlog, then silence — the wedge signature) fails the probe instead of
    // hanging the watchdog thread forever.
    let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
    if sock
        .write_all(b"GET / HTTP/1.0\r\nHost: watchdog\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut buf = [0u8; 32];
    matches!(sock.read(&mut buf), Ok(n) if n > 0)
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    // Render's free tier (0.1 CPU) gives this runtime ONE worker thread, so any
    // blocked worker is a whole-process outage. Logged so that is visible.
    println!(
        "Runtime: {} tokio worker thread(s)",
        tokio::runtime::Handle::current().metrics().num_workers()
    );

    // Key pool: prefer a comma-separated LASTFM_API_KEYS (owner keys), fall back
    // to the single LASTFM_API_KEY. User-shared keys are added at runtime via
    // POST /api/keys. More keys = more aggregate Last.fm rate limit = faster
    // cold computes and fewer Error-29 failures.
    let api_keys: Vec<String> = std::env::var("LASTFM_API_KEYS")
        .ok()
        .map(|s| s.split(',').map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).collect::<Vec<_>>())
        .filter(|v: &Vec<String>| !v.is_empty())
        .or_else(|| std::env::var("LASTFM_API_KEY").ok().map(|k| vec![k]))
        .unwrap_or_else(|| vec!["DEMO_KEY".to_string()]);
    println!("Last.fm key pool: {} key(s)", api_keys.len());
    // Optional persistence for user-contributed keys (set KEY_STORE_PATH to a
    // file on a Railway Volume so the opt-in pool survives redeploys).
    let key_store = crate::utils::env_nonempty("KEY_STORE_PATH").map(std::path::PathBuf::from);
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_string());
    let addr = format!("0.0.0.0:{}", port);

    let spotify = match (
        std::env::var("SPOTIFY_CLIENT_ID"),
        std::env::var("SPOTIFY_CLIENT_SECRET"),
    ) {
        (Ok(id), Ok(secret)) => {
            println!("Spotify credentials loaded — preview endpoint enabled");
            Some(Arc::new(SpotifyClient::new(id, secret)))
        }
        _ => {
            println!("Spotify credentials not set — /api/spotify/track will return 404");
            None
        }
    };

    let deezer = deezer::DeezerClient::from_env().map(Arc::new);
    match &deezer {
        Some(d) => println!("Deezer veto: on (fans >= {})", d.veto_fans()),
        None => println!("Deezer veto: disabled (DEEZER_VETO=off)"),
    }

    // Postgres persistence (Phase 1). `None` when DATABASE_URL is unset — the
    // server then behaves exactly as before (graceful fallback). `db_configured`
    // records whether the var was set so /api/status can tell "disabled" (unset)
    // from "error" (set but unreachable).
    let db_configured = crate::utils::env_nonempty("DATABASE_URL").is_some();
    let db = db::Db::connect().await.map(Arc::new);
    if !db_configured {
        println!("Persistence: disabled (DATABASE_URL not set)");
    }

    // Last.fm auth signing secret. Without it, POST /api/auth/session 503s and
    // the frontend hides the login entry.
    let lastfm_secret = crate::utils::env_nonempty("LASTFM_API_SECRET");
    match &lastfm_secret {
        Some(_) => println!("Last.fm auth: enabled (LASTFM_API_SECRET set)"),
        None => println!("Last.fm auth: disabled (LASTFM_API_SECRET not set)"),
    }

    let redis_url = crate::utils::env_nonempty("REDIS_URL");
    let redis_configured = redis_url.is_some();

    // Select the cache backend: Redis when REDIS_URL is set (degrades to a miss
    // if Redis is unreachable), in-memory otherwise. Log the active store.
    let cache_store = match redis_url {
        Some(url) => match cache::RedisStore::new(&url) {
            Ok(store) => {
                if store.ping().await {
                    println!("Cache store: Redis (REDIS_URL set, connected)");
                } else {
                    println!("Cache store: Redis (REDIS_URL set, currently unreachable — will degrade to cache miss until it recovers)");
                }
                cache::CacheStore::Redis(store)
            }
            Err(e) => {
                eprintln!("REDIS_URL is malformed ({e}); falling back to in-memory cache");
                println!("Cache store: in-memory (Redis URL invalid)");
                cache::CacheStore::InMemory(cache::InMemoryStore::new())
            }
        },
        None => {
            println!("Cache store: in-memory (REDIS_URL not set)");
            cache::CacheStore::InMemory(cache::InMemoryStore::new())
        }
    };

    // Candidate source: default `lastfm` (byte-identical to today). Only build
    // the ListenBrainz client when the lever actually selects it, so the default
    // path never constructs the blend arm.
    let candidate_source = CandidateSource::from_env();
    let listenbrainz = if candidate_source.uses_listenbrainz() {
        println!(
            "Candidate source: {} (ListenBrainz blend arm enabled, fail-open, 7-day cache)",
            candidate_source.as_str()
        );
        Some(Arc::new(ListenBrainzClient::new()))
    } else {
        println!("Candidate source: lastfm (default — ListenBrainz not used)");
        None
    };

    let artist_meta = artist_meta::ArtistMetaService::new(
        listenbrainz.clone().unwrap_or_else(|| Arc::new(ListenBrainzClient::new())),
    );

    let metrics = Arc::new(metrics::Metrics::new());
    let rate_limiter = Arc::new(ratelimit::RateLimiter::new());
    let state = Arc::new(AppState {
        client: Arc::new(LastfmClient::with_keys(api_keys, key_store)),
        spotify,
        deezer,
        candidate_source,
        listenbrainz,
        artist_meta,
        cache: cache_store,
        metrics: Arc::clone(&metrics),
        db,
        db_configured,
        redis_configured,
        lastfm_secret,
        rate_limiter: Arc::clone(&rate_limiter),
    });

    // Sweep idle rate-limit buckets every 10 minutes so the map can't grow
    // without bound under IP churn. Cheap; never touches a response.
    let rl_sweep = Arc::clone(&rate_limiter);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(600));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            rl_sweep.sweep();
        }
    });

    // Emit one structured metrics summary line every hour. Interval, not sleep,
    // so ticks don't drift. First (immediate) tick is consumed so the initial
    // all-zero line isn't logged; the shutdown path logs the final snapshot.
    let metrics_interval = Arc::clone(&metrics);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(3600));
        ticker.tick().await; // consume the immediate first tick
        loop {
            ticker.tick().await;
            println!("{}", metrics_interval.summary_line());
        }
    });

    // Liveness watchdog — 2026-07-05 incident: the entire tokio runtime starved
    // (every route AND the hourly metrics task went silent for ~3 days) while
    // Railway still reported "Online", so nothing ever restarted the process.
    // This MUST be a dedicated OS thread using std-only blocking I/O: a tokio
    // task (like the sweep/metrics tasks above) would share the starved runtime
    // and die with it — which is exactly why the in-runtime 120s TimeoutLayer
    // couldn't fire either. The probe counts ANY response bytes as alive (a 500
    // still proves the scheduler runs); zero bytes is the wedge signature. After
    // WATCHDOG_MAX_FAILURES consecutive failures it exits nonzero so Railway's
    // ON_FAILURE restart policy revives us: worst case ~2.5 min down, not days.
    let watchdog_port: u16 = port.parse().unwrap_or(8080);
    std::thread::spawn(move || {
        const WATCHDOG_INTERVAL: Duration = Duration::from_secs(30);
        const WATCHDOG_MAX_FAILURES: u32 = 4;
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], watchdog_port));
        let mut failures: u32 = 0;
        std::thread::sleep(WATCHDOG_INTERVAL); // let the server bind first
        loop {
            if watchdog_probe(&addr) {
                failures = 0;
            } else {
                failures += 1;
                // Best-effort log on a side thread: if blocked stdout/stderr
                // writes are the very thing wedging the runtime, logging inline
                // here would wedge the watchdog too and stop the exit below.
                std::thread::spawn(move || {
                    eprintln!(
                        "WATCHDOG: self-probe failed ({failures}/{WATCHDOG_MAX_FAILURES} consecutive)"
                    );
                });
                if failures >= WATCHDOG_MAX_FAILURES {
                    std::thread::sleep(Duration::from_secs(2)); // give the log a chance to flush
                    std::process::exit(1);
                }
            }
            std::thread::sleep(WATCHDOG_INTERVAL);
        }
    });

    // B2: CORS — use FRONTEND_URL env var; fall back to any localhost in dev
    let cors = match std::env::var("FRONTEND_URL") {
        Ok(url) => match url.parse::<axum::http::HeaderValue>() {
            Ok(origin) => CorsLayer::new()
                .allow_origin(AllowOrigin::exact(origin))
                .allow_methods(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any),
            Err(_) => {
                eprintln!("Warning: FRONTEND_URL is not a valid header value — allowing any origin in dev");
                CorsLayer::new()
                    .allow_origin(tower_http::cors::Any)
                    .allow_methods(tower_http::cors::Any)
                    .allow_headers(tower_http::cors::Any)
            }
        },
        Err(_) => CorsLayer::new()
            .allow_origin(tower_http::cors::Any)
            .allow_methods(tower_http::cors::Any)
            .allow_headers(tower_http::cors::Any),
    };

    let app = build_router(Arc::clone(&state)).layer(cors);

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    println!("Listening on {}", addr);
    // Graceful shutdown on Ctrl-C: emit the final metrics summary so the last
    // run's totals aren't lost between hourly ticks. Falls through immediately
    // if signal registration fails (still logs the snapshot).
    let metrics_shutdown = Arc::clone(&metrics);
    let shutdown = async move {
        let _ = tokio::signal::ctrl_c().await;
        println!("{}", metrics_shutdown.summary_line());
    };
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .unwrap();
}

// ── Integration tests ───────────────────────────────────────────────────────
// Two tiers:
//   * No-DB router tests: exercise the real HTTP layer (oneshot) with
//     persistence OFF, asserting the pinned status codes (400/401/429/503) and
//     the /api/status 3-state shape. These run in every `cargo test`.
//   * Live-Postgres tests: gated on DATABASE_URL. They boot `Db::connect()`
//     against a real Postgres (docker on :5433 in CI) and drive auth session
//     lifecycle (mock Last.fm), events 204/410, dedup, observation batch dedup,
//     dismissal derived writes, and impressions. Skipped cleanly when unset.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use uuid::Uuid;

    /// Nothing listens on port 9, so a background MusicBrainz lookup fails at
    /// once instead of reaching the real service from a test.
    const UNREACHABLE_MB: &str = "http://127.0.0.1:9/";

    fn base_state(
        db: Option<Arc<db::Db>>,
        db_configured: bool,
        lastfm_secret: Option<String>,
        rate_limiter: Arc<ratelimit::RateLimiter>,
    ) -> Arc<AppState> {
        Arc::new(AppState {
            client: Arc::new(LastfmClient::with_keys(vec!["TESTKEY".to_string()], None)),
            spotify: None,
            deezer: None,
            candidate_source: CandidateSource::Lastfm,
            listenbrainz: None,
            artist_meta: artist_meta::ArtistMetaService::build(Arc::new(ListenBrainzClient::with_urls("unused".into(), UNREACHABLE_MB.into())), false),
            cache: cache::CacheStore::InMemory(cache::InMemoryStore::new()),
            metrics: Arc::new(metrics::Metrics::new()),
            db,
            db_configured,
            redis_configured: false,
            lastfm_secret,
            rate_limiter,
        })
    }

    fn no_db_state() -> Arc<AppState> {
        base_state(None, false, None, Arc::new(ratelimit::RateLimiter::new()))
    }

    /// A no-DB state with the ListenBrainz blend arm wired (candidate source
    /// `blend`), optionally forced unhealthy — for the `/api/status` LB states.
    fn blend_state(healthy: bool) -> Arc<AppState> {
        let lb = ListenBrainzClient::new();
        if !healthy {
            lb.mark_unhealthy();
        }
        Arc::new(AppState {
            client: Arc::new(LastfmClient::with_keys(vec!["TESTKEY".to_string()], None)),
            spotify: None,
            deezer: None,
            candidate_source: CandidateSource::Blend,
            listenbrainz: Some(Arc::new(lb)),
            artist_meta: artist_meta::ArtistMetaService::build(Arc::new(ListenBrainzClient::new()), false),
            cache: cache::CacheStore::InMemory(cache::InMemoryStore::new()),
            metrics: Arc::new(metrics::Metrics::new()),
            db: None,
            db_configured: false,
            redis_configured: false,
            lastfm_secret: None,
            rate_limiter: Arc::new(ratelimit::RateLimiter::new()),
        })
    }

    #[tokio::test]
    async fn status_listenbrainz_ok_when_blend_healthy() {
        let (status, json) = status_of(
            build_router(blend_state(true)),
            Request::builder().uri("/api/status").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["listenbrainz"], "ok");
    }

    #[tokio::test]
    async fn status_listenbrainz_error_when_blend_unhealthy() {
        let (_status, json) = status_of(
            build_router(blend_state(false)),
            Request::builder().uri("/api/status").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(json["listenbrainz"], "error");
    }

    async fn status_of(app: Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    use crate::lastfm::test_base::MockLastfmBase;

    fn ev_req(body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/api/events")
            .header("content-type", "application/json")
            .header("x-forwarded-for", "203.0.113.10")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    // ── No-DB router tests ──────────────────────────────────────────────────

    #[tokio::test]
    async fn status_reports_all_disabled_without_config() {
        let app = build_router(no_db_state());
        let (status, json) = status_of(
            app,
            Request::builder().uri("/api/status").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["postgres"], "disabled");
        assert_eq!(json["redis"], "disabled");
        assert_eq!(json["spotify"], "disabled");
        assert_eq!(json["deezer"], "disabled");
        assert_eq!(json["lastfm_auth"], "disabled");
        // Default candidate source is lastfm → LB reports "disabled".
        assert_eq!(json["listenbrainz"], "disabled");
        assert_eq!(json["musicbrainz"], "ok");
        assert_eq!(json["key_pool"]["keys"], 1);
        assert!(json["version"].is_string());
    }

    /// Full handler path with mock Last.fm and mock Deezer: an undercounted
    /// Punjabi star ranks first, the Deezer veto removes it, an out-of-scope
    /// metal band with more fans and an indie Indian act stay, and the list
    /// still fills to 25. Removing the veto call from `score_and_rank` or
    /// passing `None` from the handler fails this test.
    #[tokio::test]
    async fn discovery_handler_applies_deezer_veto_end_to_end() {
        use crate::deezer::testutil::{spawn, Mode};
        use axum::extract::Query;
        use std::collections::HashMap;

        async fn lastfm(Query(q): Query<HashMap<String, String>>) -> axum::Json<serde_json::Value> {
            let method = q.get("method").map(String::as_str).unwrap_or("");
            let v = match method {
                "user.gettopartists" => serde_json::json!({
                    "topartists": {"artist": [{"name": "Seed One", "url": "", "playcount": "500"}],
                                   "@attr": {"total": "1"}}}),
                "user.getinfo" => serde_json::json!({"user": {"playcount": "1000", "artist_count": "100"}}),
                "artist.getsimilar" => {
                    let mut names: Vec<String> = (0..28).map(|i| format!("Band {i}")).collect();
                    names.extend(["Punjabi Star", "Metal Band", "Indie Indian"].map(String::from));
                    let list: Vec<_> = names.iter()
                        .map(|n| serde_json::json!({"name": n, "url": "", "match": "0.9"}))
                        .collect();
                    serde_json::json!({"similarartists": {"artist": list}})
                }
                "artist.getinfo" => {
                    let name = q.get("artist").cloned().unwrap_or_default();
                    let (tags, plays): (Vec<&str>, u64) = match name.as_str() {
                        "Punjabi Star" => (vec!["punjabi", "pop"], 9_000_000),
                        "Metal Band" => (vec!["death metal"], 8_000_000),
                        "Indie Indian" => (vec!["indian", "indie"], 7_000_000),
                        n if n.starts_with("Band ") => (vec![n], 50_000),
                        _ => (vec!["rock"], 50_000),
                    };
                    let tag: Vec<_> = tags.iter().map(|t| serde_json::json!({"name": t})).collect();
                    serde_json::json!({"artist": {"name": name,
                        "stats": {"listeners": "5000", "playcount": plays.to_string(), "userplaycount": "0"},
                        "tags": {"tag": tag}}})
                }
                "artist.gettoptags" => serde_json::json!({"toptags": {"tag": [{"name": "rock"}]}}),
                "tag.gettopartists" => serde_json::json!({"topartists": {"artist": []}}),
                _ => serde_json::json!({"error": 6, "message": "unmocked"}),
            };
            axum::Json(v)
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route("/", get(lastfm));
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap(); });
        let _base = MockLastfmBase::set(addr);

        let (dz_base, dz_hits) = spawn(
            &[("Punjabi Star", 4_208), ("Metal Band", 5_000), ("Indie Indian", 500)],
            Mode::Normal,
        ).await;
        let mut state = no_db_state();
        Arc::get_mut(&mut state).unwrap().deezer =
            Some(Arc::new(deezer::DeezerClient::new(&dz_base, 2000)));
        let app = build_router(state);
        let (status, json) = status_of(
            app,
            Request::builder()
                .uri("/api/discovery?username=someone&period=7day")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let names: Vec<&str> = json["artists"].as_array().unwrap()
            .iter().map(|a| a["name"].as_str().unwrap()).collect();
        assert!(!names.contains(&"Punjabi Star"), "veto not applied: {names:?}");
        assert!(names.contains(&"Metal Band"), "{names:?}");
        assert!(names.contains(&"Indie Indian"), "{names:?}");
        assert_eq!(names.len(), 25, "list must backfill: {names:?}");
        assert_eq!(dz_hits.load(std::sync::atomic::Ordering::SeqCst), 2, "only in-scope names are looked up");
    }

    /// Full handler path with a mock Last.fm: a collab credit page and an alias
    /// page rank among the candidates, their real audiences sit on other pages,
    /// and both are removed while an unrelated artist with no MusicBrainz row is
    /// kept (and queued) and the list still fills to 25. Removing the
    /// `split_veto::run` call from the scoring stage, or passing `None` for the
    /// split config in the handler, fails this test.
    #[tokio::test]
    async fn discovery_handler_applies_split_page_vetoes_end_to_end() {
        use axum::extract::Query;
        use std::collections::HashMap;

        async fn lastfm(Query(q): Query<HashMap<String, String>>) -> axum::Json<serde_json::Value> {
            let method = q.get("method").map(String::as_str).unwrap_or("");
            let v = match method {
                "user.gettopartists" => serde_json::json!({
                    "topartists": {"artist": [{"name": "Seed One", "url": "", "playcount": "500"}],
                                   "@attr": {"total": "1"}}}),
                "user.getinfo" => serde_json::json!({"user": {"playcount": "1000", "artist_count": "100"}}),
                "artist.getsimilar" => {
                    let mut names: Vec<String> = (0..27).map(|i| format!("Band {i}")).collect();
                    names.extend(["Asha Bhosle, Mohammed Rafi", "R.D. Burman", "Fresh Artist"].map(String::from));
                    let list: Vec<_> = names.iter()
                        .map(|n| serde_json::json!({"name": n, "url": "", "match": "0.9"}))
                        .collect();
                    serde_json::json!({"similarartists": {"artist": list}})
                }
                "artist.getinfo" => {
                    let name = q.get("artist").cloned().unwrap_or_default();
                    let autocorrect = q.get("autocorrect").is_some_and(|v| v == "1");
                    // (listeners, mbid, tags)
                    let (listeners, mbid, tags): (u64, &str, Vec<&str>) = match (name.as_str(), autocorrect) {
                        ("Asha Bhosle, Mohammed Rafi", _) => (3_958, "", vec!["bollywood", "hindi", "indian"]),
                        ("Asha Bhosle", true) => (172_778, "", vec!["bollywood", "hindi"]),
                        ("Mohammed Rafi", true) => (137_790, "", vec!["bollywood", "ghazal"]),
                        ("R.D. Burman", _) => (14_851, "m-rd", vec!["bollywood", "hindi"]),
                        ("Rahul Dev Burman", false) => (10_661, "m-rd", vec!["bollywood"]),
                        (n, _) if n.starts_with("Band ") => (5_000, "", vec![n]),
                        _ => (5_000, "", vec!["rock"]),
                    };
                    let tag: Vec<_> = tags.iter().map(|t| serde_json::json!({"name": t})).collect();
                    serde_json::json!({"artist": {"name": name, "mbid": mbid,
                        "stats": {"listeners": listeners.to_string(), "playcount": if name.starts_with("Band ") { "50000" } else { "50000000" }, "userplaycount": "0"},
                        "tags": {"tag": tag}}})
                }
                "artist.gettoptags" => serde_json::json!({"toptags": {"tag": [{"name": "rock"}]}}),
                "tag.gettopartists" => serde_json::json!({"topartists": {"artist": []}}),
                _ => serde_json::json!({"error": 6, "message": "unmocked"}),
            };
            axum::Json(v)
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route("/", get(lastfm));
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap(); });
        let _base = MockLastfmBase::set(addr);

        // A MusicBrainz that holds every request for 5 s, so queued claims are
        // still visible when the response arrives.
        let mb = Router::new().route(
            "/*any",
            get(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                axum::Json(serde_json::json!({"artists": []}))
            }),
        );
        let mb_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mb_url = format!("http://{}/", mb_listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(mb_listener, mb).await.unwrap(); });
        let mut state = no_db_state();
        Arc::get_mut(&mut state).unwrap().artist_meta = artist_meta::ArtistMetaService::build(
            Arc::new(ListenBrainzClient::with_urls("unused".into(), mb_url)),
            false,
        );
        // MusicBrainz already told us R.D. Burman's other names.
        let row = artist_meta::Stored {
            mbid: Some("m-rd".into()),
            entry: models::ArtistMetaEntry::default(),
            fetched_at: chrono::Utc::now(),
            aliases: Some(vec!["Rahul Dev Burman".into(), "Pancham".into()]),
        };
        artist_meta::write_stored(&state, &artist_meta::name_key("R.D. Burman"), &row).await;
        let app = build_router(Arc::clone(&state));
        let (status, json) = status_of(
            app,
            Request::builder()
                .uri("/api/discovery?username=someone&period=7day")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let names: Vec<&str> = json["artists"].as_array().unwrap()
            .iter().map(|a| a["name"].as_str().unwrap()).collect();
        assert!(!names.contains(&"Asha Bhosle, Mohammed Rafi"), "collab veto not applied: {names:?}");
        assert!(!names.contains(&"R.D. Burman"), "alias veto not applied: {names:?}");
        assert!(names.contains(&"Fresh Artist"), "{names:?}");
        assert_eq!(names.len(), 25, "list must backfill: {names:?}");
        let queued = names
            .iter()
            .filter(|n| state.artist_meta.is_in_flight(&artist_meta::name_key(n)))
            .count();
        assert!(queued > 0, "candidates with no MusicBrainz row are queued for the background worker");
        assert!(
            !state.artist_meta.is_in_flight(&artist_meta::name_key("R.D. Burman")),
            "a row with aliases needs no refresh"
        );
    }

    #[tokio::test]
    async fn discovery_nonexistent_user_is_404_not_generic_500() {
        // Last.fm error code 6 on user.gettopartists means "user not found" — a
        // permanent, user-facing failure. Before the F3 fix, seeds.rs stringified
        // every fetch_user_top_artists error into "Failed to fetch top artists:
        // ...", which handlers.rs then always mapped to a 500 "Discovery failed:
        // ..." — and the frontend's busy/rate-limit heuristic matched that wording
        // and told the user Last.fm was rate-limiting them. Lock in the real fix:
        // a nonexistent username now surfaces as 404 with unambiguous wording.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Real Last.fm serves error 6 WITH an HTTP 404 status (verified in prod
        // 2026-07-04) — the tracks test below keeps the legacy 200-with-error-body
        // shape so both transport shapes stay covered.
        let mock = Router::new().route(
            "/",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    axum::Json(serde_json::json!({ "error": 6, "message": "User not found" })),
                )
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        let _base = MockLastfmBase::set(addr);

        let app = build_router(no_db_state());
        let (status, json) = status_of(
            app,
            Request::builder()
                .uri("/api/discovery?username=nosuchuser&period=7day")
                .body(Body::empty())
                .unwrap(),
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        let msg = json["error"].as_str().unwrap_or("").to_lowercase();
        assert!(!msg.contains("rate"), "must not read as a rate-limit failure: {msg}");
        assert!(!msg.contains("failed to fetch"), "must not carry the generic wrapper text: {msg}");
        assert!(msg.contains("not found"), "should clearly say the user wasn't found: {msg}");
    }

    #[tokio::test]
    async fn ytd_seed_collection_parses_weekly_artist_chart() {
        // The "ytd" period sources from user.getweeklyartistchart (an arbitrary
        // from/to aggregated chart, not one of Last.fm's native period buckets —
        // see pipeline/seeds.rs::collect_ytd). Verify parsing + derivation
        // directly: seed count, total_artist_count, total_scrobbles (sum of
        // playcounts, since this endpoint has no @attr.total), and that the
        // highest-playcount artist ends up highest-weighted. One artist has no
        // mbid to confirm the Option field round-trips.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route(
            "/",
            get(|| async {
                axum::Json(serde_json::json!({
                    "weeklyartistchart": {
                        "artist": [
                            { "name": "Alpha", "mbid": "mbid-alpha", "url": "http://last.fm/alpha", "@attr": {"rank":"1"}, "playcount": "50" },
                            { "name": "Beta", "url": "http://last.fm/beta", "@attr": {"rank":"2"}, "playcount": "120" },
                            { "name": "Gamma", "mbid": "mbid-gamma", "url": "http://last.fm/gamma", "@attr": {"rank":"3"}, "playcount": "10" }
                        ],
                        "@attr": { "user": "someuser", "from": "0", "to": "0" }
                    }
                }))
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        let _base = MockLastfmBase::set(addr);

        let client = Arc::new(crate::lastfm::LastfmClient::new("TESTKEY".into()));
        let seeds = crate::pipeline::seeds::collect(&client, "someuser", "ytd")
            .await
            .expect("ytd seed collection should succeed against the mock");

        assert_eq!(seeds.names.len(), 3);
        assert_eq!(seeds.total_artist_count, Some(3));
        assert_eq!(seeds.total_scrobbles, Some(50 + 120 + 10));
        let top_name = seeds
            .names
            .iter()
            .max_by(|a, b| seeds.weights[*a].partial_cmp(&seeds.weights[*b]).unwrap())
            .unwrap();
        assert_eq!(top_name, "Beta", "the highest-playcount artist must end up highest-weighted");
    }

    #[tokio::test]
    async fn discovery_rejects_invalid_period_with_400() {
        // No mock/network needed — period validation happens before any fetch.
        let app = build_router(no_db_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/discovery?username=validuser&period=totally-bogus")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn tracks_discovery_rejects_ytd_period_with_400() {
        // "ytd" is artist-discovery-only (no verified getweeklytrackchart
        // integration) — this 400 is the deliberate, sanctioned fallback, not
        // a regression.
        let app = build_router(no_db_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/discovery/tracks?username=validuser&period=ytd")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn discovery_ytd_nonexistent_user_is_404_not_generic_500() {
        // Mirrors discovery_nonexistent_user_is_404_not_generic_500 above, with
        // period=ytd — proves ytd is accepted past the period-validation check
        // (a rejected period would 400 before ever reaching the mock) and that
        // the F3 error-6-under-404 fix applies to the new weeklyartistchart
        // endpoint too (it reuses get_with_retry, so this is inherited, not
        // separately implemented).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route(
            "/",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    axum::Json(serde_json::json!({ "error": 6, "message": "User not found" })),
                )
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        let _base = MockLastfmBase::set(addr);

        let app = build_router(no_db_state());
        let (status, json) = status_of(
            app,
            Request::builder()
                .uri("/api/discovery?username=nosuchuser&period=ytd")
                .body(Body::empty())
                .unwrap(),
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        let msg = json["error"].as_str().unwrap_or("").to_lowercase();
        assert!(!msg.contains("rate"), "must not read as a rate-limit failure: {msg}");
        assert!(!msg.contains("failed to fetch"), "must not carry the generic wrapper text: {msg}");
        assert!(msg.contains("not found"), "should clearly say the user wasn't found: {msg}");
    }

    #[tokio::test]
    async fn tracks_discovery_nonexistent_user_is_404_not_generic_500() {
        // Mirrors discovery_nonexistent_user_is_404_not_generic_500 above, for
        // the tracks endpoint: before the fast-follow fix, track_seeds.rs
        // stringified every fetch_user_top_tracks error into "Failed to fetch
        // top tracks: ...", which handlers.rs then always mapped to a 500
        // "Track discovery failed: ..." — the frontend's busy/rate-limit
        // heuristic matched that wording and told the user Last.fm was
        // rate-limiting them. Lock in the fix: a nonexistent username on
        // /api/discovery/tracks now surfaces as 404 with unambiguous wording.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route(
            "/",
            get(|| async {
                axum::Json(serde_json::json!({ "error": 6, "message": "User not found" }))
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        let _base = MockLastfmBase::set(addr);

        let app = build_router(no_db_state());
        let (status, json) = status_of(
            app,
            Request::builder()
                .uri("/api/discovery/tracks?username=nosuchuser&period=7day")
                .body(Body::empty())
                .unwrap(),
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        let msg = json["error"].as_str().unwrap_or("").to_lowercase();
        assert!(!msg.contains("rate"), "must not read as a rate-limit failure: {msg}");
        assert!(!msg.contains("failed to fetch"), "must not carry the generic wrapper text: {msg}");
        assert!(msg.contains("not found"), "should clearly say the user wasn't found: {msg}");
    }

    #[tokio::test]
    async fn artist_info_fetch_requests_autocorrect_and_returns_canonical() {
        // LB-sourced candidates carry MB-canonical spellings ("Guns N’ Roses",
        // curly apostrophe); without autocorrect=1 Last.fm serves its separate
        // variant page — tiny listeners (defeats the 25K ceiling) and zero
        // userplaycount (defeats the played-before exclusion). Live prod bug
        // 2026-07-04. Lock in: getinfo always requests autocorrect.
        let captured: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(vec![]));
        let cap = Arc::clone(&captured);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route(
            "/",
            get(move |axum::extract::RawQuery(q): axum::extract::RawQuery| {
                let cap = Arc::clone(&cap);
                async move {
                    cap.lock().unwrap().push(q.unwrap_or_default());
                    axum::Json(serde_json::json!({
                        "artist": {
                            "name": "Guns N' Roses",
                            "stats": {
                                "listeners": "5291432",
                                "playcount": "263000000",
                                "userplaycount": "488"
                            },
                            "tags": { "tag": [{ "name": "hard rock" }] }
                        }
                    }))
                }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        let _base = MockLastfmBase::set(addr);

        let client = crate::lastfm::LastfmClient::new("k".into());
        let info = client
            .fetch_artist_info("Guns N’ Roses", "someuser")
            .await
            .expect("artist info fetch should succeed against the mock");
        // Autocorrect resolves the variant spelling to the canonical page.
        assert_eq!(info.artist.name, "Guns N' Roses");
        assert_eq!(info.artist.stats.listeners, 5_291_432);
        let qs = captured.lock().unwrap().join("&");
        assert!(
            qs.contains("autocorrect=1"),
            "artist.getinfo must request autocorrect=1, got: {qs}"
        );
    }

    #[tokio::test]
    async fn artist_info_fetch_double_encodes_plus_in_names() {
        // Last.fm decodes the query string twice: a correctly encoded "%2B"
        // arrives as "+" and is then read as a space, so "Florence + The
        // Machine" resolved to the variant page "Florence   The Machine"
        // (19.8K listeners, 0 userplaycount) instead of the real one (4.0M).
        // Only "%252B" survives. Mock servers decode once, so assert on the
        // raw query string.
        let captured: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(vec![]));
        let cap = Arc::clone(&captured);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route(
            "/",
            get(move |axum::extract::RawQuery(q): axum::extract::RawQuery| {
                let cap = Arc::clone(&cap);
                async move {
                    cap.lock().unwrap().push(q.unwrap_or_default());
                    axum::Json(serde_json::json!({
                        "artist": {
                            "name": "Florence + the Machine",
                            "stats": { "listeners": "4007565", "playcount": "290819216" },
                            "tags": { "tag": [] }
                        }
                    }))
                }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        let _base = MockLastfmBase::set(addr);

        let client = crate::lastfm::LastfmClient::new("k".into());
        client
            .fetch_artist_info("Florence + the Machine", "someuser")
            .await
            .expect("artist info fetch should succeed against the mock");
        let qs = captured.lock().unwrap().join("&");
        assert!(
            qs.contains("artist=Florence%20%252B%20the%20Machine"),
            "'+' must be double-encoded for Last.fm, got: {qs}"
        );
    }

    // ── Last.fm Pro wall (error 33) is reported honestly ────────────────────
    // Since 2026-12-01 every Last.fm data read answers `{"error":33,"message":
    // "Pro Required"}`. These pin that the server says so (503 + a stable
    // `error_code`) instead of returning an empty 200 "No listening history"
    // or leaking the raw "Error 33" text in a 500.

    /// Start a mock Last.fm that answers every request with `status` + `body`.
    async fn mock_lastfm(status: StatusCode, body: serde_json::Value) -> MockLastfmBase {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route(
            "/",
            get(move || {
                let body = body.clone();
                async move { (status, axum::Json(body)) }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        MockLastfmBase::set(addr)
    }

    fn pro_wall_body() -> serde_json::Value {
        serde_json::json!({ "error": 33, "message": "Pro Required" })
    }

    fn get_req(uri: &str) -> Request<Body> {
        Request::builder().uri(uri).body(Body::empty()).unwrap()
    }

    fn assert_pro_wall_error(status: StatusCode, json: &serde_json::Value, what: &str) {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {json}");
        assert_eq!(json["error_code"], "lastfm_pro_required", "{what}: {json}");
        assert_eq!(json["code"], 503, "{what}: {json}");
        let msg = json["error"].as_str().unwrap_or("");
        assert_eq!(msg, crate::lastfm::PRO_REQUIRED_MESSAGE, "{what}");
        assert!(msg.contains("Pro subscription"), "{what}: {msg}");
        for leak in ["Error 33", "33", "Pro Required", "No listening history", "Discovery failed", "permanent"] {
            assert!(!msg.contains(leak), "{what}: message leaks {leak:?}: {msg}");
        }
    }

    #[tokio::test]
    async fn discovery_pro_wall_is_503_for_every_period() {
        let _base = mock_lastfm(StatusCode::OK, pro_wall_body()).await;
        for period in ["blend", "7day", "overall", "ytd"] {
            let (status, json) = status_of(
                build_router(no_db_state()),
                get_req(&format!("/api/discovery?username=someone&period={period}")),
            )
            .await;
            assert_pro_wall_error(status, &json, period);
        }
    }

    #[tokio::test]
    async fn discovery_pro_wall_under_http_403_is_the_same_503() {
        // Last.fm serves app errors under a 4xx status too (see get_with_retry).
        let _base = mock_lastfm(StatusCode::FORBIDDEN, pro_wall_body()).await;
        for period in ["blend", "1month"] {
            let (status, json) = status_of(
                build_router(no_db_state()),
                get_req(&format!("/api/discovery?username=someone&period={period}")),
            )
            .await;
            assert_pro_wall_error(status, &json, period);
        }
    }

    #[tokio::test]
    async fn discovery_pro_wall_with_custom_key_is_503_too() {
        let _base = mock_lastfm(StatusCode::OK, pro_wall_body()).await;
        for period in ["blend", "7day"] {
            let (status, json) = status_of(
                build_router(no_db_state()),
                get_req(&format!("/api/discovery?username=someone&period={period}&api_key=abcdef0123456789abcdef0123456789")),
            )
            .await;
            assert_pro_wall_error(status, &json, period);
        }
    }

    #[tokio::test]
    async fn tracks_pro_wall_is_503() {
        let _base = mock_lastfm(StatusCode::OK, pro_wall_body()).await;
        for period in ["blend", "7day"] {
            let (status, json) = status_of(
                build_router(no_db_state()),
                get_req(&format!("/api/discovery/tracks?username=someone&period={period}")),
            )
            .await;
            assert_pro_wall_error(status, &json, period);
        }
    }

    #[tokio::test]
    async fn blend_with_every_window_refused_for_another_reason_is_503_upstream_unavailable() {
        // Error 10 (invalid API key) is permanent, not the Pro wall: the blend
        // path skips each window, ends with no seeds, and must not call that
        // "no listening history".
        let _base = mock_lastfm(
            StatusCode::OK,
            serde_json::json!({ "error": 10, "message": "Invalid API key - You must be granted a valid key by last.fm" }),
        )
        .await;
        let (status, json) = status_of(
            build_router(no_db_state()),
            get_req("/api/discovery?username=someone&period=blend"),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
        assert_eq!(json["error_code"], "upstream_unavailable");
        let msg = json["error"].as_str().unwrap_or("");
        assert_eq!(msg, crate::lastfm::UPSTREAM_UNAVAILABLE_MESSAGE);
        assert!(!msg.contains("Invalid API key"), "must not echo the raw upstream text: {msg}");
    }

    #[tokio::test]
    async fn genuinely_empty_history_is_still_a_200_with_the_empty_message() {
        // The distinction this change exists to keep: Last.fm answered, and the
        // user simply has nothing in the window.
        let _base = mock_lastfm(
            StatusCode::OK,
            serde_json::json!({ "topartists": { "artist": [], "@attr": { "user": "someone", "total": "0" } } }),
        )
        .await;
        let (status, json) = status_of(
            build_router(no_db_state()),
            get_req("/api/discovery?username=someone&period=blend"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["artists"], serde_json::json!([]));
        assert!(json["message"].as_str().unwrap_or("").contains("No listening history"), "{json}");
        assert!(json.get("error_code").is_none());
    }

    #[tokio::test]
    async fn unrelated_errors_keep_their_old_shape_without_error_code() {
        // A 400 must not grow an `error_code` key: the field is omitted when None.
        let (status, json) = status_of(
            build_router(no_db_state()),
            get_req("/api/discovery?username=x&period=blend"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(json.get("error_code").is_none(), "{json}");
        assert_eq!(json["code"], 400);
    }

    fn post_key_req(key: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/api/keys")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::json!({ "api_key": key }).to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn key_donation_under_the_pro_wall_blames_last_fm_not_the_key() {
        let _base = mock_lastfm(StatusCode::OK, pro_wall_body()).await;
        let (status, json) = status_of(
            build_router(no_db_state()),
            post_key_req("abcdef0123456789abcdef0123456789"),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
        assert_eq!(json["ok"], false);
        assert_eq!(json["error_code"], "lastfm_pro_required");
        let msg = json["error"].as_str().unwrap_or("");
        assert!(msg.contains("Pro subscription"), "{msg}");
        assert!(!msg.contains("failed Last.fm validation"), "must not say the key is bad: {msg}");
        assert!(!msg.contains("33"), "{msg}");
    }

    #[tokio::test]
    async fn key_donation_with_a_genuinely_bad_key_still_says_validation_failed() {
        let _base = mock_lastfm(
            StatusCode::OK,
            serde_json::json!({ "error": 10, "message": "Invalid API key" }),
        )
        .await;
        let (status, json) = status_of(
            build_router(no_db_state()),
            post_key_req("abcdef0123456789abcdef0123456789"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
        assert_eq!(json["error"], "key failed Last.fm validation");
        assert!(json.get("error_code").is_none());
    }

    #[tokio::test]
    async fn status_reports_lastfm_upstream_degraded_after_error_33() {
        let state = no_db_state();
        let (_s, before) = status_of(build_router(Arc::clone(&state)), get_req("/api/status")).await;
        assert_eq!(before["lastfm_upstream"], "unknown", "no call yet: {before}");
        assert!(before["lastfm_upstream_reason"].is_null());

        let _base = mock_lastfm(StatusCode::OK, pro_wall_body()).await;
        let (s, _) = status_of(
            build_router(Arc::clone(&state)),
            get_req("/api/discovery?username=someone&period=7day"),
        )
        .await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);

        let (status, after) = status_of(build_router(Arc::clone(&state)), get_req("/api/status")).await;
        assert_eq!(status, StatusCode::OK, "the status endpoint itself stays 200");
        assert_eq!(after["lastfm_upstream"], "degraded", "{after}");
        assert_eq!(after["lastfm_upstream_reason"], "pro_required");
    }

    #[tokio::test]
    async fn upstream_state_follows_the_last_response() {
        use crate::lastfm::{TimePeriod, UpstreamState};
        let client = crate::lastfm::LastfmClient::new("k".into());
        assert_eq!(client.upstream_state(), UpstreamState::Unknown);

        {
            let _base = mock_lastfm(StatusCode::OK, pro_wall_body()).await;
            let err = client.fetch_user_top_artists("someone", 5, TimePeriod::SevenDay).await.unwrap_err();
            assert_eq!(
                crate::lastfm::lastfm_unavailable(err.as_ref()),
                Some(&crate::lastfm::LastfmUnavailable::ProRequired)
            );
            assert_eq!(client.upstream_state(), UpstreamState::ProRequired);
        }
        {
            // An unrelated app error (6 = user not found) is no evidence either way.
            let _base = mock_lastfm(StatusCode::OK, serde_json::json!({ "error": 6, "message": "User not found" })).await;
            let _ = client.fetch_user_top_artists("someone", 5, TimePeriod::SevenDay).await;
            assert_eq!(client.upstream_state(), UpstreamState::ProRequired);
        }
        {
            // The wall lifting: a clean success clears it.
            let _base = mock_lastfm(
                StatusCode::OK,
                serde_json::json!({ "topartists": { "artist": [], "@attr": { "total": "0" } } }),
            )
            .await;
            client.fetch_user_top_artists("someone", 5, TimePeriod::SevenDay).await.unwrap();
            assert_eq!(client.upstream_state(), UpstreamState::Ok);
        }
    }

    #[tokio::test]
    async fn events_malformed_body_is_400() {
        let app = build_router(no_db_state());
        let resp = app.oneshot(ev_req("{not json")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn events_unknown_type_is_400() {
        let app = build_router(no_db_state());
        let resp = app
            .oneshot(ev_req(r#"{"type":"frobnicate","rec_id":"11111111-1111-4111-8111-111111111111"}"#))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn events_oversized_body_is_400() {
        let app = build_router(no_db_state());
        let big = format!(r#"{{"type":"share","run_id":"11111111-1111-4111-8111-111111111111","dedup_key":"{}"}}"#, "x".repeat(3000));
        let resp = app.oneshot(ev_req(&big)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn events_save_without_bearer_is_401() {
        // save requires auth; anonymous → 401 (even before the DB gate).
        let app = build_router(no_db_state());
        let resp = app
            .oneshot(ev_req(r#"{"type":"save","rec_id":"11111111-1111-4111-8111-111111111111"}"#))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn events_valid_anonymous_without_db_is_503() {
        // A well-formed anonymous event with persistence off → 503 (never a
        // silent success — the frontend only sends when status says persistence).
        let app = build_router(no_db_state());
        let resp = app
            .oneshot(ev_req(r#"{"type":"share","run_id":"11111111-1111-4111-8111-111111111111"}"#))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn events_rate_limited_is_429_with_retry_after() {
        // Capacity-1 bucket: first request passes the limiter (then 503, no DB),
        // second is throttled → 429 + Retry-After.
        let rl = Arc::new(ratelimit::RateLimiter::with_params(1.0, 0.0));
        let state = base_state(None, false, None, rl);
        let app = build_router(Arc::clone(&state));
        let first = app
            .oneshot(ev_req(r#"{"type":"share","run_id":"11111111-1111-4111-8111-111111111111"}"#))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::SERVICE_UNAVAILABLE);
        let app2 = build_router(state);
        let second = app2
            .oneshot(ev_req(r#"{"type":"share","run_id":"11111111-1111-4111-8111-111111111111"}"#))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(second.headers().get(axum::http::header::RETRY_AFTER).is_some());
    }

    #[tokio::test]
    async fn auth_session_without_secret_is_503() {
        let app = build_router(no_db_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/session")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"token":"abc"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn me_saved_without_bearer_is_401() {
        let app = build_router(no_db_state());
        let resp = app
            .oneshot(Request::builder().uri("/api/me/saved").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn logout_without_bearer_is_204() {
        let app = build_router(no_db_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/auth/session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    // ── Live-Postgres tests (gated on DATABASE_URL) ─────────────────────────

    fn have_db() -> bool {
        crate::utils::env_nonempty("DATABASE_URL").is_some()
    }

    async fn connect_db_or_skip(name: &str) -> Option<Arc<db::Db>> {
        if !have_db() {
            eprintln!("DATABASE_URL unset — skipping {name}");
            return None;
        }
        match db::Db::connect().await {
            Some(db) => Some(Arc::new(db)),
            None => {
                eprintln!("DATABASE_URL set but connect failed — skipping {name}");
                None
            }
        }
    }

    fn rec_uuid() -> Uuid {
        Uuid::new_v4()
    }

    fn run_record(user_id: Option<Uuid>) -> db::RunRecord {
        db::RunRecord {
            run_id: Uuid::new_v4(),
            user_id,
            username: format!("u{}", Uuid::new_v4().simple()),
            period: "1month".into(),
            appetite: "balanced".into(),
            depth_score: 42.0,
            active_seed_count: 30,
            top_genres: serde_json::json!([]),
        }
    }

    #[tokio::test]
    async fn live_session_lifecycle() {
        let Some(db) = connect_db_or_skip("live_session_lifecycle").await else { return };
        let username = format!("user{}", Uuid::new_v4().simple());
        // upsert is idempotent → same id twice.
        let id1 = db.upsert_user(&username).await.unwrap();
        let id2 = db.upsert_user(&username).await.unwrap();
        assert_eq!(id1, id2, "normalized username upserts to the same synthetic id");

        let token = auth::mint_token();
        let expires = chrono::Utc::now() + chrono::Duration::days(auth::SESSION_TTL_DAYS);
        db.create_session(id1, &token.hash, expires).await.unwrap();
        // Lookup by hash resolves the user.
        let who = db.lookup_session(&token.hash).await.expect("session resolves");
        assert_eq!(who.user_id, id1);
        // Delete → gone.
        db.delete_session(&token.hash).await.unwrap();
        assert!(db.lookup_session(&token.hash).await.is_none(), "deleted session no longer resolves");

        // Expired sessions never resolve.
        let expired = auth::mint_token();
        let past = chrono::Utc::now() - chrono::Duration::days(1);
        db.create_session(id1, &expired.hash, past).await.unwrap();
        assert!(db.lookup_session(&expired.hash).await.is_none(), "expired session rejected");
    }

    #[tokio::test]
    async fn live_auth_session_handler_with_mock_lastfm() {
        let Some(db) = connect_db_or_skip("live_auth_session_handler").await else { return };

        // Spin a mock Last.fm returning a canned auth.getSession session.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route(
            "/",
            get(|| async {
                axum::Json(serde_json::json!({
                    "session": { "name": "MockUser", "key": "sk_123", "subscriber": 0 }
                }))
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        let _base = MockLastfmBase::set(addr);

        let state = base_state(Some(Arc::clone(&db)), true, Some("secret".into()), Arc::new(ratelimit::RateLimiter::new()));

        // POST /api/auth/session → 200 with a session token.
        let app = build_router(Arc::clone(&state));
        let (status, json) = status_of(
            app,
            Request::builder()
                .method("POST")
                .uri("/api/auth/session")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"token":"cb_token"}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["username"], "MockUser");
        let token = json["session_token"].as_str().unwrap().to_string();
        assert_eq!(token.len(), 64);

        // The token authorizes a personal read.
        let app = build_router(Arc::clone(&state));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/me/saved")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Logout revokes it.
        let app = build_router(Arc::clone(&state));
        let logout = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/auth/session")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logout.status(), StatusCode::NO_CONTENT);

        let app = build_router(Arc::clone(&state));
        let after = app
            .oneshot(
                Request::builder()
                    .uri("/api/me/saved")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(after.status(), StatusCode::UNAUTHORIZED, "revoked token no longer authorizes");
    }

    #[tokio::test]
    async fn live_events_204_and_410() {
        let Some(db) = connect_db_or_skip("live_events_204_and_410").await else { return };
        // Persist a fresh run + rec so a click has a valid, in-TTL target.
        let run = run_record(None);
        let run_id = run.run_id;
        let rec_id = rec_uuid();
        let recs = vec![db::RecRecord {
            rec_id,
            artist_name: "Fresh Artist".into(),
            artist_name_norm: utils::normalize_artist_name("Fresh Artist"),
            rank: 1,
            conviction_score: 100,
            composite_score: 1.0,
            total_listeners: 1234,
        }];
        db.test_persist_run(run, recs, vec![]).await.unwrap();

        let state = base_state(Some(Arc::clone(&db)), true, None, Arc::new(ratelimit::RateLimiter::new()));

        // 204 on a valid anonymous click_listen against the fresh rec.
        let app = build_router(Arc::clone(&state));
        let resp = app
            .oneshot(ev_req(&format!(
                r#"{{"type":"click_listen","rec_id":"{rec_id}","target":"lastfm"}}"#
            )))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        // 410 on an unknown rec_id.
        let app = build_router(Arc::clone(&state));
        let unknown = rec_uuid();
        let resp = app
            .oneshot(ev_req(&format!(
                r#"{{"type":"click_listen","rec_id":"{unknown}","target":"lastfm"}}"#
            )))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::GONE);

        // 410 on an expired rec (created 25h ago).
        let old_run = run_record(None);
        let old_rec = rec_uuid();
        db.test_insert_backdated_rec(old_rec, old_run, "Old Artist", 25 * 3600)
            .await
            .unwrap();
        let app = build_router(Arc::clone(&state));
        let resp = app
            .oneshot(ev_req(&format!(
                r#"{{"type":"click_listen","rec_id":"{old_rec}","target":"lastfm"}}"#
            )))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::GONE, "expired rec → 410");

        let _ = run_id; // silence unused when assertions above suffice
    }

    #[tokio::test]
    async fn live_event_dedup_and_save_derived() {
        let Some(db) = connect_db_or_skip("live_event_dedup_and_save_derived").await else { return };
        let username = format!("user{}", Uuid::new_v4().simple());
        let user_id = db.upsert_user(&username).await.unwrap();
        let run = run_record(Some(user_id));
        let rec_id = rec_uuid();
        let recs = vec![db::RecRecord {
            rec_id,
            artist_name: "Saved Artist".into(),
            artist_name_norm: utils::normalize_artist_name("Saved Artist"),
            rank: 1,
            conviction_score: 50,
            composite_score: 2.0,
            total_listeners: 999,
        }];
        db.test_persist_run(run, recs, vec![]).await.unwrap();

        // Two identical save events with the same dedup_key → one events row.
        let mk = || db::EventRecord {
            id: Uuid::new_v4(),
            run_id: None,
            rec_id: Some(rec_id),
            user_id: Some(user_id),
            event_type: "save".into(),
            target: None,
            dedup_key: Some("dk-1".into()),
            derived: Some(db::Derived::Save {
                rec_id,
                artist_name: "Saved Artist".into(),
                artist_name_norm: utils::normalize_artist_name("Saved Artist"),
            }),
        };
        db.test_process_event(mk()).await.unwrap();
        db.test_process_event(mk()).await.unwrap();
        assert_eq!(db.test_count_events(rec_id, "save").await, 1, "dedup_key collapses to one event");

        // The save derived-write is reflected in /api/me/saved.
        let saved = db.saved_list(user_id).await.unwrap();
        let arr = saved["saved"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], "Saved Artist");

        // dismiss derived-write lands in the dismissed set.
        db.test_process_event(db::EventRecord {
            id: Uuid::new_v4(),
            run_id: None,
            rec_id: Some(rec_id),
            user_id: Some(user_id),
            event_type: "dismiss".into(),
            target: None,
            dedup_key: None,
            derived: Some(db::Derived::Dismiss {
                rec_id,
                artist_name: "Saved Artist".into(),
                artist_name_norm: utils::normalize_artist_name("Saved Artist"),
            }),
        })
        .await
        .unwrap();
        let dismissed = db.dismissed_norms(user_id).await;
        assert!(dismissed.contains(&utils::normalize_artist_name("Saved Artist")));
    }

    #[tokio::test]
    async fn live_observation_batch_dedup() {
        let Some(db) = connect_db_or_skip("live_observation_batch_dedup").await else { return };
        let norm = format!("artist{}", Uuid::new_v4().simple());
        let obs = vec![
            db::ObsRecord { artist_name_norm: norm.clone(), mbid: None, listeners: 100 },
            db::ObsRecord { artist_name_norm: norm.clone(), mbid: None, listeners: 200 },
        ];
        // First run: two same-day observations for one artist → one row.
        db.test_persist_run(run_record(None), vec![], obs).await.unwrap();
        assert_eq!(db.test_count_observations(&norm).await, 1, "one row per artist/day within a run");

        // Second run same day → still one row (ON CONFLICT DO NOTHING).
        let obs2 = vec![db::ObsRecord { artist_name_norm: norm.clone(), mbid: None, listeners: 300 }];
        db.test_persist_run(run_record(None), vec![], obs2).await.unwrap();
        assert_eq!(db.test_count_observations(&norm).await, 1, "no new row for the same day across runs");
    }

    #[tokio::test]
    async fn live_impression_on_cache_hit() {
        let Some(db) = connect_db_or_skip("live_impression_on_cache_hit").await else { return };
        let run = run_record(None);
        let run_id = run.run_id;
        db.test_persist_run(run, vec![], vec![]).await.unwrap();
        db.enqueue_impression(run_id);
        db.test_drain().await;
        assert!(db.test_count_impressions(run_id).await >= 1, "cache-hit impression recorded");
    }
}
