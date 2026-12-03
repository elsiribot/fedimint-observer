// Pure helpers behind the aggregated activity page: which federations a filter
// selects, and how an aggregate response (bucket -> kind -> cell) becomes
// per-module stacked bar series. Unit-tested independently of the chart.

import type { FederationSummary } from '../types/api';
import type { ActivityByDay, LayerSeries } from './activityLayers';

export type ActivityGrain = 'fedimint' | 'user';
export type ActivityMetric = 'count' | 'volume';
export type ActivityBucket = 'day' | 'week' | 'month' | 'hour_of_day' | 'day_of_week';

// Body of POST /federations/activity/aggregate.
export interface ActivityAggregateRequest {
  bucket: ActivityBucket;
  // Omitted = every observed federation.
  federations?: string[];
  // IANA zone the buckets are computed in; omitted = UTC.
  timezone?: string;
  // Inclusive local days ("YYYY-MM-DD"); omitted = unbounded.
  from?: string;
  to?: string;
}

// Both grains over the same buckets. Bucket keys: the bucket's first day
// ("YYYY-MM-DD", weeks start on Monday) for day/week/month, "0".."23" for
// hour_of_day, "1" (Monday) .. "7" (Sunday) for day_of_week.
export interface ActivityAggregate {
  user: ActivityByDay;
  fedimint: ActivityByDay;
}

export interface ModuleLayer {
  key: string;
  label: string;
  color: string;
}

// One stack layer per fedimint module, ordered bottom -> top. Hue encodes what
// the module does, shade its generation (dark = v1, light = v2).
export const MODULE_LAYERS: ModuleLayer[] = [
  { key: 'wallet', label: 'Wallet', color: '#d97706' },
  { key: 'walletv2', label: 'Wallet v2', color: '#fcd34d' },
  { key: 'mint', label: 'Mint', color: '#2563eb' },
  { key: 'mintv2', label: 'Mint v2', color: '#93c5fd' },
  { key: 'ln', label: 'Lightning', color: '#7c3aed' },
  { key: 'lnv2', label: 'Lightning v2', color: '#c4b5fd' },
  { key: 'stability_pool', label: 'Stability pool', color: '#ec4899' },
  { key: 'other', label: 'Other', color: '#6b7280' },
];

// Transaction kinds as emitted by both hourly rollups (the fedimint grain
// names lightning txs `ln`/`lnv2`, the user grain splits send/receive).
const KIND_TO_MODULE: Record<string, string> = {
  peg_in: 'wallet',
  peg_out: 'wallet',
  peg_in_v2: 'walletv2',
  peg_out_v2: 'walletv2',
  ecash_transfer: 'mint',
  ecash_transfer_v2: 'mintv2',
  ln: 'ln',
  ln_send: 'ln',
  ln_receive: 'ln',
  lnv2: 'lnv2',
  lnv2_send: 'lnv2',
  lnv2_receive: 'lnv2',
  stability_pool: 'stability_pool',
};

// Unknown kinds land in 'other' so a new backend kind never silently drops out
// of the totals.
export function kindToModule(kind: string): string {
  return KIND_TO_MODULE[kind] ?? 'other';
}

export function isProfileBucket(bucket: ActivityBucket): boolean {
  return bucket === 'hour_of_day' || bucket === 'day_of_week';
}

export interface FederationFilter {
  // Inclusive guardian-count bounds; null = unbounded.
  minGuardians: number | null;
  maxGuardians: number | null;
  // Explicitly picked federation ids; null = no explicit pick (all).
  picked: ReadonlySet<string> | null;
}

export const NO_FILTER: FederationFilter = { minGuardians: null, maxGuardians: null, picked: null };

export function inGuardianRange(
  federation: Pick<FederationSummary, 'guardians'>,
  filter: Pick<FederationFilter, 'minGuardians' | 'maxGuardians'>
): boolean {
  return (
    (filter.minGuardians === null || federation.guardians >= filter.minGuardians) &&
    (filter.maxGuardians === null || federation.guardians <= filter.maxGuardians)
  );
}

// Federations selected by the filter: inside the guardian range AND, when
// there is an explicit pick, part of it.
export function selectFederations<T extends Pick<FederationSummary, 'id' | 'guardians'>>(
  federations: T[],
  filter: FederationFilter
): T[] {
  return federations.filter(
    (f) => inGuardianRange(f, filter) && (filter.picked === null || filter.picked.has(f.id))
  );
}

const MSAT_PER_BTC = 100_000_000_000;
const DAY_MS = 24 * 60 * 60 * 1000;
const WEEKDAYS = ['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun'];

// "YYYY-MM-DD" <-> UTC midnight. Bucket keys are calendar days in whatever zone
// the server bucketed in; treating them as UTC keeps the arithmetic and the
// labels independent of the browser's own zone.
function parseDay(iso: string): number {
  return Date.parse(`${iso}T00:00:00Z`);
}

function toIsoDay(ms: number): string {
  return new Date(ms).toISOString().slice(0, 10);
}

function nextBucketKey(key: string, bucket: 'day' | 'week' | 'month'): string {
  if (bucket === 'month') {
    const d = new Date(parseDay(key));
    return toIsoDay(Date.UTC(d.getUTCFullYear(), d.getUTCMonth() + 1, 1));
  }
  return toIsoDay(parseDay(key) + (bucket === 'week' ? 7 : 1) * DAY_MS);
}

// The x-axis: every bucket of a profile, or every bucket between the first and
// last one with data for a time series (gaps become empty bars rather than
// being squeezed out, so distances on the axis stay proportional to time).
export function bucketKeys(present: string[], bucket: ActivityBucket): string[] {
  if (bucket === 'hour_of_day') return Array.from({ length: 24 }, (_, h) => String(h));
  if (bucket === 'day_of_week') return Array.from({ length: 7 }, (_, d) => String(d + 1));
  if (present.length === 0) return [];
  const sorted = [...present].sort();
  const last = sorted[sorted.length - 1];
  const keys: string[] = [];
  for (let key = sorted[0]; key <= last; key = nextBucketKey(key, bucket)) keys.push(key);
  return keys;
}

export function bucketLabel(key: string, bucket: ActivityBucket): string {
  switch (bucket) {
    case 'hour_of_day':
      return `${key.padStart(2, '0')}:00`;
    case 'day_of_week':
      return WEEKDAYS[Number(key) - 1] ?? key;
    case 'month':
      return new Date(parseDay(key)).toLocaleDateString('en-US', {
        month: 'short',
        year: 'numeric',
        timeZone: 'UTC',
      });
    default:
      return new Date(parseDay(key)).toLocaleDateString('en-US', {
        month: 'short',
        day: 'numeric',
        year: 'numeric',
        timeZone: 'UTC',
      });
  }
}

export interface ModuleSeries {
  // Bucket keys and their display labels, one per bar, in axis order.
  keys: string[];
  labels: string[];
  // One entry per module with any activity, in MODULE_LAYERS order.
  series: LayerSeries[];
  // Sum over all bars and modules.
  total: number;
}

// Stacks one grain of an aggregate response by module. 'volume' is in BTC,
// 'count' in transactions.
export function buildModuleSeries(
  byBucket: ActivityByDay,
  bucket: ActivityBucket,
  metric: ActivityMetric
): ModuleSeries {
  const keys = bucketKeys(Object.keys(byBucket), bucket);
  const index = new Map(keys.map((key, i) => [key, i]));
  const perModule: Record<string, number[]> = {};
  for (const layer of MODULE_LAYERS) perModule[layer.key] = new Array(keys.length).fill(0);

  let total = 0;
  for (const [key, cells] of Object.entries(byBucket)) {
    const i = index.get(key);
    if (i === undefined) continue;
    for (const [kind, cell] of Object.entries(cells)) {
      const value =
        metric === 'volume' ? cell.amount_transferred / MSAT_PER_BTC : cell.num_transactions;
      perModule[kindToModule(kind)][i] += value;
      total += value;
    }
  }

  const series = MODULE_LAYERS.filter((layer) => perModule[layer.key].some((v) => v > 0)).map(
    (layer) => ({ ...layer, data: perModule[layer.key] })
  );
  return { keys, labels: keys.map((key) => bucketLabel(key, bucket)), series, total };
}

// "YYYY-MM-DD" of the day `days` days before `now`, as seen in `timezone`
// (the 'en-CA' locale formats dates as ISO).
export function daysAgo(days: number, timezone: string, now: Date = new Date()): string {
  return new Date(now.getTime() - days * DAY_MS).toLocaleDateString('en-CA', {
    timeZone: timezone,
  });
}
