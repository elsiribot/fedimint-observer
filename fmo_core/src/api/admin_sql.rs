//! Admin-only read-only SQL access.
//!
//! `POST /admin/query` runs a single caller-supplied SELECT and returns the
//! rows as JSON; it requires the admin bearer token (`FO_ADMIN_AUTH`). The
//! public `GET /llms.txt` (mounted top-level in `build_router`) returns a
//! plain-text guide + the live database schema for an LLM/agent to consume
//! before querying — structure only, no data, so it needs no auth.
//!
//! The query path is read-only by construction, enforced in depth:
//!   1. the statement runs inside a `READ ONLY` transaction, so Postgres itself
//!      rejects INSERT/UPDATE/DELETE/DDL, sequence writes, data-modifying CTEs,
//!      and side-effecting functions;
//!   2. the query is wrapped as a sub-SELECT (`SELECT ... FROM (<sql>) ...`),
//!      which only accepts a single SELECT/VALUES/WITH…SELECT — anything else
//!      (or statement stacking via `;`) is a syntax error;
//!   3. a `statement_timeout` bounds runtime and a `LIMIT` bounds row count;
//!   4. the transaction is always rolled back.

use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use axum_auth::AuthBearer;
use serde::Deserialize;
use serde_json::{json, Value};

use super::AppState;

const DEFAULT_ROW_LIMIT: i64 = 1_000;
const MAX_ROW_LIMIT: i64 = 50_000;
const STATEMENT_TIMEOUT_MS: i64 = 30_000;
const LOCK_TIMEOUT_MS: i64 = 5_000;

/// Authed admin routes, nested under `/admin`. `llms_txt` is intentionally NOT
/// here — it is mounted unauthenticated at top-level `/llms.txt` (see
/// `build_router`) per the llms.txt discovery convention.
pub fn get_admin_routes() -> Router<AppState> {
    Router::new().route("/query", post(run_query))
}

#[derive(Deserialize)]
struct QueryRequest {
    /// A single read-only SQL statement (SELECT / WITH … SELECT / VALUES).
    sql: String,
    /// Max rows to return (default 1000, capped at 50000).
    #[serde(default)]
    limit: Option<i64>,
}

async fn run_query(
    AuthBearer(auth): AuthBearer,
    State(state): State<AppState>,
    Json(req): Json<QueryRequest>,
) -> crate::error::Result<Json<Value>> {
    state.observer.check_auth(&auth)?;

    let row_limit = req
        .limit
        .unwrap_or(DEFAULT_ROW_LIMIT)
        .clamp(1, MAX_ROW_LIMIT);

    // A single statement only. The sub-SELECT wrap below already rejects
    // stacking, but stripping one trailing ';' lets the common "SELECT …;"
    // through while still refusing any interior ';'.
    let sql = req.sql.trim().trim_end_matches(';').trim();
    if sql.is_empty() {
        return Err(anyhow::anyhow!("empty query").into());
    }
    if sql.contains(';') {
        return Err(anyhow::anyhow!("only a single statement is allowed (remove ';')").into());
    }

    let mut conn = state.observer.pool().get().await?;
    let tx = conn.transaction().await?;
    // Must precede any query in the transaction.
    tx.batch_execute(&format!(
        "SET TRANSACTION READ ONLY; \
         SET LOCAL statement_timeout = {STATEMENT_TIMEOUT_MS}; \
         SET LOCAL lock_timeout = {LOCK_TIMEOUT_MS};"
    ))
    .await?;

    // `to_jsonb` is total over every column type, so any SELECT result becomes
    // one JSON array of row objects. The inner LIMIT caps the row count.
    let wrapped = format!(
        "SELECT COALESCE(jsonb_agg(to_jsonb(_r)), '[]'::jsonb) \
         FROM (SELECT * FROM ({sql}) _user_query LIMIT {row_limit}) _r"
    );
    let result = tx.query_one(&wrapped, &[]).await;
    // Always roll back — for a read this is a no-op, and on error it clears the
    // aborted transaction before the connection returns to the pool.
    let _ = tx.rollback().await;

    let row = result.map_err(|e| {
        // `tokio_postgres::Error`'s Display is only the kind ("db error"); the
        // useful Postgres text (syntax error, read-only rejection, …) lives in
        // the DbError. Surface it so a caller can fix the query.
        let detail = e
            .as_db_error()
            .map(|db| db.message().to_string())
            .unwrap_or_else(|| e.to_string());
        anyhow::anyhow!("SQL error: {detail}")
    })?;
    let rows: Value = row.get(0);
    let row_count = rows.as_array().map(|a| a.len()).unwrap_or(0);
    Ok(Json(json!({
        "rows": rows,
        "row_count": row_count,
        "row_limit": row_limit,
        // True if the cap was hit, so the caller knows more rows may exist.
        "truncated": row_count as i64 >= row_limit,
    })))
}

/// Public (unauthenticated) llms.txt, mounted at top-level `/llms.txt` per the
/// discovery convention. Exposes only the usage guide + live schema structure —
/// never any data — so it needs no auth; the `/admin/query` endpoint it
/// documents stays bearer-gated.
pub async fn llms_txt(State(state): State<AppState>) -> crate::error::Result<impl IntoResponse> {
    let schema = render_schema(&state).await?;
    let body = format!("{USAGE}\n\n{schema}");
    Ok(([(CONTENT_TYPE, "text/plain; charset=utf-8")], body))
}

const USAGE: &str = r#"# Fedimint Observer — admin SQL API (llms.txt)

This is a read-only SQL gateway over the Fedimint Observer PostgreSQL database.
It is meant for an operator or agent to explore the data ad hoc. This document
is public; the query endpoint below requires the admin bearer token.

## Endpoints

POST /admin/query
  Runs ONE read-only SQL statement and returns the rows as JSON.
  Headers: Authorization: Bearer <FO_ADMIN_AUTH>; Content-Type: application/json
  Body:    {"sql": "SELECT ...", "limit": 1000}
             - sql:   a single SELECT / WITH … SELECT / VALUES statement.
             - limit: optional, max rows (default 1000, hard cap 50000).
  Returns: {"rows": [ {col: val, ...}, ... ],
            "row_count": N, "row_limit": L, "truncated": bool}
  On a SQL error the response is HTTP 400 with the Postgres error text.

GET /llms.txt
  This document (public, no auth): usage + the live schema below.

## Read-only guarantees (why arbitrary SQL is safe here)

  * The statement runs in a `READ ONLY` transaction, so Postgres rejects any
    write (INSERT/UPDATE/DELETE), DDL, sequence write, or side-effecting call.
  * It is wrapped as a sub-SELECT, so only a single query is accepted; multiple
    statements or non-SELECT commands are a syntax error.
  * `statement_timeout` (30s) and the row `limit` bound cost; the transaction is
    always rolled back.

## Tips

  * Timestamps: session times live in `public.session_times`
    (`estimated_session_timestamp`); join on (federation_id, session_index).
  * `federation_id` is BYTEA — render it with `encode(federation_id,'hex')` and
    filter with `decode('<hex>','hex')`.
  * Amounts are millisatoshis unless a column says `_fiat` (stable-currency base
    unit) — 100_000_000_000 msat = 1 BTC.
  * 102.5-sat (102500 msat) transactions are automated probes; the daily
    rollups already exclude them and their contract legs.

## Schema

Grain: `<schema>.<relation>` with each column's type and comment. `[view]` /
`[matview]` mark non-table relations.
"#;

/// Introspects `public` + every `fmo_*` module schema into a compact,
/// comment-annotated text block. Reflects the live database, so it stays
/// correct as migrations add tables/columns.
async fn render_schema(state: &AppState) -> crate::error::Result<String> {
    let conn = state.observer.pool().get().await?;
    let rows = conn
        .query(
            "SELECT n.nspname                                  AS schema,
                    c.relname                                  AS relation,
                    c.relkind                                  AS relkind,
                    obj_description(c.oid)                     AS rel_comment,
                    a.attname                                  AS column,
                    format_type(a.atttypid, a.atttypmod)       AS type,
                    col_description(c.oid, a.attnum)           AS col_comment
             FROM pg_class c
                      JOIN pg_namespace n ON n.oid = c.relnamespace
                      JOIN pg_attribute a ON a.attrelid = c.oid
                          AND a.attnum > 0 AND NOT a.attisdropped
             WHERE (n.nspname = 'public' OR n.nspname LIKE 'fmo\\_%')
               AND c.relkind IN ('r', 'v', 'm', 'p')
             ORDER BY n.nspname, c.relname, a.attnum",
            &[],
        )
        .await?;

    let mut out = String::new();
    let mut cur_table: Option<(String, String)> = None;
    for row in &rows {
        let schema: String = row.get("schema");
        let relation: String = row.get("relation");
        let relkind: i8 = row.get("relkind");
        let rel_comment: Option<String> = row.get("rel_comment");
        let column: String = row.get("column");
        let col_type: String = row.get("type");
        let col_comment: Option<String> = row.get("col_comment");

        let key = (schema.clone(), relation.clone());
        if cur_table.as_ref() != Some(&key) {
            let kind = match relkind as u8 as char {
                'v' => " [view]",
                'm' => " [matview]",
                _ => "",
            };
            out.push_str(&format!("\n### {schema}.{relation}{kind}\n"));
            if let Some(c) = rel_comment.filter(|c| !c.is_empty()) {
                out.push_str(&format!("{}\n", first_line(&c)));
            }
            cur_table = Some(key);
        }
        match col_comment.filter(|c| !c.is_empty()) {
            Some(c) => out.push_str(&format!("  - {column} {col_type} — {}\n", first_line(&c))),
            None => out.push_str(&format!("  - {column} {col_type}\n")),
        }
    }
    Ok(out)
}

/// Comments can be multi-line; keep the schema dump one line per column.
fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}
