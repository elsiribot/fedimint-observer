//! Aggregated activity across an arbitrary set of federations, re-bucketed
//! from the hourly rollups (`schema/core/v16.sql`). Backs the activity page.

use anyhow::ensure;
use axum::extract::State;
use axum::Json;
use fedimint_core::encoding::Encodable;
use fedimint_core::Amount;
use fmo_api_types::{
    ActivityAggregate, ActivityAggregateRequest, ActivityBucket, ActivityByBucket,
    FederationActivity,
};
use postgres_from_row::FromRow;

use crate::api::AppState;
use crate::observer::FederationObserver;
use crate::query::query;

pub(super) async fn aggregate_activity(
    State(state): State<AppState>,
    Json(request): Json<ActivityAggregateRequest>,
) -> crate::error::Result<Json<ActivityAggregate>> {
    Ok(Json(state.observer.aggregate_activity(&request).await?))
}

/// SQL expression turning the local timestamp `local` into the bucket key
/// documented on [`ActivityByBucket`].
fn bucket_expr(bucket: ActivityBucket) -> &'static str {
    match bucket {
        ActivityBucket::Day => "to_char(local, 'YYYY-MM-DD')",
        ActivityBucket::Week => "to_char(date_trunc('week', local), 'YYYY-MM-DD')",
        ActivityBucket::Month => "to_char(date_trunc('month', local), 'YYYY-MM-DD')",
        ActivityBucket::HourOfDay => "EXTRACT(hour FROM local)::int::text",
        ActivityBucket::DayOfWeek => "EXTRACT(isodow FROM local)::int::text",
    }
}

impl FederationObserver {
    /// Sums the hourly rollups of the requested federations into the
    /// requested buckets, at both grains. See [`ActivityAggregateRequest`].
    pub async fn aggregate_activity(
        &self,
        request: &ActivityAggregateRequest,
    ) -> anyhow::Result<ActivityAggregate> {
        let timezone = request.timezone.as_deref().unwrap_or("UTC");
        // Postgres would reject an unknown zone anyway, but its lenient parser
        // also accepts POSIX-style specs with surprising semantics; only let
        // plain IANA names through.
        ensure!(
            !timezone.is_empty()
                && timezone.len() <= 64
                && timezone
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "/_+-".contains(c)),
            "Invalid time zone"
        );

        let federations: Option<Vec<Vec<u8>>> = request
            .federations
            .as_ref()
            .map(|ids| ids.iter().map(|id| id.consensus_encode_to_vec()).collect());

        let conn = self.connection().await?;
        let mut grains = Vec::with_capacity(2);
        for view in ["user_tx_hourly", "federation_tx_kind_hourly"] {
            // `hour` is a UTC timestamp; shift it into the requested zone
            // before bucketing so days, weeks and hours of day are local.
            let sql = format!(
                "SELECT {bucket}                  AS bucket,
                        kind                      AS kind,
                        SUM(tx_count)::bigint     AS count,
                        SUM(volume_msat)::bigint  AS amount
                 FROM (SELECT (hour AT TIME ZONE 'UTC') AT TIME ZONE $2 AS local,
                              kind, tx_count, volume_msat
                       FROM {view}
                       WHERE $1::bytea[] IS NULL OR federation_id = ANY ($1)) hourly
                 WHERE ($3::date IS NULL OR local >= $3::date)
                   AND ($4::date IS NULL OR local < $4::date + 1)
                 GROUP BY 1, 2",
                bucket = bucket_expr(request.bucket),
            );
            let rows = query::<Row>(
                &conn,
                &sql,
                &[&federations, &timezone, &request.from, &request.to],
            )
            .await?;

            let mut by_bucket = ActivityByBucket::new();
            for row in rows {
                by_bucket.entry(row.bucket).or_default().insert(
                    row.kind,
                    FederationActivity {
                        num_transactions: row.count as u64,
                        amount_transferred: Amount::from_msats(row.amount as u64),
                    },
                );
            }
            grains.push(by_bucket);
        }

        let fedimint = grains.pop().expect("two grains");
        let user = grains.pop().expect("two grains");
        Ok(ActivityAggregate { user, fedimint })
    }
}

#[derive(Debug, FromRow)]
struct Row {
    bucket: String,
    kind: String,
    count: i64,
    amount: i64,
}
