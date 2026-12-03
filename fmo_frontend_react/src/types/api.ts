export interface FedimintTotals {
  federations: number;
  tx_volume: number;
  tx_count: number;
}

export interface FederationSummary {
  id: string;
  name: string | null;
  last_7d_activity: FederationActivity[];
  deposits: number;
  invite: string;
  nostr_votes: FederationRating;
  health: FederationHealth;
  // All-time transaction volume in millisatoshis (Amount serializes as a raw
  // number), from the `federation_tx_daily` matview. 0 when no rows yet.
  total_volume: number;
  // All-time fedimint-transaction count. 0 when no rows yet.
  total_tx_count: number;
  // Threshold-aware operable uptime over the last 30 days (0-100), or null when
  // there are no health samples yet. Mirrors the badge on the detail page.
  uptime_pct: number | null;
  // Number of guardians in the federation's consensus config.
  guardians: number;
  // Labels grouping federations of a common origin, e.g. "manifold".
  tags: string[];
}

export interface FederationRating {
  count: number;
  avg: number | null;
}

export interface FederationActivity {
  num_transactions: number;
  amount_transferred: number;
}

export interface FederationUtxo {
  address: string;
  out_point: string;
  amount: number;
}

// One ecash-note denomination's counts for a federation, from the mint module's
// `/denominations` endpoint. Each mint output mints one note and each mint input
// spends one, so these are note counts (not amounts).
export interface MintDenomination {
  // Note denomination in millisatoshis (a power of two).
  denomination_msat: number;
  // Total notes of this denomination ever minted.
  issued: number;
  // Notes of this denomination currently unspent (issued - spent, >= 0).
  in_circulation: number;
}

// Scatter-plot data for ecash-spend anonymity over time (Ecash tab): a random
// sample of per-transaction points plus rolling-7d percentile lines.
export interface EcashAnonScatter {
  points: EcashAnonPoint[];
  percentiles: EcashAnonPercentile[];
}

export interface EcashAnonPoint {
  // Unix epoch seconds.
  t: number;
  bits: number;
}

export interface EcashAnonPercentile {
  // Unix epoch seconds (start of day).
  t: number;
  p10: number;
  p50: number;
  p90: number;
}

export interface GuardianHealth {
  avg_uptime: number;
  avg_latency: number;
  latest: GuardianHealthLatest | null;
}

export interface GuardianHealthLatest {
  // null for federations without a v1 wallet module (walletv2-only), which
  // don't report a bitcoin block height.
  block_height: number | null;
  block_outdated: boolean | null;
  session_count: number;
  session_outdated: boolean;
}

export type FederationHealth = 'online' | 'degraded' | 'offline';

/// A half-open time interval [start, end) in unix epoch seconds.
export interface TimeInterval {
  start: number;
  end: number;
}

/// One guardian's lane in the outage timeline: its display name plus the
/// maximal runs during which it was observed offline within the window.
export interface GuardianLane {
  guardian_id: number;
  name: string;
  offline_intervals: TimeInterval[];
  /// Runs where the guardian was online but lagging (its consensus
  /// session_count trailed its peers), so it was not effectively
  /// participating. Disjoint from `offline_intervals`.
  lagging_intervals: TimeInterval[];
}

/// Guardian outage timeline for a federation over a time window. One lane per
/// guardian plus the windows where the federation was inoperable (fewer than
/// `threshold` guardians online, so consensus could not be reached). All times
/// are unix epoch seconds.
export interface GuardianTimeline {
  window_start: number;
  window_end: number;
  num_guardians: number;
  threshold: number;
  guardians: GuardianLane[];
  inoperable_intervals: TimeInterval[];
}

/// Threshold-aware federation uptime: fraction of health polls at which at
/// least `threshold` guardians were participating (operable), over a window.
export interface FederationUptime {
  window_start: number;
  window_end: number;
  num_guardians: number;
  threshold: number;
  total_polls: number;
  operable_polls: number;
  uptime_pct: number | null;
}

/// A guardian identified by peer id + display name (labels latency series).
export interface GuardianRef {
  guardian_id: number;
  name: string;
}

/// One time bucket of the guardian latency series.
export interface LatencyBucket {
  /// Bucket start, unix epoch seconds.
  time: number;
  /// Avg latency (ms) per guardian, aligned to `GuardianLatencySeries.guardians`;
  /// null where the guardian had no successful response in the bucket.
  latencies: (number | null)[];
  /// Effective consensus latency: avg over the bucket's polls of the slowest
  /// latency among the `threshold` fastest responders. null when no poll had
  /// `threshold` responders.
  quorum_ms: number | null;
}

/// Guardian API-latency series: one line per guardian plus the quorum line.
export interface GuardianLatencySeries {
  window_start: number;
  window_end: number;
  num_guardians: number;
  threshold: number;
  bucket_seconds: number;
  guardians: GuardianRef[];
  buckets: LatencyBucket[];
}

export interface NavItem {
  name: string;
  href: string;
  active: boolean;
}

/// Real Lightning activity metrics for a gateway over a time window,
/// computed from the modular contract tables. Counts are event counts;
/// `total_volume_msat` is the funded outgoing volume in millisatoshis.
export interface GatewayActivityMetrics {
  fund_count: number;
  settle_count: number;
  cancel_count: number;
  total_volume_msat: number;
}

/// Uptime metrics for a gateway over a time window, computed from periodic
/// poll snapshots. `uptime_pct` is 0-100.
export interface GatewayUptimeMetrics {
  sample_count: number;
  seen_samples: number;
  online_minutes: number;
  offline_minutes: number;
  uptime_pct: number;
}

/// A Lightning gateway registered with a federation, plus optional activity
/// and uptime metrics over the requested window. Optional fields mirror the
/// backend's `skip_serializing_if = Option::is_none`: absent keys deserialize
/// to `undefined`.
export interface GatewayInfo {
  /** Gateway's public key (hex-encoded). */
  gateway_id: string;
  /** LN node public key (hex-encoded). */
  node_pub_key: string;
  lightning_alias: string;
  /** URL of the gateway's public API. */
  api_endpoint: string;
  /** Whether the federation has vetted this gateway. */
  vetted: boolean;
  /** Full raw announcement, useful for forwards-compatible client usage. */
  raw?: unknown;
  /** First time this gateway was seen by the observer (RFC3339 timestamp). */
  first_seen?: string;
  /** Most recent time this gateway was seen by the observer (RFC3339). */
  last_seen?: string;
  /** Real LN activity metrics over the last 7 days. */
  activity_7d?: GatewayActivityMetrics;
  /** Real LN activity metrics over the requested API window. */
  activity_window?: GatewayActivityMetrics;
  /** Uptime metrics over the requested window. */
  uptime_window?: GatewayUptimeMetrics;
  /** The window label used for `activity_window`/`uptime_window`, e.g. "7d". */
  metrics_window?: string;
}

/// One row of the session list: precomputed counts plus the estimated
/// wall-clock time.
export interface SessionSummary {
  session_index: number;
  /** Point-estimate wall-clock time (epoch seconds); prefer the interval
   * fields below. */
  estimated_time: number | null;
  /** Lower bound of the estimated-time interval (epoch seconds). */
  time_lower: number | null;
  /** Upper bound (epoch seconds), null when unbounded. */
  time_upper: number | null;
  /** "voted" | "interpolated" | null (sessions never carry "observed"). */
  time_source: string | null;
  tx_count: number;
  items_by_kind: Record<string, unknown>;
  /** Peer ids of guardians that contributed >=1 consensus item, ascending. */
  guardians: number[];
}

/// One item (a transaction or a consensus item) within a session's ordered
/// item list, or within the federation-wide consensus stream.
export interface SessionItem {
  session_index: number;
  item_index: number;
  /** "transaction" | "ci" */
  item_type: 'transaction' | 'ci';
  kind: string | null;
  peer_id: number | null;
  txid: string | null;
  /** Upper-bound ecash anonymity-set estimate (log2 of the weakest-link
   * in-circulation pool), null for non-ecash items or when not applicable. */
  ecash_anon_bits: number | null;
  /** Issuance-side anonymity estimate (log2 of the weakest-link
   * in-circulation pool of freshly-minted notes' denomination). Forward-
   * looking and weaker than `ecash_anon_bits`; null for CI items,
   * non-issuing transactions, or when not applicable. */
  ecash_issuance_bits: number | null;
  user_tx_key: string | null;
  /** The gold-layer user transaction's `kind` (e.g. "peg_in", "ln_send"),
   * or null for CI items and transactions not (yet) folded into a user
   * transaction. */
  user_tx_kind: string | null;
  /** "in" | "out" | "internal", null alongside `user_tx_kind`. */
  direction: string | null;
  details: Record<string, unknown> | null;
  /** Best point-estimate wall-clock time (unix epoch seconds): exact observed
   * time if seen live, else the midpoint of the vote-based interval (or its
   * lower bound if unbounded). Null if no time info. Prefer the interval
   * fields below. */
  estimated_time: number | null;
  /** Lower bound of the estimated-time interval (epoch seconds); equals
   * `time_upper` for an exactly-known time. */
  time_lower: number | null;
  /** Upper bound of the estimated-time interval (epoch seconds), null when
   * unbounded (session more recent than the last known vote). */
  time_upper: number | null;
  /** How the time was derived: "observed" (exact, seen live), "voted"
   * (direct vote, zero-width), or "interpolated" (forward-filled, has a
   * spread); null when no time info. */
  time_source: string | null;
  /** The tx's role in its gold user transaction: offer/fund/claim/cancel/
   * refund/self; null for CIs and unclassified txs. */
  role: string | null;
}

/// A keyset-paginated page of the federation-wide consensus item stream.
/// `next` is the `(session_index, item_index)` of the last item returned, to
/// be passed back as `before_session`/`before_item` for the next page, or
/// `null` when this was the last page.
export interface ConsensusPage {
  items: SessionItem[];
  next: [number, number] | null;
}

/// One input or output of a structured transaction detail.
export interface TxItemPart {
  index: number;
  kind: string;
  amount_msat: number | null;
  details: Record<string, unknown> | null;
}

/// Structured detail of one fedimint transaction: its inputs/outputs plus,
/// if this tx is part of a deduplicated gold-layer user transaction, that
/// user transaction's key.
/** One spent ecash denomination and the anonymity crowd it had at spend time.
 * The tx's `ecash_anon_bits` is the min `bits` across these; smallest-pool
 * rows are what dragged the anonymity set down. Ordered weakest first. */
export interface EcashDenomAnon {
  kind: string;
  denomination_msat: number;
  notes_spent: number;
  /** In-circulation pool of this denomination just before the spend. */
  pool: number | null;
  /** log2(pool); null when pool is. */
  bits: number | null;
}

export interface TxDetail {
  txid: string;
  session_index: number;
  item_index: number;
  inputs: TxItemPart[];
  outputs: TxItemPart[];
  user_tx_key: string | null;
  /** Upper-bound ecash anonymity-set estimate (log2 of the weakest-link
   * in-circulation pool), null when not applicable. */
  ecash_anon_bits: number | null;
  /** Issuance-side anonymity estimate (log2 of the weakest-link
   * in-circulation pool of freshly-minted notes' denomination). Forward-
   * looking and weaker than `ecash_anon_bits`; null when not applicable. */
  ecash_issuance_bits: number | null;
  /** Per-denomination breakdown behind `ecash_anon_bits`, weakest first.
   * Empty for transactions that spend no ecash. */
  ecash_anon_breakdown: EcashDenomAnon[];
}

/// One fedimint transaction that is a member (leg) of a gold-layer user
/// transaction, with its role in that user transaction's lifecycle.
export interface MemberTx {
  txid: string;
  /** "offer" | "fund" | "claim" | "cancel" | "refund" | "self" */
  role: string;
  session_index: number;
}

/// A deduplicated gold-layer user transaction: grain is `contract_id` for LN
/// kinds, `txid` otherwise. `member_txs` lists every underlying fedimint
/// transaction and its role.
export interface UserTransaction {
  kind: string;
  /** "in" | "out" | "internal" */
  direction: 'in' | 'out' | 'internal';
  amount_msat: number | null;
  fedimint_fee_msat: number | null;
  gateway_fee_estimate_msat: number | null;
  num_fedimint_txs: number;
  first_timestamp: number | null;
  last_timestamp: number | null;
  member_txs: MemberTx[];
}

// ---------------------------------------------------------------------------
// Stability pool (multi_sig_stability_pool) gold layer — mirrors the structs in
// fmo_api_types (see fmo_module_stability_pool/schema/v1.sql). All fiat values
// are the federation's stable-currency base unit (cents for USD); timestamps
// are unix seconds.
// ---------------------------------------------------------------------------

export interface SpSummary {
  account_count: number;
  seeker_count: number;
  provider_count: number;
  btc_depositor_count: number;
  multisig_count: number;
  net_msat: number;
  net_fiat: number;
  latest_cycle_index: number | null;
  latest_price_fiat: number | null;
  cycle_count: number;
}

export interface SpAccount {
  account_id: string;
  /** "seeker" | "provider" | "btc_depositor" (derived from the id prefix). */
  acc_type: string;
  is_multisig: boolean;
  /** null when the account's full key set was never observed (deposit-only). */
  threshold: number | null;
  n_keys: number | null;
  msat_deposited: number;
  msat_withdrawn: number;
  msat_net: number;
  fiat_deposited: number;
  fiat_withdrawn: number;
  fiat_net: number;
  transfers_in_fiat: number;
  transfers_out_fiat: number;
  tx_count: number;
  first_seen: number | null;
  last_seen: number | null;
  first_session: number | null;
  last_session: number | null;
}

export interface SpAccountsPage {
  items: SpAccount[];
  total: number;
}

export interface SpAccountTx {
  tx_key: string;
  /** deposit_seek | deposit_provide | deposit_btc | withdraw | transfer_in | transfer_out */
  kind: string;
  /** "in" | "out" | "internal" */
  direction: string;
  amount_msat: number | null;
  fiat_amount: number | null;
  /** true when fiat_amount is the requested unlock target, not a valued amount. */
  fiat_is_target: boolean;
  cycle_index: number | null;
  cycle_price_fiat: number | null;
  session_index: number;
  timestamp: number | null;
  primary_txid: string;
  secondary_txid: string | null;
  /** the other account, for transfers. */
  counterparty: string | null;
}

export interface SpAccountTxPage {
  items: SpAccountTx[];
  /** (session_index, tx_key) of the last row, for the next page; null if last. */
  next: [number, string] | null;
}

export interface SpTransferEdge {
  counterparty: string;
  /** "in" (counterparty → account) | "out" (account → counterparty) */
  direction: string;
  total_fiat: number;
  n: number;
  first_session: number | null;
  last_session: number | null;
}

export interface SpCycle {
  cycle_index: number;
  start_price_fiat: number;
  start_time: number | null;
  num_votes: number;
}

export interface SpSeriesPoint {
  cycle_index: number;
  start_time: number | null;
  price_fiat: number;
  cumulative_msat: number | null;
  cumulative_fiat: number | null;
}

export interface SpTxAccount {
  /** "input" | "output" */
  side: string;
  index: number;
  account_id: string;
  kind: string;
  counterparty: string | null;
}

/// One day of fleet-wide activity (summed across all federations), from the
/// `/federations/activity` endpoint. `date` is ISO `YYYY-MM-DD`.
export interface GlobalActivityPoint {
  date: string;
  tx_count: number;
  volume_msat: number;
}
