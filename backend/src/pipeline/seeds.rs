/// Phase 1: collect seed artists from the user's Last.fm history.
///
/// "Seeds" are the user's most-listened artists, used as the starting points
/// for the discovery graph traversal in subsequent phases.
///
/// Three collection strategies:
/// - "blend" mode: fetches all 6 time windows in parallel, normalises
///   each window's playcounts to a per-week rate, and merges them so that
///   recent listening weighs more heavily than historical plays.
/// - single-period mode: one gettopartists call, weighted by log2(playcount).
/// - "ytd" mode: one getweeklyartistchart call over Jan 1 → now, weighted by
///   log2(playcount) like single-period (see collect_ytd).
use std::collections::HashMap;
use std::sync::Arc;
use futures::stream::{FuturesUnordered, StreamExt};
use crate::lastfm::{LastfmClient, LastfmUnavailable, TimePeriod, is_transient_error, is_user_not_found_error, lastfm_unavailable};
use crate::utils::parse_period;

const MAX_SEEDS: usize = 100;

/// Strip a YouTube-Music-scrobbler artifact: some scrobblers submit the raw
/// YouTube channel title (e.g. "Ulver - Topic") instead of the artist name.
/// That name then fails artist.getsimilar (no match, no autocorrect for this
/// path) and the seed contributes nothing — for accounts whose library is
/// dominated by these, discovery collapses to near-empty. Only a trailing
/// " - Topic" (or its en-dash variant) suffix is stripped, case-insensitively
/// — a real artist named "Topic" (the German DJ) is left untouched since the
/// match requires something before the separator.
fn normalize_seed_name(name: &str) -> String {
    let trimmed = name.trim();
    for suffix in [" - Topic", " \u{2013} Topic"] {
        let suffix_chars: Vec<char> = suffix.chars().collect();
        let name_chars: Vec<char> = trimmed.chars().collect();
        if name_chars.len() > suffix_chars.len() {
            let tail_start = name_chars.len() - suffix_chars.len();
            let tail: String = name_chars[tail_start..].iter().collect();
            if tail.eq_ignore_ascii_case(suffix) {
                let head: String = name_chars[..tail_start].iter().collect();
                return head.trim().to_string();
            }
        }
    }
    trimmed.to_string()
}

/// Accumulate one seed occurrence into `weights`/`names`, merging by summing
/// weight if `name` was already seen — this can happen post-normalization,
/// e.g. "Ulver - Topic" and a real "Ulver" scrobble collapsing to the same
/// key. First-seen order is preserved in `names`.
fn accumulate_seed(weights: &mut HashMap<String, f64>, names: &mut Vec<String>, name: String, weight: f64) {
    if let Some(existing) = weights.get_mut(&name) {
        *existing += weight;
    } else {
        names.push(name.clone());
        weights.insert(name, weight);
    }
}

pub struct Seeds {
    /// artist_name → blended weight (higher = stronger taste signal)
    pub weights: HashMap<String, f64>,
    /// Ordered by weight, descending — preserves iteration order for Phase 2
    pub names: Vec<String>,
    /// User's total distinct artist count (from gettopartists @attr.total).
    /// Used to compute the underexplored-novelty threshold. None if unavailable.
    pub total_artist_count: Option<u64>,
    /// Lifetime-scrobble-equivalent derived for windowed periods that don't
    /// natively expose a totals attr; None for periods where it isn't computed.
    /// Currently only populated by collect_ytd (sum of the chart's playcounts).
    pub total_scrobbles: Option<u64>,
}

pub async fn collect(
    client: &Arc<LastfmClient>,
    username: &str,
    period_str: &str,
) -> Result<Seeds, Box<dyn std::error::Error + Send + Sync>> {
    if period_str == "blend" {
        collect_blend(client, username).await
    } else if period_str == "ytd" {
        collect_ytd(client, username).await
    } else {
        collect_single(client, username, period_str).await
    }
}

/// Fetches all 6 time windows concurrently.
/// Each window is weighted by 7/days so playcounts normalise to "plays per week"
/// before being summed — preventing the "overall" window (years of data) from
/// drowning out the recency signal from the 7-day window.
async fn collect_blend(
    client: &Arc<LastfmClient>,
    username: &str,
) -> Result<Seeds, Box<dyn std::error::Error + Send + Sync>> {
    let blend_periods: [(TimePeriod, f64); 6] = [
        (TimePeriod::SevenDay,    1.0),
        (TimePeriod::OneMonth,    7.0 / 30.0),
        (TimePeriod::ThreeMonth,  7.0 / 90.0),
        (TimePeriod::SixMonth,    7.0 / 180.0),
        (TimePeriod::TwelveMonth, 7.0 / 365.0),
        (TimePeriod::Overall,     7.0 / 1095.0),
    ];

    let mut period_futures = FuturesUnordered::new();
    for (period, factor) in &blend_periods {
        let client = Arc::clone(client);
        let username = username.to_string();
        let period = *period;
        let factor = *factor;
        period_futures.push(tokio::spawn(async move {
            let result = client.fetch_user_top_artists(&username, 200, period).await;
            (result, factor)
        }));
    }

    let mut merged: HashMap<String, f64> = HashMap::new();
    // Track the largest @attr.total across all windows. The Overall window has the
    // most distinct artists, so its total is the lifetime distinct-artist count.
    let mut max_total: Option<u64> = None;
    // Why windows were skipped, and whether any window answered at all. When
    // none answered and some were refused, the seed set is empty because
    // Last.fm refused us, not because the user has no history.
    let mut refused: Option<LastfmUnavailable> = None;
    let mut windows_ok = 0usize;
    while let Some(task_result) = period_futures.next().await {
        match task_result {
            Ok((Ok(response), factor)) => {
                windows_ok += 1;
                if let Some(attr) = response.topartists.attr.as_ref() {
                    if let Ok(total) = attr.total.parse::<u64>() {
                        max_total = Some(max_total.map_or(total, |m| m.max(total)));
                    }
                }
                for artist in response.topartists.artist.into_iter().take(MAX_SEEDS) {
                    let plays = artist.playcount.as_ref()
                        .and_then(|p| p.parse::<f64>().ok())
                        .unwrap_or(1.0)
                        .max(1.0);
                    // log2 compresses the range so a 10,000-play artist
                    // doesn't completely overshadow a 100-play one
                    let name = normalize_seed_name(&artist.name);
                    *merged.entry(name).or_insert(0.0) += plays.log2().max(1.0) * factor;
                }
            }
            // A transient failure on any window would silently drop its recency
            // signal and reshape the whole seed set — fail-closed instead.
            Ok((Err(e), _factor)) => {
                if is_transient_error(e.as_ref()) {
                    return Err(format!("top-artists window fetch failed: {}", e).into());
                }
                eprintln!("BLEND: skipping a window (permanent error: {})", e);
                if !is_user_not_found_error(e.as_ref()) {
                    refused = Some(LastfmUnavailable::merge(
                        refused.take(),
                        LastfmUnavailable::from_window_error(e.as_ref()),
                    ));
                }
            }
            Err(e) => return Err(format!("top-artists window task failed: {}", e).into()),
        }
    }

    let mut sorted: Vec<(String, f64)> = merged.into_iter().collect();
    // Tiebreak by name so equal-weight seeds at the truncation boundary are stable.
    sorted.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    sorted.truncate(MAX_SEEDS);

    if sorted.is_empty() {
        if windows_ok == 0 {
            if let Some(refused) = refused {
                return Err(Box::new(refused));
            }
        }
        return Err("No listening history found for this user.".into());
    }

    let mut weights = HashMap::new();
    let mut names = Vec::new();
    for (name, weight) in sorted {
        weights.insert(name.clone(), weight);
        names.push(name);
    }

    println!("BLEND: {} merged seeds across all periods", names.len());
    Ok(Seeds { weights, names, total_artist_count: max_total, total_scrobbles: None })
}

async fn collect_single(
    client: &Arc<LastfmClient>,
    username: &str,
    period_str: &str,
) -> Result<Seeds, Box<dyn std::error::Error + Send + Sync>> {
    let period = parse_period(period_str);
    let response = client
        .fetch_user_top_artists(username, 200, period)
        .await
        .map_err(|e| {
            // A "user not found" error is permanent and user-facing on its own
            // terms — propagate it unchanged (preserving downcastability) so
            // the handler can surface a 404 instead of folding it into the
            // generic "Failed to fetch..." string every other error gets.
            if is_user_not_found_error(e.as_ref()) || lastfm_unavailable(e.as_ref()).is_some() {
                e
            } else {
                format!("Failed to fetch top artists: {}", e).into()
            }
        })?;

    // Read the distinct-artist total before consuming the artist vec.
    let total_artist_count = response.topartists.attr.as_ref()
        .and_then(|a| a.total.parse::<u64>().ok());

    let top_artists = response.topartists.artist;
    if top_artists.is_empty() {
        return Err("No listening history found for this user.".into());
    }

    let mut weights = HashMap::new();
    let mut names = Vec::new();
    for artist in top_artists.into_iter().take(MAX_SEEDS) {
        let plays = artist.playcount.as_ref()
            .and_then(|p| p.parse::<f64>().ok())
            .unwrap_or(1.0)
            .max(1.0);
        let name = normalize_seed_name(&artist.name);
        accumulate_seed(&mut weights, &mut names, name, plays.log2().max(1.0));
    }

    println!("SEEDS: {} seeds from user.gettopartists ({})", names.len(), period_str);
    Ok(Seeds { weights, names, total_artist_count, total_scrobbles: None })
}

/// "ytd" collection: aggregates the whole year (Jan 1 → now) into one chart via
/// `user.getweeklyartistchart`'s arbitrary from/to range, rather than one of
/// Last.fm's native period buckets. Mirrors collect_single's structure and
/// error handling; differs in the source endpoint and in deriving
/// total_artist_count/total_scrobbles directly from the chart (no @attr.total
/// on this endpoint, unlike gettopartists).
async fn collect_ytd(
    client: &Arc<LastfmClient>,
    username: &str,
) -> Result<Seeds, Box<dyn std::error::Error + Send + Sync>> {
    let (from, to) = crate::utils::ytd_range();
    let response = client
        .fetch_user_weekly_artist_chart(username, from, to)
        .await
        .map_err(|e| {
            if is_user_not_found_error(e.as_ref()) || lastfm_unavailable(e.as_ref()).is_some() {
                e
            } else {
                format!("Failed to fetch weekly artist chart: {}", e).into()
            }
        })?;

    let mut chart_artists = response.weeklyartistchart.artist;
    if chart_artists.is_empty() {
        return Err("No listening history found for this user.".into());
    }

    // weeklyartistchart carries no @attr.total (unlike gettopartists) — derive
    // the underexplored-threshold inputs directly from the chart: distinct
    // artist count is the entry count, lifetime-scrobble-equivalent is the sum
    // of this window's playcounts. Sorted defensively by playcount descending
    // before truncating to MAX_SEEDS, consistent with "top N by playcount".
    chart_artists.sort_by(|a, b| {
        let pa: f64 = a.playcount.parse().unwrap_or(0.0);
        let pb: f64 = b.playcount.parse().unwrap_or(0.0);
        pb.partial_cmp(&pa).unwrap_or(std::cmp::Ordering::Equal)
    });

    let total_artist_count = Some(chart_artists.len() as u64);
    let total_scrobbles = Some(
        chart_artists.iter()
            .filter_map(|a| a.playcount.parse::<u64>().ok())
            .sum::<u64>()
    );

    let mut weights = HashMap::new();
    let mut names = Vec::new();
    for artist in chart_artists.into_iter().take(MAX_SEEDS) {
        let plays = artist.playcount.parse::<f64>().unwrap_or(1.0).max(1.0);
        let name = normalize_seed_name(&artist.name);
        accumulate_seed(&mut weights, &mut names, name, plays.log2().max(1.0));
    }

    println!("SEEDS: {} seeds from user.getweeklyartistchart (ytd)", names.len());
    Ok(Seeds { weights, names, total_artist_count, total_scrobbles })
}

#[cfg(test)]
mod topic_suffix_tests {
    use super::*;

    #[test]
    fn strips_topic_suffix_case_insensitive() {
        assert_eq!(normalize_seed_name("Ulver - Topic"), "Ulver");
        assert_eq!(normalize_seed_name("Ulver - topic"), "Ulver");
        assert_eq!(normalize_seed_name("Acid Bath - Topic"), "Acid Bath");
        assert_eq!(normalize_seed_name("Ulver"), "Ulver");
        // The DJ named "Topic" is a standalone name, not a suffix match — untouched.
        assert_eq!(normalize_seed_name("Topic"), "Topic");
    }

    #[test]
    fn en_dash_topic_suffix_variant_is_stripped() {
        assert_eq!(normalize_seed_name("Ulver \u{2013} Topic"), "Ulver");
    }

    #[test]
    fn youtube_topic_seeds_merge_with_the_real_artist() {
        // "Ulver - Topic" and "Ulver" must collapse into one seed (summed
        // weight); "Topic" the artist and "Acid Bath - Topic" must not.
        let inputs: [(&str, f64); 4] = [
            ("Ulver - Topic", 10.0),
            ("Ulver", 5.0),
            ("Acid Bath - Topic", 3.0),
            ("Topic", 2.0),
        ];
        let mut weights: HashMap<String, f64> = HashMap::new();
        let mut names: Vec<String> = Vec::new();
        for (raw, weight) in inputs {
            let name = normalize_seed_name(raw);
            accumulate_seed(&mut weights, &mut names, name, weight);
        }
        assert_eq!(
            names,
            vec!["Ulver".to_string(), "Acid Bath".to_string(), "Topic".to_string()],
            "one merged entry for Ulver, Acid Bath untouched, Topic-the-DJ survives"
        );
        assert_eq!(weights.len(), 3);
        assert_eq!(weights["Ulver"], 15.0, "10 (Topic variant) + 5 (real) merged");
        assert_eq!(weights["Acid Bath"], 3.0);
        assert_eq!(weights["Topic"], 2.0);
    }
}

#[cfg(test)]
mod pro_wall_tests {
    use super::*;
    use crate::lastfm::test_base::MockLastfmBase;
    use axum::extract::Query;
    use axum::routing::get;
    use axum::Router;

    /// Mock Last.fm: the 7day window answers with one artist, every other
    /// window answers error 33.
    async fn mock_only_7day_answers() -> MockLastfmBase {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route(
            "/",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                if q.get("period").map(String::as_str) == Some("7day") {
                    axum::Json(serde_json::json!({
                        "topartists": {
                            "artist": [{ "name": "Some Band", "url": "https://www.last.fm/music/Some+Band", "playcount": "40" }],
                            "@attr": { "user": "u", "total": "1" }
                        }
                    }))
                } else {
                    axum::Json(serde_json::json!({ "error": 33, "message": "Pro Required" }))
                }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        MockLastfmBase::set(addr)
    }

    #[tokio::test]
    async fn blend_keeps_going_when_only_some_windows_hit_the_wall() {
        // Partial refusal is the pre-existing "skip permanent errors" behavior;
        // only a total refusal is reported as the wall.
        let _base = mock_only_7day_answers().await;
        let client = Arc::new(LastfmClient::new("k".into()));
        let seeds = collect(&client, "u", "blend").await.expect("one answering window is enough");
        assert_eq!(seeds.names, vec!["Some Band".to_string()]);
    }

    #[tokio::test]
    async fn blend_where_every_window_hits_the_wall_errors_instead_of_reading_as_empty() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = Router::new().route(
            "/",
            get(|| async { axum::Json(serde_json::json!({ "error": 33, "message": "Pro Required" })) }),
        );
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        let _base = MockLastfmBase::set(addr);
        let client = Arc::new(LastfmClient::new("k".into()));
        let err = match collect(&client, "u", "blend").await {
            Ok(_) => panic!("must not succeed"),
            Err(e) => e,
        };
        assert_eq!(lastfm_unavailable(err.as_ref()), Some(&LastfmUnavailable::ProRequired));
        assert!(!err.to_string().contains("No listening history"));
    }

    #[test]
    fn pro_wall_wins_the_merged_verdict_over_a_generic_refusal() {
        let generic = LastfmUnavailable::Other("HTTP 403".into());
        assert_eq!(
            LastfmUnavailable::merge(Some(generic.clone()), LastfmUnavailable::ProRequired),
            LastfmUnavailable::ProRequired
        );
        assert_eq!(
            LastfmUnavailable::merge(Some(LastfmUnavailable::ProRequired), generic.clone()),
            LastfmUnavailable::ProRequired
        );
        assert_eq!(LastfmUnavailable::merge(None, generic.clone()), generic);
    }
}
