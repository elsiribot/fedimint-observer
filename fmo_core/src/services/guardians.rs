use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context};
use deadpool_postgres::Pool;
use fedimint_api_client::api::{DynGlobalApi, FederationApiExt, StatusResponse};
use fedimint_core::config::{ClientConfig, FederationId};
use fedimint_core::encoding::{Decodable, Encodable};
use fedimint_core::endpoint_constants::STATUS_ENDPOINT;
use fedimint_core::module::ApiRequestErased;
use fedimint_core::net::api_announcement::SignedApiAnnouncement;
use fedimint_core::secp256k1::PublicKey;
use fedimint_core::util::SafeUrl;
use fedimint_core::{NumPeers, PeerId};
use fmo_api_types::{
    FederationHealth, GuardianHealth, GuardianHealthLatest, GuardianLane, GuardianTimeline,
    TimeInterval,
};
use futures::future::join_all;
use postgres_from_row::FromRow;

use crate::api::consensus::build_indexes_concurrently;
use crate::observer::FederationObserver;
use crate::query::query;

/// Wallet module endpoint used to measure guardian API latency and block
/// height. Inlined from `fedimint-wallet-common` so core doesn't depend on a
/// module crate; the endpoint name is part of the wallet module's stable API.
const BLOCK_COUNT_LOCAL_ENDPOINT: &str = "block_count_local";

/// How far before a recompute boundary the live/incremental interval passes
/// reach back, so the first poll after the boundary has the LAG/LEAD neighbours
/// the despike rule needs (poll cadence is ~60s, so 15 min ≈ 15 polls of
/// context). Any interval computed in this overlap that also exists in the
/// finalized store is reconciled by the query-time merge, so the overlap is
/// harmless.
const INTERVAL_CONTEXT: chrono::Duration = chrono::Duration::minutes(15);

/// One outage-timeline interval as produced by the SQL passes and stored in
/// `guardian_intervals`. `kind` is `offline`/`lagging` for a specific guardian,
/// or `inoperable` (with the sentinel `guardian_id = -1`, as it belongs to no
/// single guardian) for the federation-wide sub-threshold windows.
#[derive(FromRow, Clone)]
struct IntervalRow {
    guardian_id: i32,
    kind: String,
    start_time: chrono::NaiveDateTime,
    end_time: chrono::NaiveDateTime,
}

/// Builds the covering indexes the per-federation health queries are answered
/// from, then drops the plain `(federation_id, time)` index from v0 that the
/// covering one supersedes (same key, so every query that used it can use the
/// replacement). Runs once, in the background at startup: on a multi-GB table
/// the `CONCURRENTLY` builds take minutes but never block the health pollers'
/// inserts.
///
/// `INCLUDE` can't hold an expression like `status IS NOT NULL`, so answered
/// polls get their own partial index rather than an extra column; queries that
/// need "all polls" and "answered polls" read one index each.
pub(crate) async fn ensure_guardian_health_indexes(pool: &Pool) {
    const INDEXES: &[(&str, &str)] = &[
        (
            "guardian_health_federation_time_cover",
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS guardian_health_federation_time_cover \
             ON guardian_health (federation_id, time) INCLUDE (guardian_id, latency_ms)",
        ),
        (
            "guardian_health_online",
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS guardian_health_online \
             ON guardian_health (federation_id, time) INCLUDE (guardian_id, latency_ms) \
             WHERE status IS NOT NULL",
        ),
    ];

    build_indexes_concurrently(pool, INDEXES).await;

    let conn = match pool.get().await {
        Ok(conn) => conn,
        Err(e) => {
            tracing::warn!("Could not get a connection to drop superseded index: {e:?}");
            return;
        }
    };

    // A failed or interrupted build leaves no valid replacement; keep the old
    // index until there is one.
    let replacement_valid: bool = match conn
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_class c
                 JOIN pg_index i ON i.indexrelid = c.oid
                 WHERE c.relname = 'guardian_health_federation_time_cover' AND i.indisvalid
             )",
            &[],
        )
        .await
    {
        Ok(row) => row.get(0),
        Err(e) => {
            tracing::warn!("Could not check guardian_health_federation_time_cover: {e:?}");
            return;
        }
    };
    if !replacement_valid {
        return;
    }

    if let Err(e) = conn
        .execute(
            "DROP INDEX CONCURRENTLY IF EXISTS guardian_health_federation_time",
            &[],
        )
        .await
    {
        tracing::warn!("Could not drop superseded index guardian_health_federation_time: {e:?}");
    }
}

/// Coalesces `[start, end)` intervals (epoch seconds): sorts by start and fuses
/// any that touch or overlap (`start <= prev_end`, end-exclusive so adjacency
/// merges). This is what stitches a finalized interval that reaches the
/// recompute boundary to the live interval that continues past it into one run.
fn merge_intervals(mut intervals: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    intervals.sort_unstable_by_key(|(start, _)| *start);
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(intervals.len());
    for (start, end) in intervals {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Clips merged intervals to `[lo, hi)` and drops any that become empty, into
/// the public `TimeInterval` shape.
fn clip_intervals(intervals: Vec<(i64, i64)>, lo: i64, hi: i64) -> Vec<TimeInterval> {
    intervals
        .into_iter()
        .filter_map(|(start, end)| {
            let start = start.max(lo);
            let end = end.min(hi);
            (start < end).then_some(TimeInterval { start, end })
        })
        .collect()
}

impl FederationObserver {
    pub async fn monitor_health(
        &self,
        federation_id: FederationId,
        config: ClientConfig,
    ) -> anyhow::Result<()> {
        const REQUEST_INTERVAL: Duration = Duration::from_secs(60);
        // API-URL announcements change rarely, so refresh them only every ~10
        // polls (~10 min) rather than on the 60s health cadence.
        const ANNOUNCEMENT_REFRESH_POLLS: u64 = 10;

        let mut interval = tokio::time::interval(REQUEST_INTERVAL);

        // Base (consensus config) API URLs, plus the guardian identity keys that
        // sign API-URL announcements. Without the keys (very old 0.3.x configs)
        // we can't verify announcements, so override tracking is skipped and we
        // poll the config URLs directly.
        let cfg_urls: BTreeMap<PeerId, SafeUrl> = config
            .global
            .api_endpoints
            .iter()
            .map(|(&peer_id, peer_url)| (peer_id, peer_url.url.clone()))
            .collect();
        let broadcast_pub_keys = config.global.broadcast_public_keys.clone();

        // Effective URLs = config URLs overridden by any tracked announcements.
        // Rebuilt below whenever a guardian rotates its endpoint.
        let mut effective_urls = self.effective_api_urls(federation_id, &cfg_urls).await?;
        let mut api = DynGlobalApi::new(self.connectors().clone(), effective_urls.clone(), None)?;
        let mut poll_count: u64 = 0;

        // The v1 wallet module's `block_count_local` endpoint doubles as a warm
        // per-peer latency probe and a bitcoin block-height source. Federations
        // without a v1 wallet module (e.g. walletv2-only ones like pure-v2
        // federations) simply don't report a block height — we still measure
        // latency via a second status request rather than failing the whole
        // monitor, which would leave those federations with no health data at all.
        let wallet_module = config
            .modules
            .iter()
            .find_map(|(&module_instance_id, module)| {
                (module.kind.as_str() == "wallet").then_some(module_instance_id)
            });

        loop {
            interval.tick().await;

            // Periodically refresh signed API-URL announcements and, if a
            // guardian rotated its endpoint, rebuild `api` so we poll the
            // current URL instead of a stale (dead) config URL. Best-effort:
            // any failure just leaves the previous effective URLs in place.
            if poll_count.is_multiple_of(ANNOUNCEMENT_REFRESH_POLLS) {
                if let Some(pub_keys) = &broadcast_pub_keys {
                    if let Err(e) = self
                        .refresh_api_announcements(federation_id, &api, &cfg_urls, pub_keys)
                        .await
                    {
                        tracing::debug!(
                            "API announcement refresh failed for {federation_id}: {e:?}"
                        );
                    }
                    match self.effective_api_urls(federation_id, &cfg_urls).await {
                        Ok(new_urls) if new_urls != effective_urls => {
                            tracing::info!(
                                "guardian API URLs changed for {federation_id}, rebuilding api client"
                            );
                            effective_urls = new_urls;
                            api = DynGlobalApi::new(
                                self.connectors().clone(),
                                effective_urls.clone(),
                                None,
                            )?;
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::debug!(
                                "reading tracked API URLs failed for {federation_id}: {e:?}"
                            )
                        }
                    }
                }
            }
            poll_count = poll_count.wrapping_add(1);

            let peer_status_responses =
                join_all(config.global.api_endpoints.keys().map(|&peer_id| {
                    let api = api.clone();
                    async move {
                        // We don't time the first request, there might be a reconnect happening in
                        // the background
                        let status = api
                            .request_single_peer(
                                STATUS_ENDPOINT.to_owned(),
                                ApiRequestErased::default(),
                                peer_id,
                            )
                            .await
                            .ok()
                            .and_then(|json| serde_json::from_value::<StatusResponse>(json).ok());

                        // Second request is used to determine ping (warm).
                        // TODO: how much time does bitcoind take to answer if at all (caching?)?
                        let start_time = Instant::now();
                        let block_height = if let Some(wallet_module) = wallet_module {
                            api.with_module(wallet_module)
                                .request_single_peer(
                                    BLOCK_COUNT_LOCAL_ENDPOINT.to_owned(),
                                    ApiRequestErased::default(),
                                    peer_id,
                                )
                                .await
                                .ok()
                                .and_then(|json| {
                                    serde_json::from_value::<Option<u32>>(json).ok().flatten()
                                })
                                .map(|block_count| {
                                    // Fedimint uses 1-based block heights, while bitcoind uses
                                    // 0-based heights. saturating_sub guards the (never-observed
                                    // but possible) block_count == 0 case against u32 underflow.
                                    block_count.saturating_sub(1)
                                })
                        } else {
                            // No v1 wallet module (e.g. walletv2-only federation): time a second
                            // status request for latency; block height is unavailable here.
                            let _ = api
                                .request_single_peer::<serde_json::Value>(
                                    STATUS_ENDPOINT.to_owned(),
                                    ApiRequestErased::default(),
                                    peer_id,
                                )
                                .await;
                            None
                        };
                        let api_latency = start_time.elapsed();

                        (peer_id, status, block_height, api_latency)
                    }
                }))
                .await;

            let mut conn = self.connection().await?;
            let dbtx = conn.transaction().await?;
            let timestamp = chrono::Utc::now().naive_utc();
            for (peer_id, status, block_height, api_latency) in peer_status_responses {
                dbtx.execute(
                    "INSERT INTO guardian_health VALUES ($1, $2, $3, $4, $5, $6)",
                    &[
                        &federation_id.consensus_encode_to_vec(),
                        &timestamp,
                        &(peer_id.to_usize() as i32),
                        &status.map(|s| serde_json::to_value(s).expect("Can be serialized")),
                        &block_height.map(|bh| bh as i32),
                        &(api_latency.as_millis() as i32),
                    ],
                )
                .await?;
            }
            dbtx.commit().await?;
        }
    }

    /// The effective API URL per guardian: the config URL, overridden by the
    /// highest-nonce tracked announcement (`guardian_api_announcements`) where
    /// one exists. Public for tests; the health monitor is the real caller.
    pub async fn effective_api_urls(
        &self,
        federation_id: FederationId,
        cfg_urls: &BTreeMap<PeerId, SafeUrl>,
    ) -> anyhow::Result<BTreeMap<PeerId, SafeUrl>> {
        #[derive(FromRow)]
        struct AnnouncementRow {
            guardian_id: i32,
            api_url: String,
        }

        let rows = query::<AnnouncementRow>(
            &self.connection().await?,
            "SELECT guardian_id, api_url FROM guardian_api_announcements WHERE federation_id = $1",
            &[&federation_id.consensus_encode_to_vec()],
        )
        .await?;

        let mut urls = cfg_urls.clone();
        for row in rows {
            match SafeUrl::parse(&row.api_url) {
                // Only override peers that exist in the config; ignore a stored
                // URL that no longer parses.
                Ok(url) => {
                    let peer = PeerId::new(row.guardian_id as u16);
                    if urls.contains_key(&peer) {
                        urls.insert(peer, url);
                    }
                }
                Err(e) => tracing::debug!("stored API URL '{}' is invalid: {e:?}", row.api_url),
            }
        }
        Ok(urls)
    }

    /// Fetches signed API-URL announcements from any reachable guardian (the
    /// returned map covers all peers, so one responsive guardian suffices to
    /// learn another's rotated URL), verifies each against the announcing
    /// guardian's identity key, and records the highest-nonce URL per guardian
    /// in `guardian_api_announcements`.
    async fn refresh_api_announcements(
        &self,
        federation_id: FederationId,
        api: &DynGlobalApi,
        cfg_urls: &BTreeMap<PeerId, SafeUrl>,
        broadcast_pub_keys: &BTreeMap<PeerId, PublicKey>,
    ) -> anyhow::Result<()> {
        // Try guardians in turn until one returns the announcement map.
        let mut announcements: Option<BTreeMap<PeerId, SignedApiAnnouncement>> = None;
        for &peer_id in cfg_urls.keys() {
            match api.api_announcements(peer_id).await {
                Ok(map) => {
                    announcements = Some(map);
                    break;
                }
                Err(e) => {
                    tracing::debug!("api_announcements from peer {peer_id} failed: {e:?}")
                }
            }
        }
        let announcements = announcements.context("no guardian returned API announcements")?;

        let secp = fedimint_core::secp256k1::Secp256k1::verification_only();
        let conn = self.connection().await?;
        let now = chrono::Utc::now().naive_utc();
        let fed = federation_id.consensus_encode_to_vec();

        for (peer_id, signed) in announcements {
            // Reject announcements not signed by the announcing guardian's own
            // identity key — a peer must not be able to redirect another's URL.
            let Some(pub_key) = broadcast_pub_keys.get(&peer_id) else {
                continue;
            };
            if !signed.verify(&secp, pub_key) {
                tracing::warn!(
                    "invalid API announcement for peer {peer_id} of {federation_id}, ignoring"
                );
                continue;
            }

            let url = signed.api_announcement.api_url.to_string();
            let nonce = signed.api_announcement.nonce as i64;
            // Upsert only when this announcement is newer (higher nonce) than
            // what we have tracked, so a replayed older announcement can't
            // downgrade the URL.
            conn.execute(
                "INSERT INTO guardian_api_announcements
                     (federation_id, guardian_id, api_url, nonce, updated_at)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (federation_id, guardian_id) DO UPDATE SET
                     api_url = EXCLUDED.api_url,
                     nonce = EXCLUDED.nonce,
                     updated_at = EXCLUDED.updated_at
                 WHERE EXCLUDED.nonce > guardian_api_announcements.nonce",
                &[&fed, &(peer_id.to_usize() as i32), &url, &nonce, &now],
            )
            .await?;
        }
        Ok(())
    }

    pub async fn get_guardian_health(
        &self,
        federation_id: FederationId,
    ) -> anyhow::Result<BTreeMap<PeerId, GuardianHealth>> {
        let _federation = self
            .get_federation(federation_id)
            .await
            .context("Unknown federation")?;

        let health_rows = query::<GuardianHealthRow>(
            &self.connection().await?,
            // language=postgresql
            // The 30-day uptime is split into two counts so each is an
            // index-only scan instead of a ~300k-row heap read: all polls (and
            // their latency) from `guardian_health_federation_time_cover`,
            // answered polls from the partial `guardian_health_online` index
            // (see `ensure_guardian_health_indexes`).
            "WITH polls AS (
                 SELECT guardian_id,
                        COUNT(*) AS total,
                        AVG(latency_ms)::real AS latency_ms
                 FROM guardian_health
                 WHERE federation_id = $1
                   AND time > NOW() - INTERVAL '30 days'
                 GROUP BY guardian_id
             ),
             online AS (
                 SELECT guardian_id, COUNT(*) AS online
                 FROM guardian_health
                 WHERE federation_id = $1
                   AND time > NOW() - INTERVAL '30 days'
                   AND status IS NOT NULL
                 GROUP BY guardian_id
             ),
             last30d AS (
                 SELECT polls.guardian_id,
                        (COALESCE(online.online, 0)::decimal / polls.total::decimal * 100)::real AS uptime,
                        polls.latency_ms
                 FROM polls
                 LEFT JOIN online ON online.guardian_id = polls.guardian_id
             )
             -- Debounce a single most-recent missed poll: report the newest
             -- non-null value among each guardian's two most recent samples.
             -- Both null => the guardian is (still) offline (session_count stays
             -- NULL). This keeps a lone transient timeout from flipping a
             -- guardian to offline in the panel / fleet health. The LATERAL
             -- LIMIT 2 walks the (federation_id, guardian_id, time) primary key
             -- backwards, so it reads two rows per guardian instead of the
             -- federation's whole append-only history.
             SELECT
                last30d.guardian_id,
                (array_remove(array_agg(last2.block_height ORDER BY last2.time DESC), NULL))[1] AS block_height,
                (array_remove(array_agg(last2.sc ORDER BY last2.time DESC), NULL))[1] AS session_count,
                last30d.uptime,
                last30d.latency_ms
             FROM last30d
             CROSS JOIN LATERAL (
                 SELECT time,
                        block_height,
                        (status -> 'federation' ->> 'session_count')::integer AS sc
                 FROM guardian_health
                 WHERE federation_id = $1 AND guardian_id = last30d.guardian_id
                 ORDER BY time DESC
                 LIMIT 2
             ) last2
             GROUP BY last30d.guardian_id, last30d.uptime, last30d.latency_ms",
            &[&federation_id.consensus_encode_to_vec()],
        )
        .await?;

        let our_block_height = self.get_block_height().await?;
        let max_session = health_rows
            .iter()
            .filter_map(|row| row.session_count)
            .max()
            .unwrap_or_default() as u32;

        Ok(health_rows
            .into_iter()
            .map(|row| {
                // A guardian is "reporting" as soon as it returns a session
                // count; the bitcoin block height is a separate, optional
                // signal that walletv2-only federations never provide. Gating
                // `latest` on `session_count` alone (not also on block height)
                // is what lets those federations show their guardians online.
                let latest = row.session_count.map(|session_count| {
                    let session_count = session_count as u32;
                    let block_height = row.block_height.map(|bh| bh as u32);
                    GuardianHealthLatest {
                        block_height,
                        block_outdated: block_height
                            .map(|bh| our_block_height.saturating_sub(bh) > 6),
                        session_count,
                        session_outdated: max_session.saturating_sub(session_count) > 1,
                    }
                });

                let health = GuardianHealth {
                    avg_uptime: row.uptime,
                    avg_latency: row.latency_ms,
                    latest,
                };

                (PeerId::new(row.guardian_id as u16), health)
            })
            .collect())
    }

    /// Returns the cached fleet-wide guardian health, refreshed on the matview
    /// refresh cycle (see `refresh_views_inner`). Before the first refresh
    /// cycle completes, computes and caches it on demand so a freshly started
    /// process still serves health immediately. This is read on every home-page
    /// and `/summary` load, so it must not hit the database each time.
    pub async fn get_guardian_health_summary(
        &self,
    ) -> anyhow::Result<BTreeMap<FederationId, FederationHealth>> {
        if let Some(health) = self.cached_health_summary().read().await.clone() {
            return Ok(health);
        }

        let health = self.compute_guardian_health_summary().await?;
        *self.cached_health_summary().write().await = Some(health.clone());
        Ok(health)
    }

    /// Computes the fleet-wide guardian health from scratch by reading each
    /// guardian's two latest `guardian_health` samples. Called on the matview
    /// refresh cycle (`refresh_views_inner`) and, as a fallback, by
    /// [`Self::get_guardian_health_summary`] before the cache is warm.
    pub async fn compute_guardian_health_summary(
        &self,
    ) -> anyhow::Result<BTreeMap<FederationId, FederationHealth>> {
        #[derive(FromRow)]
        struct FederationHealthRow {
            federation_id: Vec<u8>,
            guardians: i32,
            online_guardians: i32,
        }

        let federations = query::<FederationHealthRow>(
            &self.connection().await?,
            // language=postgresql
            // A guardian counts as online here only if it is *participating*:
            // its newest reported session_count (among its last 2 samples, to
            // debounce a single transient miss) is present AND caught up to the
            // federation tip (trails it by <=1). A deeply lagging guardian is
            // thus treated as degraded, matching the timeline's participating
            // rule, while a lone missed poll still doesn't flip it.
            //
            // Both steps walk the (federation_id, guardian_id, time) primary
            // key instead of scanning the table: `pairs` is a recursive skip
            // scan that hops from one distinct (federation, guardian) to the
            // next, and the LATERAL LIMIT 2 reads each guardian's two newest
            // samples backwards from the end of its key range.
            "WITH RECURSIVE pairs AS (
                 (SELECT federation_id, guardian_id
                  FROM guardian_health
                  ORDER BY federation_id, guardian_id
                  LIMIT 1)
                 UNION ALL
                 SELECT next.federation_id, next.guardian_id
                 FROM pairs
                 CROSS JOIN LATERAL (
                     SELECT federation_id, guardian_id
                     FROM guardian_health
                     WHERE (federation_id, guardian_id) > (pairs.federation_id, pairs.guardian_id)
                     ORDER BY federation_id, guardian_id
                     LIMIT 1
                 ) next
             ),
             latest AS (
                 SELECT pairs.federation_id, pairs.guardian_id,
                        (array_remove(array_agg(last2.sc ORDER BY last2.time DESC), NULL))[1] AS sc
                 FROM pairs
                 CROSS JOIN LATERAL (
                     SELECT time,
                            (status -> 'federation' ->> 'session_count')::bigint AS sc
                     FROM guardian_health
                     WHERE federation_id = pairs.federation_id
                       AND guardian_id = pairs.guardian_id
                     ORDER BY time DESC
                     LIMIT 2
                 ) last2
                 GROUP BY pairs.federation_id, pairs.guardian_id
             ),
             tip AS (
                 SELECT federation_id, MAX(sc) AS tip_sc FROM latest GROUP BY federation_id
             )
             SELECT l.federation_id,
                    COUNT(*)::int AS guardians,
                    COUNT(*) FILTER (
                        WHERE l.sc IS NOT NULL AND (t.tip_sc IS NULL OR t.tip_sc - l.sc <= 1)
                    )::int AS online_guardians
             FROM latest l
             JOIN tip t ON t.federation_id = l.federation_id
             GROUP BY l.federation_id",
            &[],
        )
        .await?;

        federations
            .into_iter()
            .map(|federation| {
                let federation_id = FederationId::consensus_decode_whole(
                    &federation.federation_id,
                    &Default::default(),
                )
                .map_err(|_| anyhow!("Invalid federation id in DB"))?;

                // Special case single guardian federations to not show them as degraded
                if federation.guardians == 1 {
                    return Ok((federation_id, FederationHealth::Online));
                }

                let threshold = NumPeers::from(federation.guardians as usize).threshold();
                let online = federation.online_guardians as usize;

                #[allow(clippy::comparison_chain)]
                if online > threshold {
                    Ok((federation_id, FederationHealth::Online))
                } else if online == threshold {
                    Ok((federation_id, FederationHealth::Degraded))
                } else {
                    Ok((federation_id, FederationHealth::Offline))
                }
            })
            .collect()
    }

    /// Builds the guardian outage timeline for a federation over the last
    /// `window`: one lane per guardian listing the maximal runs it was offline
    /// or lagging, plus the windows where the federation was inoperable
    /// (participating guardian count below the consensus threshold).
    ///
    /// # Lagging rule
    /// A guardian that responds but reports a consensus `session_count`
    /// trailing the highest among its peers (the tip) by more than one is
    /// *lagging*: online but stuck behind and not effectively participating
    /// in consensus. Lagging runs are reported separately from offline runs
    /// (they are disjoint — an offline guardian reports no session count)
    /// and, like offline time, count a guardian as non-participating for
    /// the inoperable threshold.
    ///
    /// # Offline rule
    /// The guardian poller writes one `guardian_health` row per guardian per
    /// ~60s poll; a NULL `status` means the guardian did not respond (offline),
    /// a non-NULL `status` means it responded (online). A guardian is
    /// considered offline from its first NULL sample until the next sample that
    /// shows it back online (non-NULL `status`), or until `window_end` if it is
    /// still offline at the end of the window (an ongoing outage). We carry the
    /// last observed state forward across sampling gaps: if the observer itself
    /// was down for a while, whatever state we last saw is assumed to hold
    /// until the next sample proves otherwise (so an outage is shown as
    /// continuous until an online sample proves recovery). Monitoring gaps are
    /// deliberately NOT independently inferred as offline — with no data we do
    /// not fabricate an outage, we only extend the last known state. A guardian
    /// with no samples at all in the window therefore has zero intervals.
    ///
    /// # Inoperable rule
    /// Each poll timestamp is shared by all guardians (the poller stamps one
    /// time per poll), so we count, per timestamp, how many guardians were
    /// *participating* (online AND caught up to the tip). The federation is
    /// inoperable across `[poll, next poll)` whenever that count is
    /// `< threshold`, coalesced into maximal runs, with an ongoing
    /// sub-threshold state extended to `window_end`.
    ///
    /// Both interval sets are computed with gap-and-islands SQL over
    /// `guardian_health` rather than shipping raw samples to Rust; guardians
    /// are almost always online so the resulting interval set is small.
    ///
    /// When `despike` is false, the single-poll false-positive filtering is
    /// disabled and every raw missed/lagging poll is shown as an interval — the
    /// opt-out for users who want to see unfiltered samples.
    pub async fn get_guardian_timeline(
        &self,
        federation_id: FederationId,
        window: chrono::Duration,
        despike: bool,
    ) -> anyhow::Result<GuardianTimeline> {
        let federation = self
            .get_federation(federation_id)
            .await
            .context("Unknown federation")?
            .context("Unknown federation")?;

        // Guardian display names + count come from the federation config, the
        // same source as the guardian panel (`api_endpoints[peer].name`).
        let names: BTreeMap<u16, String> = federation
            .config
            .global
            .api_endpoints
            .iter()
            .map(|(peer, peer_url)| (peer.to_usize() as u16, peer_url.name.clone()))
            .collect();
        let num_guardians = names.len();
        let threshold = NumPeers::from(num_guardians).threshold();

        let window_end = chrono::Utc::now().naive_utc();
        let window_start = window_end - window;
        let fed = federation_id.consensus_encode_to_vec();

        let window_start_ts = window_start.and_utc().timestamp();
        let window_end_ts = window_end.and_utc().timestamp();
        let threshold_i64 = threshold as i64;

        let conn = self.connection().await?;

        // Gather the interval rows (offline/lagging per guardian + federation
        // inoperable). The default despiked path serves finalized intervals for
        // elapsed time from `guardian_intervals` and recomputes only the live
        // tail, so it no longer re-scans the full guardian_health slice on every
        // request. `despike=false` is a rare debug opt-out that must reflect the
        // raw samples, which the finalized store (always despiked) can't provide,
        // so it computes the whole window live -- the original behaviour.
        let rows = if despike {
            // Intervals are finalized for time strictly before this watermark.
            let finalized_through: Option<chrono::NaiveDateTime> = conn
                .query_opt(
                    "SELECT finalized_through FROM guardian_interval_progress WHERE federation_id = $1",
                    &[&fed],
                )
                .await?
                .map(|row| row.get(0));

            let mut rows: Vec<IntervalRow> = Vec::new();
            let live_lo = match finalized_through {
                Some(finalized_through) => {
                    // Finalized intervals overlapping [window_start, watermark).
                    let stored = query::<IntervalRow>(
                        &conn,
                        "SELECT guardian_id, kind, start_time, end_time
                         FROM guardian_intervals
                         WHERE federation_id = $1 AND end_time > $2 AND start_time < $3",
                        &[&fed, &window_start, &finalized_through],
                    )
                    .await?;
                    rows.extend(stored);
                    // Recompute the still-changing tail from just before the
                    // watermark (despike context), never before window_start. The
                    // overlap with the finalized store is reconciled by the merge.
                    window_start.max(finalized_through - INTERVAL_CONTEXT)
                }
                // Not finalized yet (e.g. right after deploy, before the first
                // refresh cycle): compute the whole window live.
                None => window_start,
            };
            rows.extend(
                self.compute_interval_rows(&conn, &fed, live_lo, window_end, threshold_i64, true)
                    .await?,
            );
            rows
        } else {
            self.compute_interval_rows(&conn, &fed, window_start, window_end, threshold_i64, false)
                .await?
        };

        // Fold stored + live rows into per-guardian offline/lagging lanes and the
        // federation-wide inoperable band, merging any intervals that touch or
        // overlap across the finalize boundary, then clip to the window.
        let mut offline_by_guardian: BTreeMap<u16, Vec<(i64, i64)>> = BTreeMap::new();
        let mut lagging_by_guardian: BTreeMap<u16, Vec<(i64, i64)>> = BTreeMap::new();
        let mut inoperable: Vec<(i64, i64)> = Vec::new();
        for row in rows {
            let interval = (
                row.start_time.and_utc().timestamp(),
                row.end_time.and_utc().timestamp(),
            );
            match row.kind.as_str() {
                "inoperable" => inoperable.push(interval),
                "lagging" => lagging_by_guardian
                    .entry(row.guardian_id as u16)
                    .or_default()
                    .push(interval),
                // "offline"
                _ => offline_by_guardian
                    .entry(row.guardian_id as u16)
                    .or_default()
                    .push(interval),
            }
        }

        // One lane per configured guardian, in peer-id order, even if it has no
        // samples/outages (so the timeline always shows every guardian).
        let guardians = names
            .into_iter()
            .map(|(guardian_id, name)| GuardianLane {
                guardian_id,
                name,
                offline_intervals: clip_intervals(
                    merge_intervals(offline_by_guardian.remove(&guardian_id).unwrap_or_default()),
                    window_start_ts,
                    window_end_ts,
                ),
                lagging_intervals: clip_intervals(
                    merge_intervals(lagging_by_guardian.remove(&guardian_id).unwrap_or_default()),
                    window_start_ts,
                    window_end_ts,
                ),
            })
            .collect();

        let inoperable_intervals =
            clip_intervals(merge_intervals(inoperable), window_start_ts, window_end_ts);

        Ok(GuardianTimeline {
            window_start: window_start_ts,
            window_end: window_end_ts,
            num_guardians,
            threshold,
            guardians,
            inoperable_intervals,
        })
    }

    /// Runs the two gap-and-islands passes over `[lo, hi]` -- the per-guardian
    /// offline/lagging runs and the federation-wide inoperable windows -- and
    /// returns them as one interval list. Inoperable rows carry the sentinel
    /// `guardian_id = -1` and `kind = "inoperable"`. Shared by the live
    /// query path in [`Self::get_guardian_timeline`] and the finalize-once
    /// precompute in [`Self::refresh_guardian_intervals`] so the two can never
    /// drift. `threshold` and `despike` are the same knobs the timeline
    /// exposes.
    async fn compute_interval_rows(
        &self,
        conn: &impl deadpool_postgres::GenericClient,
        fed: &[u8],
        lo: chrono::NaiveDateTime,
        hi: chrono::NaiveDateTime,
        threshold: i64,
        despike: bool,
    ) -> anyhow::Result<Vec<IntervalRow>> {
        // --- per-guardian offline + lagging intervals (gap-and-islands) ---
        // One combined query classifies each poll into a per-guardian state
        // (offline / lagging / online) and emits maximal runs of the two
        // abnormal states, tagged by `kind`.
        let mut rows = query::<IntervalRow>(
            conn,
            // language=postgresql
            "WITH base AS (
                 SELECT guardian_id, time,
                        (status IS NOT NULL) AS raw_online,
                        (status -> 'federation' ->> 'session_count')::bigint AS sc
                 FROM guardian_health
                 WHERE federation_id = $1 AND time >= $2 AND time <= $3
             ),
             -- The highest session_count reported by any online guardian at a
             -- poll is the consensus tip the federation had reached then.
             tipped AS (
                 SELECT guardian_id, time, raw_online, sc,
                        MAX(sc) OVER (PARTITION BY time) AS tip_sc
                 FROM base
             ),
             -- Per-poll state: offline (no response), lagging (online but the
             -- reported session_count trails the tip by >1, i.e. stuck behind
             -- and not effectively participating), else online.
             stated AS (
                 SELECT guardian_id, time,
                        CASE
                            WHEN NOT raw_online THEN 'offline'
                            WHEN tip_sc IS NOT NULL AND tip_sc - sc > 1 THEN 'lagging'
                            ELSE 'online'
                        END AS raw_state
                 FROM tipped
             ),
             -- Despike single-poll false positives per channel (when $4): a lone
             -- poll in an abnormal state whose immediate neighbours were both
             -- NOT in that state is a transient blip, reclassified to normal.
             -- Runs of >=2 consecutive abnormal polls are untouched. With $4
             -- false the despike is disabled and raw states pass through.
             despiked AS (
                 SELECT guardian_id, time,
                        CASE WHEN $4 AND raw_state = 'offline'
                                  AND LAG(raw_state = 'offline') OVER w = false
                                  AND LEAD(raw_state = 'offline') OVER w = false
                             THEN false ELSE raw_state = 'offline' END AS off,
                        CASE WHEN $4 AND raw_state = 'lagging'
                                  AND LAG(raw_state = 'lagging') OVER w = false
                                  AND LEAD(raw_state = 'lagging') OVER w = false
                             THEN false ELSE raw_state = 'lagging' END AS lag
                 FROM stated
                 WINDOW w AS (PARTITION BY guardian_id ORDER BY time)
             ),
             -- Unpivot the two despiked channels so one gap-and-islands pass,
             -- partitioned by (guardian_id, kind), covers both.
             long AS (
                 SELECT guardian_id, time, 'offline' AS kind, off AS flag FROM despiked
                 UNION ALL
                 SELECT guardian_id, time, 'lagging' AS kind, lag AS flag FROM despiked
             ),
             flagged AS (
                 SELECT guardian_id, kind, time, flag,
                        LAG(flag) OVER w AS prev_flag,
                        LAG(time) OVER w AS prev_time
                 FROM long
                 WINDOW w AS (PARTITION BY guardian_id, kind ORDER BY time)
             ),
             -- A segment spans [prev_time, time) whenever the previous sample
             -- was in the abnormal state; a trailing segment extends a still-
             -- abnormal last sample to hi.
             segments AS (
                 SELECT guardian_id, kind, prev_time AS seg_start, time AS seg_end
                 FROM flagged
                 WHERE prev_time IS NOT NULL AND prev_flag = true
                 UNION ALL
                 SELECT guardian_id, kind, time AS seg_start, $3::timestamp AS seg_end
                 FROM (
                     SELECT DISTINCT ON (guardian_id, kind) guardian_id, kind, time, flag
                     FROM long
                     ORDER BY guardian_id, kind, time DESC
                 ) last_sample
                 WHERE flag = true
             ),
             grouped AS (
                 SELECT guardian_id, kind, seg_start, seg_end,
                        SUM(new_grp) OVER (PARTITION BY guardian_id, kind ORDER BY seg_start) AS grp
                 FROM (
                     SELECT guardian_id, kind, seg_start, seg_end,
                            CASE WHEN LAG(seg_end) OVER (PARTITION BY guardian_id, kind ORDER BY seg_start)
                                      >= seg_start
                                 THEN 0 ELSE 1 END AS new_grp
                     FROM segments
                 ) s
             )
             SELECT guardian_id, kind,
                    MIN(seg_start) AS start_time,
                    MAX(seg_end) AS end_time
             FROM grouped
             GROUP BY guardian_id, kind, grp
             ORDER BY guardian_id, kind, start_time",
            &[&fed, &lo, &hi, &despike],
        )
        .await?;

        // --- federation-wide inoperable intervals (gap-and-islands) ---
        // Emitted with the sentinel guardian_id -1 and kind 'inoperable' so they
        // share the IntervalRow shape.
        let inoperable = query::<IntervalRow>(
            conn,
            // language=postgresql
            // Count *participating* guardians per poll — online AND caught up to
            // the consensus tip — so a deeply lagging guardian counts against
            // the threshold just like an offline one. Despike per guardian first
            // (same rule as the state query), so an observer-side blip dropping
            // several guardians for a single poll doesn't fabricate an
            // inoperable (sub-threshold) window.
            "WITH base AS (
                 SELECT guardian_id, time,
                        (status IS NOT NULL) AS raw_online,
                        (status -> 'federation' ->> 'session_count')::bigint AS sc
                 FROM guardian_health
                 WHERE federation_id = $1 AND time >= $2 AND time <= $3
             ),
             tipped AS (
                 SELECT guardian_id, time, raw_online, sc,
                        MAX(sc) OVER (PARTITION BY time) AS tip_sc
                 FROM base
             ),
             stated AS (
                 SELECT guardian_id, time,
                        (raw_online AND (tip_sc IS NULL OR tip_sc - sc <= 1)) AS participating
                 FROM tipped
             ),
             despiked AS (
                 SELECT time,
                        CASE
                            WHEN $5
                                 AND NOT participating
                                 AND LAG(participating) OVER w = true
                                 AND LEAD(participating) OVER w = true
                            THEN true
                            ELSE participating
                        END AS online
                 FROM stated
                 WINDOW w AS (PARTITION BY guardian_id ORDER BY time)
             ),
             poll_counts AS (
                 SELECT time,
                        COUNT(*) FILTER (WHERE online) AS online_count
                 FROM despiked
                 GROUP BY time
             ),
             flagged AS (
                 SELECT time,
                        LAG(online_count < $4) OVER (ORDER BY time) AS prev_inoperable,
                        LAG(time) OVER (ORDER BY time) AS prev_time
                 FROM poll_counts
             ),
             segments AS (
                 SELECT prev_time AS seg_start, time AS seg_end
                 FROM flagged
                 WHERE prev_time IS NOT NULL AND prev_inoperable = true
                 UNION ALL
                 SELECT time AS seg_start, $3::timestamp AS seg_end
                 FROM (
                     SELECT time, online_count FROM poll_counts ORDER BY time DESC LIMIT 1
                 ) last_poll
                 WHERE online_count < $4
             ),
             grouped AS (
                 SELECT seg_start, seg_end,
                        SUM(new_grp) OVER (ORDER BY seg_start) AS grp
                 FROM (
                     SELECT seg_start, seg_end,
                            CASE WHEN LAG(seg_end) OVER (ORDER BY seg_start) >= seg_start
                                 THEN 0 ELSE 1 END AS new_grp
                     FROM segments
                 ) s
             )
             SELECT -1 AS guardian_id, 'inoperable'::text AS kind,
                    MIN(seg_start) AS start_time, MAX(seg_end) AS end_time
             FROM grouped
             GROUP BY grp
             ORDER BY start_time",
            &[&fed, &lo, &hi, &threshold, &despike],
        )
        .await?;

        rows.extend(inoperable);
        Ok(rows)
    }

    /// Finalizes guardian outage-timeline intervals for fully-elapsed days so
    /// [`Self::get_guardian_timeline`] serves them from `guardian_intervals`
    /// instead of re-deriving them from the full (multi-GB) `guardian_health`
    /// slice on every request. Per federation it advances the
    /// `guardian_interval_progress` watermark to the start of the current UTC
    /// day, computing the newly-closed range and upserting the intervals; the
    /// still-open tail `[watermark, now]` is recomputed live at query time.
    ///
    /// Runs each refresh cycle (see `refresh_views_inner`). The first pass for
    /// a federation backfills its whole history once (the one expensive
    /// scan); afterwards each pass processes only the newly-elapsed day(s)
    /// and is cheap, so it no-ops for the rest of the UTC day. Intervals
    /// over elapsed time are a deterministic function of finalized polls,
    /// so this is exact -- no precision loss. A boundary-crossing outage
    /// may be stored as two overlapping rows across day runs; the
    /// query-time merge coalesces them, so the served result is unaffected.
    pub async fn refresh_guardian_intervals(&self) -> anyhow::Result<()> {
        // Finalize only fully-elapsed time; today is still accumulating polls.
        let hi = chrono::Utc::now()
            .naive_utc()
            .date()
            .and_hms_opt(0, 0, 0)
            .expect("midnight is always valid");

        for federation in self.list_federations().await? {
            let fed = federation.federation_id.consensus_encode_to_vec();
            let num_guardians = federation.config.global.api_endpoints.len();
            let threshold = NumPeers::from(num_guardians).threshold() as i64;

            let mut conn = self.connection().await?;

            let stored: Option<chrono::NaiveDateTime> = conn
                .query_opt(
                    "SELECT finalized_through FROM guardian_interval_progress WHERE federation_id = $1",
                    &[&fed],
                )
                .await?
                .map(|row| row.get(0));

            // Where to resume: from the watermark on later runs, or from the
            // federation's earliest poll on the first (one-time backfill).
            // Nothing to do once the watermark already covers the last full day.
            let lo = match stored {
                Some(finalized_through) if finalized_through >= hi => continue,
                Some(finalized_through) => finalized_through,
                None => {
                    let min_time: Option<chrono::NaiveDateTime> = conn
                        .query_one(
                            "SELECT MIN(time) FROM guardian_health WHERE federation_id = $1",
                            &[&fed],
                        )
                        .await?
                        .get(0);
                    match min_time {
                        Some(min_time) => min_time,
                        None => continue, // no health samples yet
                    }
                }
            };
            if lo >= hi {
                continue;
            }

            // Recompute [lo - context, hi] (context so the first finalized poll
            // has the despike neighbours it needs) and upsert. Intervals ending
            // at/before `lo` were finalized by a previous run, so skip them and
            // only touch the newly-closed tail.
            let rows = self
                .compute_interval_rows(&conn, &fed, lo - INTERVAL_CONTEXT, hi, threshold, true)
                .await?;

            let tx = conn.transaction().await?;
            for row in &rows {
                if row.end_time <= lo {
                    continue;
                }
                // On a boundary-open interval re-derived with more data on a
                // later run, keep the later (larger) end via GREATEST so the
                // finalized end only ever advances toward the true recovery.
                tx.execute(
                    "INSERT INTO guardian_intervals
                         (federation_id, guardian_id, kind, start_time, end_time)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT (federation_id, guardian_id, kind, start_time)
                     DO UPDATE SET end_time = GREATEST(guardian_intervals.end_time, EXCLUDED.end_time)",
                    &[&fed, &row.guardian_id, &row.kind, &row.start_time, &row.end_time],
                )
                .await?;
            }
            tx.execute(
                "INSERT INTO guardian_interval_progress (federation_id, finalized_through)
                 VALUES ($1, $2)
                 ON CONFLICT (federation_id)
                 DO UPDATE SET finalized_through = EXCLUDED.finalized_through",
                &[&fed, &hi],
            )
            .await?;
            tx.commit().await?;
        }

        Ok(())
    }

    /// Threshold-aware federation uptime over the last `window`: the fraction
    /// of health polls at which at least `threshold` guardians were
    /// participating (online AND caught up to the consensus tip). Uses the
    /// same per-poll participating rule and single-poll despiking as the
    /// timeline's inoperable bands, so the two agree.
    pub async fn federation_uptime(
        &self,
        federation_id: FederationId,
        window: chrono::Duration,
    ) -> anyhow::Result<fmo_api_types::FederationUptime> {
        let federation = self
            .get_federation(federation_id)
            .await
            .context("Unknown federation")?
            .context("Unknown federation")?;

        let num_guardians = federation.config.global.api_endpoints.len();
        let threshold = NumPeers::from(num_guardians).threshold();

        let window_end = chrono::Utc::now().naive_utc();
        let window_start = window_end - window;
        let fed = federation_id.consensus_encode_to_vec();

        #[derive(FromRow)]
        struct UptimeRow {
            total_polls: i64,
            operable_polls: i64,
        }

        let row = query::<UptimeRow>(
            &self.connection().await?,
            // language=postgresql
            "WITH base AS (
                 SELECT guardian_id, time,
                        (status IS NOT NULL) AS raw_online,
                        (status -> 'federation' ->> 'session_count')::bigint AS sc
                 FROM guardian_health
                 WHERE federation_id = $1 AND time >= $2 AND time <= $3
             ),
             tipped AS (
                 SELECT guardian_id, time, raw_online, sc,
                        MAX(sc) OVER (PARTITION BY time) AS tip_sc
                 FROM base
             ),
             stated AS (
                 SELECT guardian_id, time,
                        (raw_online AND (tip_sc IS NULL OR tip_sc - sc <= 1)) AS participating
                 FROM tipped
             ),
             despiked AS (
                 SELECT time,
                        CASE
                            WHEN NOT participating
                                 AND LAG(participating) OVER w = true
                                 AND LEAD(participating) OVER w = true
                            THEN true
                            ELSE participating
                        END AS participating
                 FROM stated
                 WINDOW w AS (PARTITION BY guardian_id ORDER BY time)
             ),
             poll_counts AS (
                 SELECT time, COUNT(*) FILTER (WHERE participating) AS online_count
                 FROM despiked
                 GROUP BY time
             )
             SELECT COUNT(*)::bigint AS total_polls,
                    COUNT(*) FILTER (WHERE online_count >= $4)::bigint AS operable_polls
             FROM poll_counts",
            &[&fed, &window_start, &window_end, &(threshold as i64)],
        )
        .await?
        .into_iter()
        .next()
        .unwrap_or(UptimeRow {
            total_polls: 0,
            operable_polls: 0,
        });

        let uptime_pct = (row.total_polls > 0)
            .then(|| row.operable_polls as f64 / row.total_polls as f64 * 100.0);

        Ok(fmo_api_types::FederationUptime {
            window_start: window_start.and_utc().timestamp(),
            window_end: window_end.and_utc().timestamp(),
            num_guardians,
            threshold,
            total_polls: row.total_polls,
            operable_polls: row.operable_polls,
            uptime_pct,
        })
    }

    /// Builds the guardian API-latency time series for a federation over the
    /// last `window`: one bucketed line per guardian plus a derived
    /// quorum-latency line.
    ///
    /// # Quorum latency
    /// At each ~60s poll we rank the *responding* guardians by latency and take
    /// the `threshold`-th fastest — the slowest latency among the fastest
    /// quorum (e.g. the 5th-fastest of 7 in a 5/7). That is the latency at
    /// which the federation could actually reach consensus at that instant.
    /// Polls with fewer than `threshold` responders contribute no quorum
    /// sample. The per-poll quorum latencies are then averaged per bucket.
    ///
    /// Raw samples (60s × window × guardians) are far too many to plot, so both
    /// the per-guardian lines and the quorum line are averaged into ~a few
    /// hundred time buckets (`bucket_seconds`, derived from the window) in SQL.
    pub async fn get_guardian_latency(
        &self,
        federation_id: FederationId,
        window: chrono::Duration,
    ) -> anyhow::Result<fmo_api_types::GuardianLatencySeries> {
        use fmo_api_types::{GuardianLatencySeries, GuardianRef, LatencyBucket};

        let federation = self
            .get_federation(federation_id)
            .await
            .context("Unknown federation")?
            .context("Unknown federation")?;

        let names: BTreeMap<u16, String> = federation
            .config
            .global
            .api_endpoints
            .iter()
            .map(|(peer, peer_url)| (peer.to_usize() as u16, peer_url.name.clone()))
            .collect();
        let num_guardians = names.len();
        let threshold = NumPeers::from(num_guardians).threshold();

        let window_end = chrono::Utc::now().naive_utc();
        let window_start = window_end - window;
        let fed = federation_id.consensus_encode_to_vec();

        // Aim for ~240 buckets across the window, floored at one minute (the
        // poll interval) so buckets never subdivide a single poll.
        let bucket_seconds = (window.num_seconds() / 240).max(60);

        // Guardian peer-id order, and a lookup from peer id to series index.
        let guardian_ids: Vec<u16> = names.keys().copied().collect();
        let index_of: BTreeMap<u16, usize> = guardian_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, i))
            .collect();

        #[derive(FromRow)]
        struct LatencyRow {
            bucket: chrono::NaiveDateTime,
            // -1 marks the derived quorum line; otherwise a guardian peer id.
            guardian_id: i32,
            avg_ms: f64,
        }

        let rows = query::<LatencyRow>(
            &self.connection().await?,
            // language=postgresql
            "WITH resp AS (
                 SELECT guardian_id, time, latency_ms
                 FROM guardian_health
                 WHERE federation_id = $1 AND time >= $2 AND time <= $3
                   AND status IS NOT NULL
             ),
             -- Rank responders by latency within each poll; the threshold-th
             -- fastest is the quorum latency for that poll.
             ranked AS (
                 SELECT time, latency_ms,
                        ROW_NUMBER() OVER (PARTITION BY time ORDER BY latency_ms) AS rnk,
                        COUNT(*) OVER (PARTITION BY time) AS n_resp
                 FROM resp
             ),
             quorum_per_poll AS (
                 SELECT time, latency_ms AS q
                 FROM ranked
                 WHERE rnk = $5 AND n_resp >= $5
             )
             SELECT date_bin(make_interval(secs => $4), time, $2) AS bucket,
                    guardian_id,
                    AVG(latency_ms)::float8 AS avg_ms
             FROM resp
             GROUP BY 1, 2
             UNION ALL
             SELECT date_bin(make_interval(secs => $4), time, $2) AS bucket,
                    -1 AS guardian_id,
                    AVG(q)::float8 AS avg_ms
             FROM quorum_per_poll
             GROUP BY 1
             ORDER BY bucket, guardian_id",
            &[
                &fed,
                &window_start,
                &window_end,
                &(bucket_seconds as f64),
                &(threshold as i64),
            ],
        )
        .await?;

        // Assemble long-form rows into per-bucket records. Rows are ordered by
        // bucket, so we accumulate into an ordered map keyed by bucket time.
        let mut buckets: BTreeMap<i64, LatencyBucket> = BTreeMap::new();
        for row in rows {
            let time = row.bucket.and_utc().timestamp();
            let entry = buckets.entry(time).or_insert_with(|| LatencyBucket {
                time,
                latencies: vec![None; num_guardians],
                quorum_ms: None,
            });
            if row.guardian_id == -1 {
                entry.quorum_ms = Some(row.avg_ms);
            } else if let Some(&idx) = index_of.get(&(row.guardian_id as u16)) {
                entry.latencies[idx] = Some(row.avg_ms);
            }
        }

        let guardians = guardian_ids
            .into_iter()
            .map(|guardian_id| GuardianRef {
                guardian_id,
                name: names.get(&guardian_id).cloned().unwrap_or_default(),
            })
            .collect();

        Ok(GuardianLatencySeries {
            window_start: window_start.and_utc().timestamp(),
            window_end: window_end.and_utc().timestamp(),
            num_guardians,
            threshold,
            bucket_seconds,
            guardians,
            buckets: buckets.into_values().collect(),
        })
    }
}

#[derive(FromRow)]
struct GuardianHealthRow {
    guardian_id: i32,
    block_height: Option<i32>,
    session_count: Option<i32>,
    uptime: f32,
    latency_ms: f32,
}

#[cfg(test)]
mod tests {
    use super::{clip_intervals, merge_intervals};

    #[test]
    fn merge_coalesces_overlapping_and_adjacent() {
        // Overlap, then a touching interval (end == next start, end-exclusive so
        // still adjacent), then a disjoint one.
        let merged = merge_intervals(vec![(0, 10), (5, 15), (15, 20), (30, 40)]);
        assert_eq!(merged, vec![(0, 20), (30, 40)]);
    }

    #[test]
    fn merge_is_order_independent_and_takes_max_end() {
        // Unsorted input, and a fully-contained interval must not shorten the end.
        let merged = merge_intervals(vec![(30, 40), (0, 100), (10, 20)]);
        assert_eq!(merged, vec![(0, 100)]);
    }

    #[test]
    fn merge_stitches_finalize_boundary() {
        // The core precompute invariant: a finalized interval ending exactly at
        // the watermark and the live interval continuing from it must fuse into
        // one run (an outage that spanned the day boundary), and the earliest
        // start / latest end survive even when the stored row carried the true
        // (earlier) start the live pass could not see.
        let watermark = 1000;
        let stored = (900, watermark); // finalized, reaches the boundary
        let live = (watermark - 60, 1120); // live tail, overlaps back past it
        assert_eq!(merge_intervals(vec![stored, live]), vec![(900, 1120)]);
    }

    #[test]
    fn clip_trims_to_window_and_drops_empty() {
        let clipped = clip_intervals(vec![(0, 50), (60, 70), (200, 300)], 40, 250);
        // First trimmed to [40,50); middle kept; last trimmed to [200,250).
        let got: Vec<(i64, i64)> = clipped.into_iter().map(|i| (i.start, i.end)).collect();
        assert_eq!(got, vec![(40, 50), (60, 70), (200, 250)]);
    }

    #[test]
    fn clip_drops_intervals_fully_outside() {
        // Entirely before / after the window, and one that collapses to empty at
        // the edge, are all dropped.
        let clipped = clip_intervals(vec![(0, 30), (100, 100), (400, 500)], 40, 250);
        assert!(clipped.is_empty());
    }
}
