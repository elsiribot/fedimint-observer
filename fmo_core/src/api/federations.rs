use anyhow::Context;
use axum::extract::{Path, Query, State};
use axum::http::header::CACHE_CONTROL;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_auth::AuthBearer;
use chrono::NaiveDate;
use fedimint_core::config::{FederationId, JsonClientConfig};
use fedimint_core::encoding::Encodable;
use fedimint_core::invite_code::InviteCode;
use fedimint_core::Amount;
use fmo_api_types::{
    EcashAnonPercentile, EcashAnonPoint, EcashAnonScatter, FederationActivity, FederationHealth,
    FederationSummary, FedimintTotals, GlobalActivityPoint,
};
use futures::future::join_all;
use postgres_from_row::FromRow;
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::observer::FederationObserver;
use crate::query::{query, query_one, query_value};
use crate::services::meta::{config_to_json, MetaFieldsExt};

/// Header applied to the fleet/totals/histogram/summary endpoints, which are
/// hammered by the two hottest pages (home + federation detail) but only
/// need up-to-`FO_REFRESH_INTERVAL_SECS`-fresh data.
const HOT_CACHE_CONTROL: &str = "public, max-age=30";

pub fn get_federations_routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_observed_federations))
        .route("/", put(add_observed_federation))
        .route("/totals", get(get_federation_totals))
        .route("/activity", get(get_global_activity))
        .route("/activity/stacked", get(get_global_stacked_activity))
        .route(
            "/activity/aggregate",
            post(super::activity::aggregate_activity),
        )
        // TODO: move to nostr module
        .route("/nostr/rating", put(publish_rating_event))
        .route("/:federation_id", get(get_federation_overview))
        .route("/:federation_id/summary", get(get_federation_summary))
        .route("/:federation_id/config", get(get_federation_config))
        .route("/:federation_id/meta", get(get_federation_meta))
        .route("/:federation_id/health", get(get_federation_health))
        .route(
            "/:federation_id/health/timeline",
            get(get_federation_health_timeline),
        )
        .route(
            "/:federation_id/health/latency",
            get(get_federation_health_latency),
        )
        .route(
            "/:federation_id/health/uptime",
            get(get_federation_health_uptime),
        )
        .route(
            "/:federation_id/transactions",
            get(super::transactions::list_transactions),
        )
        .route(
            "/:federation_id/transactions/count",
            get(super::transactions::count_transactions),
        )
        .route(
            "/:federation_id/transactions/histogram",
            get(super::transactions::transaction_histogram),
        )
        .route(
            "/:federation_id/transactions/histogram/stacked",
            get(super::transactions::transaction_histogram_stacked),
        )
        .route(
            "/:federation_id/tx/:txid",
            get(super::transactions::transaction_detail),
        )
        .route(
            "/:federation_id/user-transactions/:user_tx_key",
            get(super::user_transactions::user_transaction_detail),
        )
        .route(
            "/:federation_id/sessions",
            get(super::sessions::list_sessions),
        )
        .route(
            "/:federation_id/sessions/count",
            get(super::sessions::count_sessions),
        )
        .route(
            "/:federation_id/sessions/:session_index",
            get(super::sessions::session_items),
        )
        .route(
            "/:federation_id/consensus",
            get(super::consensus::consensus_stream),
        )
        .route(
            "/:federation_id/ecash/anon-scatter",
            get(get_federation_ecash_scatter),
        )
        .route("/:federation_id/live", get(super::live::federation_live))
        .route("/:federation_id/backfill", post(backfill_federation))
}

async fn list_observed_federations(
    State(state): State<AppState>,
) -> crate::error::Result<impl IntoResponse> {
    let summaries = state.observer.list_federation_summaries().await?;
    Ok(([(CACHE_CONTROL, HOT_CACHE_CONTROL)], Json(summaries)))
}

async fn get_federation_summary(
    Path(federation_id): Path<FederationId>,
    State(state): State<AppState>,
) -> crate::error::Result<impl IntoResponse> {
    let summary = state.observer.federation_summary(federation_id).await?;
    Ok(([(CACHE_CONTROL, HOT_CACHE_CONTROL)], Json(summary)))
}

async fn add_observed_federation(
    AuthBearer(auth): AuthBearer,
    State(state): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> crate::error::Result<Json<FederationId>> {
    state.observer.check_auth(&auth)?;

    let invite: InviteCode = serde_json::from_value(
        body.get("invite")
            .context("Request did not contain invite field")?
            .clone(),
    )
    .context("Invalid invite code")?;
    Ok(state.observer.add_federation(&invite).await?.into())
}

async fn get_federation_config(
    Path(federation_id): Path<FederationId>,
    State(state): State<AppState>,
) -> crate::error::Result<Json<JsonClientConfig>> {
    let config = state
        .observer
        .get_federation(federation_id)
        .await?
        .context("Federation not observed, you might want to try /config/:federation_invite")?
        .config;
    Ok(config_to_json(config, state.observer.registry())?.into())
}

async fn get_federation_meta(
    Path(federation_id): Path<FederationId>,
    State(state): State<AppState>,
) -> crate::error::Result<Json<crate::services::meta::MetaFields>> {
    let config = state
        .observer
        .get_federation(federation_id)
        .await?
        .context("Federation not observed, you might want to try /config/:federation_invite")?
        .config;

    super::config::federation_meta(&config_to_json(config, state.observer.registry())?, &state)
        .await
}

async fn get_federation_health(
    Path(federation_id): Path<FederationId>,
    State(state): State<AppState>,
) -> crate::error::Result<
    Json<std::collections::BTreeMap<fedimint_core::PeerId, fmo_api_types::GuardianHealth>>,
> {
    Ok(state
        .observer
        .get_guardian_health(federation_id)
        .await?
        .into())
}

#[derive(Deserialize, Debug)]
struct TimelineParams {
    window: Option<String>,
    /// Whether to despike transient single-poll false positives. Defaults to
    /// `true` (filtering on) when omitted; set `?despike=false` to see the raw
    /// samples, including single-poll blips.
    despike: Option<bool>,
}

/// Parses a timeline window label into a duration. Supports `Nd` (days) and
/// `Nh` (hours), e.g. "7d", "30d". Defaults to 30 days when absent; errors on
/// anything unparsable so a typo surfaces rather than silently defaulting.
fn parse_timeline_window(window: Option<&str>) -> anyhow::Result<chrono::Duration> {
    let Some(raw) = window else {
        return Ok(chrono::Duration::days(30));
    };
    let raw = raw.trim();
    let (value, unit) = raw.split_at(
        raw.find(|c: char| !c.is_ascii_digit())
            .context("Invalid window: expected a number followed by 'd' or 'h'")?,
    );
    let value: i64 = value
        .parse()
        .context("Invalid window: expected a number followed by 'd' or 'h'")?;
    if !(1..=365).contains(&value) {
        anyhow::bail!("Invalid window: value must be between 1 and 365");
    }
    match unit {
        "d" => Ok(chrono::Duration::days(value)),
        "h" => Ok(chrono::Duration::hours(value)),
        other => anyhow::bail!("Invalid window unit '{other}'. Supported units: d, h"),
    }
}

async fn get_federation_health_timeline(
    Path(federation_id): Path<FederationId>,
    axum::extract::Query(params): axum::extract::Query<TimelineParams>,
    State(state): State<AppState>,
) -> crate::error::Result<impl IntoResponse> {
    let window = parse_timeline_window(params.window.as_deref())?;
    let despike = params.despike.unwrap_or(true);
    let timeline = state
        .observer
        .get_guardian_timeline(federation_id, window, despike)
        .await?;
    Ok(([(CACHE_CONTROL, HOT_CACHE_CONTROL)], Json(timeline)))
}

async fn get_federation_health_latency(
    Path(federation_id): Path<FederationId>,
    axum::extract::Query(params): axum::extract::Query<TimelineParams>,
    State(state): State<AppState>,
) -> crate::error::Result<impl IntoResponse> {
    let window = parse_timeline_window(params.window.as_deref())?;
    let series = state
        .observer
        .get_guardian_latency(federation_id, window)
        .await?;
    Ok(([(CACHE_CONTROL, HOT_CACHE_CONTROL)], Json(series)))
}

async fn get_federation_health_uptime(
    Path(federation_id): Path<FederationId>,
    axum::extract::Query(params): axum::extract::Query<TimelineParams>,
    State(state): State<AppState>,
) -> crate::error::Result<impl IntoResponse> {
    let window = parse_timeline_window(params.window.as_deref())?;
    let uptime = state
        .observer
        .federation_uptime(federation_id, window)
        .await?;
    Ok(([(CACHE_CONTROL, HOT_CACHE_CONTROL)], Json(uptime)))
}

async fn get_federation_overview(
    Path(federation_id): Path<FederationId>,
    State(state): State<AppState>,
) -> crate::error::Result<Json<serde_json::Value>> {
    let session_count = state
        .observer
        .federation_session_count(federation_id)
        .await?;
    let total_assets_msat = state.observer.get_federation_assets(federation_id).await?;

    Ok(json!({
        "session_count": session_count,
        "total_assets_msat": total_assets_msat
    })
    .into())
}

async fn get_federation_ecash_scatter(
    Path(federation_id): Path<FederationId>,
    State(state): State<AppState>,
) -> crate::error::Result<impl IntoResponse> {
    let scatter = state.observer.ecash_anon_scatter(federation_id).await?;
    Ok(([(CACHE_CONTROL, HOT_CACHE_CONTROL)], Json(scatter)))
}

async fn get_federation_totals(
    State(state): State<AppState>,
) -> crate::error::Result<impl IntoResponse> {
    let totals = state.observer.totals().await?;
    Ok(([(CACHE_CONTROL, HOT_CACHE_CONTROL)], Json(totals)))
}

#[derive(Deserialize, Debug)]
struct GlobalActivityParams {
    days: Option<u32>,
}

/// Fleet-wide daily activity (volume + tx count), summed across every
/// federation. Powers the global activity chart on the home page.
async fn get_global_activity(
    Query(params): Query<GlobalActivityParams>,
    State(state): State<AppState>,
) -> crate::error::Result<impl IntoResponse> {
    let points = state
        .observer
        .global_activity(params.days.unwrap_or(90))
        .await?;
    Ok(([(CACHE_CONTROL, HOT_CACHE_CONTROL)], Json(points)))
}

/// Fleet-wide per-day, per-type activity (fedimint grain), for the Network-page
/// stacked-by-type chart. Same `day -> kind -> {num_transactions,
/// amount_transferred}` shape as the per-federation stacked histogram's
/// `fedimint` grain.
async fn get_global_stacked_activity(
    State(state): State<AppState>,
) -> crate::error::Result<impl IntoResponse> {
    let data = state.observer.global_stacked_activity().await?;
    Ok(([(CACHE_CONTROL, HOT_CACHE_CONTROL)], Json(data)))
}

async fn publish_rating_event(
    State(state): State<AppState>,
    Json(event): Json<nostr_sdk::Event>,
) -> crate::error::Result<()> {
    Ok(state.observer.submit_rating(event).await?)
}

#[derive(Deserialize, Debug)]
struct BackfillParams {
    session_start: Option<i32>,
    // Kept for API compatibility; replay always runs to the current tip.
    #[allow(dead_code)]
    session_end: Option<i32>,
}

/// Resets all module cursors of the federation to `session_start` (default 0).
/// The regular dispatch engine then replays the sessions; all writes are
/// idempotent so re-processing existing data is safe.
async fn backfill_federation(
    Path(federation_id): Path<FederationId>,
    AuthBearer(auth): AuthBearer,
    State(state): State<AppState>,
    Json(params): Json<BackfillParams>,
) -> crate::error::Result<()> {
    state.observer.check_auth(&auth)?;

    let session_start = params.session_start.unwrap_or(0);
    state
        .observer
        .connection()
        .await?
        .execute(
            "UPDATE module_progress SET next_session_index = LEAST(next_session_index, $2)
             WHERE federation_id = $1",
            &[&federation_id.consensus_encode_to_vec(), &session_start],
        )
        .await
        .map_err(anyhow::Error::from)?;

    Ok(())
}

/// Tags for [`FederationSummary::tags`].
///
/// `manifold`: set up by Manifold, which names every guardian `fm-` followed
/// by eight hex digits. The config carries no explicit marker, so the naming
/// scheme is the only signal; requiring it of every guardian keeps a single
/// coincidentally named guardian from tagging a federation.
fn federation_tags(config: &fedimint_core::config::ClientConfig) -> Vec<String> {
    let is_manifold_name = |name: &str| {
        name.strip_prefix("fm-").is_some_and(|id| {
            id.len() == 8 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    };
    let mut tags = Vec::new();
    if config
        .global
        .api_endpoints
        .values()
        .all(|peer| is_manifold_name(&peer.name))
    {
        tags.push("manifold".to_owned());
    }
    tags
}

impl FederationObserver {
    /// Returns the cached fleet-wide federation summaries (the home-page list),
    /// refreshed on the matview refresh cycle (see `refresh_views_inner`).
    /// Before the first refresh cycle completes, computes and caches them on
    /// demand so a freshly started process still serves the list immediately.
    /// This is the hottest page's payload and each build fans several
    /// per-federation queries across the whole fleet, so it must be served from
    /// cache rather than recomputed per request.
    pub async fn list_federation_summaries(&self) -> anyhow::Result<Vec<FederationSummary>> {
        if let Some(summaries) = self.cached_federation_summaries().read().await.clone() {
            return Ok(summaries);
        }

        let summaries = self.compute_federation_summaries().await?;
        *self.cached_federation_summaries().write().await = Some(summaries.clone());
        Ok(summaries)
    }

    /// Computes the fleet-wide federation summaries from scratch. Expensive:
    /// fans a handful of per-federation queries (assets, all-time totals,
    /// activity, rating and the 30-day uptime scan) across every federation.
    /// Called on the matview refresh cycle (`refresh_views_inner`) and, as a
    /// fallback, by [`Self::list_federation_summaries`] before the cache is
    /// warm.
    pub async fn compute_federation_summaries(&self) -> anyhow::Result<Vec<FederationSummary>> {
        let federations = self.list_federations().await?;

        // Fetch the fleet-wide guardian health ONCE and share it across every
        // per-federation summary, rather than recomputing it per federation.
        let health = self.get_guardian_health_summary().await?;

        join_all(federations.into_iter().map(|federation| {
            let health = &health;
            async move {
                self.federation_summary_with_health(federation.federation_id, health)
                    .await
            }
        }))
        .await
        .into_iter()
        .collect()
    }

    pub async fn federation_summary(
        &self,
        federation_id: FederationId,
    ) -> anyhow::Result<FederationSummary> {
        let health = self.get_guardian_health_summary().await?;
        self.federation_summary_with_health(federation_id, &health)
            .await
    }

    /// Summary for a single federation: name, health, assets, recent
    /// activity, invite code and nostr rating. Used both by
    /// `list_federation_summaries` (fleet overview) and the single-federation
    /// `/federations/:federation_id/summary` endpoint.
    /// Builds one federation's summary using an already-fetched fleet health
    /// map, so callers folding over many federations pay the (fleet-wide)
    /// guardian-health query once instead of once per federation.
    async fn federation_summary_with_health(
        &self,
        federation_id: FederationId,
        health_summary: &std::collections::BTreeMap<FederationId, FederationHealth>,
    ) -> anyhow::Result<FederationSummary> {
        let federation = self
            .get_federation(federation_id)
            .await?
            .context("Federation doesn't exist")?;

        let deposits = self.get_federation_assets(federation.federation_id).await?;

        let (total_tx_count, total_volume) = self
            .get_federation_all_time_totals(federation.federation_id)
            .await?;

        let name = self
            .consensus_meta_cache()
            .fetch_meta_cached(&config_to_json(federation.config.clone(), self.registry())?)
            .await
            .and_then(|meta| meta.get_as::<String>("federation_name"))
            .or_else(|| {
                federation
                    .config
                    .global
                    .meta
                    .get("federation_name")
                    .cloned()
            });

        let health = health_summary
            .get(&federation.federation_id)
            .copied()
            .unwrap_or(FederationHealth::Offline);

        let last_7d_activity = self
            .federation_activity(federation.federation_id, 7)
            .await?;

        // Threshold-aware operable uptime over the last 30 days, matching the
        // badge on the federation-detail page. `None` when there are no health
        // samples yet. This is the expensive part of the summary (a 30-day scan
        // of `guardian_health`), which is why the fleet list is cached and
        // rebuilt off the request path (see `list_federation_summaries`).
        let uptime_pct = self
            .federation_uptime(federation.federation_id, chrono::Duration::days(30))
            .await?
            .uptime_pct;

        let (first_peer_id, first_peer_url) = federation
            .config
            .global
            .api_endpoints
            .first_key_value()
            .expect("At least one peer");
        let invite = InviteCode::new(
            first_peer_url.url.clone(),
            *first_peer_id,
            federation.federation_id,
            None,
        )
        .to_string();

        Ok(FederationSummary {
            id: federation.federation_id,
            name,
            last_7d_activity,
            deposits,
            invite,
            nostr_votes: self.federation_rating(federation.federation_id).await?,
            health,
            total_volume,
            total_tx_count,
            uptime_pct,
            guardians: federation.config.global.api_endpoints.len() as u32,
            tags: federation_tags(&federation.config),
        })
    }

    /// All-time (`tx_count`, `volume`) for a federation, summed from the
    /// `federation_tx_daily` matview (schema/core/v5.sql). That matview already
    /// precomputes per-federation daily rollups keyed by `(federation_id,
    /// day)`, so this is a cheap index range scan rather than a full
    /// `transactions`/`transaction_inputs` aggregate. `volume` mirrors
    /// `federation_tx_daily.volume_msat` (summed transaction input amounts),
    /// the same grain the fleet-wide `/federations/totals` reports. Federations
    /// with no rows yet return `(0, Amount::ZERO)`.
    async fn get_federation_all_time_totals(
        &self,
        federation_id: FederationId,
    ) -> anyhow::Result<(u64, Amount)> {
        #[derive(Debug, FromRow)]
        struct AllTimeTotalsRow {
            tx_count: i64,
            volume_msat: i64,
        }

        // language=postgresql
        let row = query_one::<AllTimeTotalsRow>(
            &self.connection().await?,
            "
            SELECT COALESCE(SUM(tx_count), 0)::bigint    AS tx_count,
                   COALESCE(SUM(volume_msat), 0)::bigint AS volume_msat
            FROM federation_tx_daily
            WHERE federation_id = $1
        ",
            &[&federation_id.consensus_encode_to_vec()],
        )
        .await?;

        Ok((
            row.tx_count as u64,
            Amount::from_msats(row.volume_msat as u64),
        ))
    }

    /// Fleet-wide per-day, per-type activity (fedimint grain), summed across
    /// every federation from `federation_tx_kind_daily` (a small matview that
    /// excludes the 102.5-sat test txns and all their contract legs, see
    /// schema/core/v13.sql).
    /// Shape mirrors the per-federation stacked histogram's `fedimint`
    /// grain: `day -> kind -> {num_transactions, amount_transferred}`.
    async fn global_stacked_activity(
        &self,
    ) -> anyhow::Result<
        std::collections::BTreeMap<
            NaiveDate,
            std::collections::BTreeMap<String, FederationActivity>,
        >,
    > {
        #[derive(Debug, FromRow)]
        struct Row {
            date: NaiveDate,
            kind: String,
            count: i64,
            amount: i64,
        }
        let rows = query::<Row>(
            &self.connection().await?,
            // language=postgresql
            "SELECT day AS date, kind AS kind,
                    SUM(tx_count)::bigint    AS count,
                    SUM(volume_msat)::bigint AS amount
             FROM federation_tx_kind_daily
             GROUP BY day, kind
             ORDER BY day, kind",
            &[],
        )
        .await?;

        let mut out: std::collections::BTreeMap<
            NaiveDate,
            std::collections::BTreeMap<String, FederationActivity>,
        > = std::collections::BTreeMap::new();
        for r in rows {
            out.entry(r.date).or_default().insert(
                r.kind,
                FederationActivity {
                    num_transactions: r.count as u64,
                    amount_transferred: Amount::from_msats(r.amount as u64),
                },
            );
        }
        Ok(out)
    }

    /// Fleet-wide daily activity over the last `days` days, summed across every
    /// federation from the `federation_tx_daily` matview (one cheap grouped
    /// scan). Days with no activity anywhere are simply absent.
    async fn global_activity(&self, days: u32) -> anyhow::Result<Vec<GlobalActivityPoint>> {
        #[derive(Debug, FromRow)]
        struct GlobalActivityRow {
            date: NaiveDate,
            tx_count: i64,
            volume_msat: i64,
        }

        let since = (chrono::offset::Utc::now() - chrono::Duration::days(days as i64)).date_naive();
        // language=postgresql
        let rows = query::<GlobalActivityRow>(
            &self.connection().await?,
            "
            SELECT day                          AS date,
                   SUM(tx_count)::bigint        AS tx_count,
                   SUM(volume_msat)::bigint     AS volume_msat
            FROM federation_tx_daily
            WHERE day >= $1
            GROUP BY day
            ORDER BY day
        ",
            &[&since],
        )
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| GlobalActivityPoint {
                date: r.date.to_string(),
                tx_count: r.tx_count as u64,
                volume_msat: r.volume_msat as u64,
            })
            .collect())
    }

    async fn federation_activity(
        &self,
        federation_id: FederationId,
        days: u32,
    ) -> anyhow::Result<Vec<FederationActivity>> {
        #[derive(Debug, FromRow)]
        struct FederationActivityRow {
            date: NaiveDate,
            tx_count: i64,
            total_amount: i64,
        }

        let now = chrono::offset::Utc::now();

        // Served from the `federation_tx_daily` matview (schema/core/v5.sql),
        // which precomputes this per-day aggregate for every federation. This
        // used to run a correlated per-tx input-sum aggregate live, once per
        // federation on the home page (73x). We fetch a slightly wider window
        // than requested and `last_n_day_iter` below selects the exact days.
        // language=postgresql
        let activity = query::<FederationActivityRow>(
            &self.connection().await?,
            "
            SELECT day         AS date,
                   tx_count    AS tx_count,
                   volume_msat AS total_amount
            FROM federation_tx_daily
            WHERE federation_id = $1 AND day >= $2
            ORDER BY day;
        ",
            &[
                &federation_id.consensus_encode_to_vec(),
                &(now - chrono::Duration::days(8)).date_naive(),
            ],
        )
        .await?;

        Ok(last_n_day_iter(now.date_naive(), days)
            .map(|date| {
                let (tx_count, total_amt) = activity
                    .iter()
                    .find(|row| row.date == date)
                    .map(|row| (row.tx_count, row.total_amount))
                    .unwrap_or((0, 0));
                FederationActivity {
                    num_transactions: tx_count as u64,
                    amount_transferred: Amount::from_msats(total_amt as u64),
                }
            })
            .collect())
    }

    /// On-chain assets held by the federation, summing the v1 `wallet` and v2
    /// `walletv2` modules (walletv2-only federations would otherwise net to 0).
    ///
    /// - v1 `wallet`: peg-in deposits (inputs) minus peg-out withdrawals
    ///   (outputs), the exact consensus values.
    /// - v2 `walletv2`: the EXACT current on-chain balance, read as the value
    ///   of the federation's single consolidated UTXO (the latest resolved
    ///   `fmo_walletv2.wallet_utxos` row, derived from the wallet-tx txids
    ///   announced in consensus and looked up on an explorer). If no such row
    ///   is resolved yet (e.g. the version-bump replay + explorer backfill
    ///   hasn't caught up), we fall back to the old input(+)/output(-) netting,
    ///   which is fee-approximate (provably low by the mandatory per-item
    ///   walletv2 fees) but never worse than before this change.
    pub async fn get_federation_assets(
        &self,
        federation_id: FederationId,
    ) -> anyhow::Result<Amount> {
        let fed = federation_id.consensus_encode_to_vec();
        let conn = self.connection().await?;

        #[derive(Debug, FromRow)]
        struct AssetNettingRow {
            wallet_net_msat: i64,
            walletv2_net_msat: i64,
        }

        // Baseline: per-module netting of exact input/output amounts. Always
        // available (reads core structural tables).
        let netting = query_one::<AssetNettingRow>(
            &conn,
            "
        SELECT
            CAST((SELECT COALESCE(SUM(amount_msat), 0) FROM transaction_inputs
                  WHERE kind = 'wallet' AND federation_id = $1) -
                 (SELECT COALESCE(SUM(amount_msat), 0) FROM transaction_outputs
                  WHERE kind = 'wallet' AND federation_id = $1) AS BIGINT) AS wallet_net_msat,
            CAST((SELECT COALESCE(SUM(amount_msat), 0) FROM transaction_inputs
                  WHERE kind = 'walletv2' AND federation_id = $1) -
                 (SELECT COALESCE(SUM(amount_msat), 0) FROM transaction_outputs
                  WHERE kind = 'walletv2' AND federation_id = $1) AS BIGINT) AS walletv2_net_msat
        ",
            &[&fed],
        )
        .await?;

        // Prefer the exact walletv2 UTXO value when available. Guard the
        // cross-schema reference so core stays decoupled from whether the
        // walletv2 module (and its schema) is registered at all — Postgres
        // validates all table references at parse time, so we can't reference
        // `fmo_walletv2.wallet_utxos` in a query unless it exists.
        //
        // "Latest resolved UTXO" ranks each txid by its FIRST appearance (min
        // session_index, then min item_index within that session), not any
        // appearance: the walletv2 server re-emits a `Signatures` CI for every
        // still-unfinalized tx, once per peer, each session until it finalizes,
        // and within a session those items are ordered by txid (BTreeMap key
        // order), not creation order. So an older-but-still-pending tx
        // re-announced in a later session can carry a higher `(session, item)`
        // than the genuinely newer tx; first-appearance ranking avoids
        // returning its stale value. (Two distinct txids first announced in the
        // same session remain ambiguous, but that is transient until one
        // finalizes.) This mirrors `LATEST_RESOLVED_UTXO_FROM` in the walletv2
        // module.
        // Only trust the exact UTXO value once (a) walletv2 has replayed to the
        // federation's tip AND (b) the LATEST recorded transition is resolved.
        // Otherwise the "latest resolved" row is a stale intermediate UTXO from
        // partway through the replay/esplora backfill — using it would show a
        // wrong historical balance. Until both hold, fall back to netting (a
        // close estimate). Note the inner pick does NOT filter on resolved: we
        // want the value of the genuinely-latest recorded transition (NULL if
        // it isn't resolved yet), not the latest resolved one.
        #[derive(Debug, FromRow)]
        struct Walletv2ExactRow {
            latest_utxo_msat: Option<i64>,
            caught_up: bool,
        }
        let walletv2_exact_msat = if self.walletv2_utxos_table_exists(&conn).await? {
            let row = query_one::<Walletv2ExactRow>(
                &conn,
                "SELECT
                    (SELECT utxo_value_msat FROM (
                        SELECT DISTINCT ON (txid)
                               txid, session_index, item_index, utxo_value_msat
                        FROM fmo_walletv2.wallet_utxos
                        WHERE federation_id = $1
                        ORDER BY txid, session_index ASC, item_index ASC
                    ) firsts
                    ORDER BY session_index DESC, item_index DESC
                    LIMIT 1) AS latest_utxo_msat,
                    COALESCE(
                        (SELECT next_session_index FROM module_progress
                         WHERE module_kind = 'walletv2' AND federation_id = $1)
                        >= (SELECT COALESCE(MAX(session_index), 0) + 1 FROM sessions
                            WHERE federation_id = $1 AND data IS NOT NULL),
                        false
                    ) AS caught_up",
                &[&fed],
            )
            .await?;
            if row.caught_up {
                row.latest_utxo_msat
            } else {
                None
            }
        } else {
            None
        };

        let walletv2_msat = walletv2_exact_msat.unwrap_or(netting.walletv2_net_msat);
        let total_msat = (netting.wallet_net_msat + walletv2_msat).max(0);

        Ok(Amount::from_msats(total_msat as u64))
    }

    /// Whether the `fmo_walletv2.wallet_utxos` table exists (i.e. the walletv2
    /// module is registered and its schema migrated). Uses `to_regclass`,
    /// which returns NULL for an absent relation instead of erroring.
    async fn walletv2_utxos_table_exists(
        &self,
        conn: &deadpool_postgres::Object,
    ) -> anyhow::Result<bool> {
        Ok(query_value::<Option<String>>(
            conn,
            "SELECT to_regclass('fmo_walletv2.wallet_utxos')::text",
            &[],
        )
        .await?
        .is_some())
    }

    /// Returns the cached totals (refreshed on the matview refresh cycle,
    /// see `refresh_views_inner`). Before the first refresh cycle has
    /// completed, computes and caches them on demand so a freshly started
    /// process still serves totals immediately.
    pub async fn totals(&self) -> anyhow::Result<FedimintTotals> {
        if let Some(totals) = self.cached_totals().read().await.clone() {
            return Ok(totals);
        }

        let totals = self.compute_totals().await?;
        *self.cached_totals().write().await = Some(totals.clone());
        Ok(totals)
    }

    /// Computes the fleet-wide totals from scratch. Expensive: scans
    /// `transactions`/`transaction_inputs` in full. Called on the matview
    /// refresh cycle (`refresh_views_inner`) and, as a fallback, once by
    /// [`Self::totals`] before the cache is warm.
    pub async fn compute_totals(&self) -> anyhow::Result<FedimintTotals> {
        #[derive(Debug, FromRow)]
        struct FedimintTotalsResult {
            federations: i64,
            tx_count: i64,
            tx_volume: i64,
        }

        let offline_federations = self
            .get_guardian_health_summary()
            .await?
            .values()
            .filter(|&health| *health == FederationHealth::Offline)
            .count() as u64;

        // Exclude 102.5-sat (102_500 msat) test transactions — throwaway
        // txns of exactly this value spam the fleet totals. A transaction is
        // "test" when its total input amount equals 102_500 msat; those are
        // dropped from both the count and the volume.
        let totals = query_one::<FedimintTotalsResult>(
            &self.connection().await?,
            // language=postgresql
            "
                WITH tx_vol AS (
                    SELECT SUM(amount_msat) AS vol
                    FROM transaction_inputs
                    GROUP BY federation_id, txid
                )
                SELECT (SELECT count(*) FROM federations)::bigint AS federations,
                       ((SELECT count(*) FROM transactions)
                         - (SELECT count(*) FROM tx_vol WHERE vol = 102500))::bigint AS tx_count,
                       (SELECT COALESCE(SUM(vol), 0) FROM tx_vol WHERE vol <> 102500)::bigint AS tx_volume
            ",
            &[],
        )
        .await?;

        Ok(FedimintTotals {
            federations: (totals.federations as u64) - offline_federations,
            tx_count: totals.tx_count as u64,
            tx_volume: Amount::from_msats(totals.tx_volume as u64),
        })
    }

    /// Scatter-plot data for ecash-spend anonymity over time (Ecash tab):
    /// a random sample (capped at 4000) of per-transaction spend-side
    /// `ecash_anon_bits` points, plus rolling-7d p10/p50/p90 percentile
    /// lines, both timestamped via `session_times.estimated_session_timestamp`.
    ///
    /// The percentile query computes the rolling window by exploding each
    /// point into the (up to) 7 day-buckets whose trailing 7-day window it
    /// falls in, then grouping by bucket day — O(7 × points) rather than a
    /// per-day lateral rescan of the whole table.
    pub async fn ecash_anon_scatter(
        &self,
        federation_id: FederationId,
    ) -> anyhow::Result<EcashAnonScatter> {
        let fed = federation_id.consensus_encode_to_vec();
        let conn = self.connection().await?;

        #[derive(Debug, FromRow)]
        struct PointRow {
            t: i64,
            bits: f64,
        }

        // language=postgresql
        let points = query::<PointRow>(
            &conn,
            "
            SELECT extract(epoch FROM st.estimated_session_timestamp)::bigint AS t,
                   tp.ecash_anon_bits AS bits
            FROM transaction_privacy tp
            JOIN transactions tr USING (federation_id, txid)
            JOIN session_times st ON st.federation_id = tr.federation_id
                                  AND st.session_index = tr.session_index
            WHERE tp.federation_id = $1 AND tp.ecash_anon_bits IS NOT NULL
              AND st.estimated_session_timestamp IS NOT NULL
            ORDER BY random() LIMIT 4000
            ",
            &[&fed],
        )
        .await?;

        #[derive(Debug, FromRow)]
        struct PercentileRow {
            t: i64,
            p10: f64,
            p50: f64,
            p90: f64,
        }

        // language=postgresql
        let percentiles = query::<PercentileRow>(
            &conn,
            "
            WITH pts AS (
                SELECT st.estimated_session_timestamp AS ts, tp.ecash_anon_bits AS bits
                FROM transaction_privacy tp
                JOIN transactions tr USING (federation_id, txid)
                JOIN session_times st ON st.federation_id = tr.federation_id
                                      AND st.session_index = tr.session_index
                WHERE tp.federation_id = $1 AND tp.ecash_anon_bits IS NOT NULL
                  AND st.estimated_session_timestamp IS NOT NULL
            ),
            exploded AS (
                SELECT gs.day, p.bits
                FROM pts p
                CROSS JOIN LATERAL generate_series(date_trunc('day', p.ts),
                                                   date_trunc('day', p.ts) + interval '6 days',
                                                   interval '1 day') AS gs(day)
            )
            SELECT extract(epoch FROM day)::bigint AS t,
                   percentile_cont(0.1) WITHIN GROUP (ORDER BY bits) AS p10,
                   percentile_cont(0.5) WITHIN GROUP (ORDER BY bits) AS p50,
                   percentile_cont(0.9) WITHIN GROUP (ORDER BY bits) AS p90
            FROM exploded GROUP BY day ORDER BY day
            ",
            &[&fed],
        )
        .await?;

        Ok(EcashAnonScatter {
            points: points
                .into_iter()
                .map(|r| EcashAnonPoint {
                    t: r.t,
                    bits: r.bits,
                })
                .collect(),
            percentiles: percentiles
                .into_iter()
                .map(|r| EcashAnonPercentile {
                    t: r.t,
                    p10: r.p10,
                    p50: r.p50,
                    p90: r.p90,
                })
                .collect(),
        })
    }
}

fn last_n_day_iter(now: NaiveDate, days: u32) -> impl Iterator<Item = NaiveDate> {
    (0..days)
        .rev()
        .map(move |day| now - chrono::Duration::days(day as i64))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use fedimint_core::config::{ClientConfig, GlobalClientConfig, PeerUrl};
    use fedimint_core::module::CoreConsensusVersion;
    use fedimint_core::PeerId;

    use super::{federation_tags, last_n_day_iter, parse_timeline_window};

    fn config(guardians: &[&str]) -> ClientConfig {
        ClientConfig {
            global: GlobalClientConfig {
                api_endpoints: guardians
                    .iter()
                    .enumerate()
                    .map(|(i, name)| {
                        (
                            PeerId::from(i as u16),
                            PeerUrl {
                                url: "wss://example.com/".parse().expect("valid url"),
                                name: (*name).to_owned(),
                            },
                        )
                    })
                    .collect(),
                broadcast_public_keys: None,
                consensus_version: CoreConsensusVersion::new(2, 0),
                meta: BTreeMap::new(),
            },
            modules: BTreeMap::new(),
        }
    }

    #[test]
    fn manifold_tag_needs_every_guardian_to_match_the_naming_scheme() {
        assert_eq!(
            federation_tags(&config(&["fm-0eda9f06", "fm-1737fa55"])),
            vec!["manifold"]
        );
        assert!(federation_tags(&config(&["fm-0eda9f06", "kaladin"])).is_empty());
        assert!(federation_tags(&config(&["fm-0EDA9F06"])).is_empty());
        assert!(federation_tags(&config(&["fm-0eda9f0"])).is_empty());
        assert!(federation_tags(&config(&["fm-0eda9f06x"])).is_empty());
    }

    #[test]
    fn test_parse_timeline_window() {
        assert_eq!(
            parse_timeline_window(None).unwrap(),
            chrono::Duration::days(30)
        );
        assert_eq!(
            parse_timeline_window(Some("7d")).unwrap(),
            chrono::Duration::days(7)
        );
        assert_eq!(
            parse_timeline_window(Some("30d")).unwrap(),
            chrono::Duration::days(30)
        );
        assert_eq!(
            parse_timeline_window(Some("24h")).unwrap(),
            chrono::Duration::hours(24)
        );
        assert!(parse_timeline_window(Some("d")).is_err());
        assert!(parse_timeline_window(Some("7")).is_err());
        assert!(parse_timeline_window(Some("7w")).is_err());
        assert!(parse_timeline_window(Some("0d")).is_err());
        assert!(parse_timeline_window(Some("banana")).is_err());
    }

    #[test]
    fn test_day_iter() {
        let now = chrono::offset::Utc::now().date_naive();
        let days = 7;
        let last_7_days = last_n_day_iter(now, days).collect::<Vec<_>>();
        assert_eq!(last_7_days.len(), days as usize);
        assert_eq!(last_7_days[6], now);
        assert_eq!(last_7_days[0], now - chrono::Duration::days(6));
    }
}
