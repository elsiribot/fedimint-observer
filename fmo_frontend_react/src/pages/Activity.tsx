import { lazy, Suspense, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { api } from '../services/api';
import type { FederationSummary } from '../types/api';
import {
  buildModuleSeries,
  daysAgo,
  inGuardianRange,
  isProfileBucket,
  selectFederations,
  type ActivityAggregate,
  type ActivityBucket,
  type ActivityGrain,
  type ActivityMetric,
} from '../utils/activityStats';

// echarts is heavy; keep it out of the initial bundle like the other charts.
const ActivityBarChart = lazy(() =>
  import('../components/ActivityBarChart').then((m) => ({ default: m.ActivityBarChart }))
);

const GRAINS: { value: ActivityGrain; label: string }[] = [
  { value: 'fedimint', label: 'Federation txs' },
  { value: 'user', label: 'User txs' },
];
const METRICS: { value: ActivityMetric; label: string }[] = [
  { value: 'count', label: 'Count' },
  { value: 'volume', label: 'Volume' },
];
const BUCKETS: { value: ActivityBucket; label: string }[] = [
  { value: 'day', label: 'Day' },
  { value: 'week', label: 'Week' },
  { value: 'month', label: 'Month' },
  { value: 'hour_of_day', label: 'Hour of day' },
  { value: 'day_of_week', label: 'Day of week' },
];
// Period length in days; null = all time.
const PERIODS: { value: string; label: string; days: number | null }[] = [
  { value: 'all', label: 'All time', days: null },
  { value: '365', label: 'Last 12 months', days: 365 },
  { value: '90', label: 'Last 90 days', days: 90 },
  { value: '30', label: 'Last 30 days', days: 30 },
];

// Every IANA zone the browser knows, UTC first (the list itself leaves it out).
const TIME_ZONES: string[] = [
  'UTC',
  ...(typeof Intl.supportedValuesOf === 'function' ? Intl.supportedValuesOf('timeZone') : []).filter(
    (zone) => zone !== 'UTC'
  ),
];

// Aggregated activity across a freely chosen set of federations: a stacked
// bar chart split by module, switchable between federation and user
// transactions, count and volume, and calendar or time-of-day/weekday buckets.
export function Activity() {
  const [federations, setFederations] = useState<FederationSummary[] | null>(null);
  const [grain, setGrain] = useState<ActivityGrain>('fedimint');
  const [metric, setMetric] = useState<ActivityMetric>('count');
  const [bucket, setBucket] = useState<ActivityBucket>('week');
  const [period, setPeriod] = useState('all');
  const [timezone, setTimezone] = useState('UTC');

  const [minGuardians, setMinGuardians] = useState<number | null>(null);
  const [maxGuardians, setMaxGuardians] = useState<number | null>(null);
  const [picked, setPicked] = useState<ReadonlySet<string> | null>(null);
  const [search, setSearch] = useState('');

  // The latest response, tagged with the bucket type it was requested for:
  // while a request for another bucket type is in flight, the old response
  // must not be drawn on the new axis.
  const [data, setData] = useState<{ bucket: ActivityBucket; aggregate: ActivityAggregate } | null>(
    null
  );
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    api
      .getFederations()
      .then((list) => {
        if (!cancelled) {
          setFederations(
            [...list].sort((a, b) => (a.name || '￿').localeCompare(b.name || '￿'))
          );
        }
      })
      .catch((err) => {
        if (!cancelled) setError(err instanceof Error ? err.message : 'Failed to load federations');
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const inRange = useMemo(
    () => (federations ?? []).filter((f) => inGuardianRange(f, { minGuardians, maxGuardians })),
    [federations, minGuardians, maxGuardians]
  );
  const selected = useMemo(
    () => selectFederations(federations ?? [], { minGuardians, maxGuardians, picked }),
    [federations, minGuardians, maxGuardians, picked]
  );
  // Stable identity of the selection for the fetch effect; null = whole fleet,
  // which the endpoint takes as "no filter" instead of a list of every id.
  const selectionKey =
    federations === null
      ? undefined
      : selected.length === federations.length
        ? null
        : selected.map((f) => f.id).join(',');

  useEffect(() => {
    if (selectionKey === undefined) return;
    if (selectionKey === '') {
      setData({ bucket, aggregate: { user: {}, fedimint: {} } });
      setLoading(false);
      return;
    }
    let cancelled = false;
    setLoading(true);
    // Debounced: ticking through the federation list or typing a guardian
    // bound would otherwise fire one request per click/keystroke.
    const timer = setTimeout(() => {
      const days = PERIODS.find((p) => p.value === period)?.days ?? null;
      api
        .getActivityAggregate({
          bucket,
          federations: selectionKey === null ? undefined : selectionKey.split(','),
          timezone,
          from: days === null ? undefined : daysAgo(days, timezone),
        })
        .then((result) => {
          if (cancelled) return;
          setData({ bucket, aggregate: result });
          setError(null);
        })
        .catch((err) => {
          if (!cancelled) setError(err instanceof Error ? err.message : 'Failed to load activity');
        })
        .finally(() => {
          if (!cancelled) setLoading(false);
        });
    }, 250);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [selectionKey, bucket, period, timezone]);

  const stacked = useMemo(
    () =>
      data && data.bucket === bucket
        ? buildModuleSeries(data.aggregate[grain], bucket, metric)
        : null,
    [data, grain, bucket, metric]
  );
  const chartSeries = useMemo(
    () => (stacked?.series ?? []).map((s) => ({ name: s.label, color: s.color, data: s.data })),
    [stacked]
  );

  const selectedIds = useMemo(() => new Set(selected.map((f) => f.id)), [selected]);
  const needle = search.trim().toLowerCase();
  const listed = inRange.filter(
    (f) => !needle || (f.name || '').toLowerCase().includes(needle) || f.id.startsWith(needle)
  );

  const toggle = (id: string) => {
    const next = new Set(selectedIds);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    setPicked(next);
  };

  // One preset per tag that occurs in the fleet (e.g. "manifold").
  const tags = useMemo(
    () => [...new Set((federations ?? []).flatMap((f) => f.tags))].sort(),
    [federations]
  );
  // A preset replaces the whole selection, guardian bounds included, so what
  // it selects does not depend on the filter state it was clicked in.
  const applyPreset = (ids: ReadonlySet<string> | null) => {
    setMinGuardians(null);
    setMaxGuardians(null);
    setPicked(ids);
  };

  const guardianCounts = useMemo(
    () => [...new Set((federations ?? []).map((f) => f.guardians))].sort((a, b) => a - b),
    [federations]
  );

  return (
    <div className="py-4 sm:py-8 px-4 sm:px-0">
      <h1 className="text-2xl sm:text-3xl font-bold text-gray-900 dark:text-white mb-2">
        Activity
      </h1>
      <p className="mb-6 text-sm text-gray-500 dark:text-gray-400">
        Transactions summed over the selected federations and split by module. Federation txs are
        raw fedimint transactions (volume = their summed inputs); user txs fold the transactions
        of one payment into one (volume = the amount paid). 102.5-sat probe payments are excluded.
      </p>

      <div className={`${CARD} mb-6`}>
        <div className="mb-4 flex flex-wrap items-end gap-x-6 gap-y-3">
          <Segmented label="Transactions" options={GRAINS} value={grain} onChange={setGrain} />
          <Segmented label="Measure" options={METRICS} value={metric} onChange={setMetric} />
          <Segmented label="Group by" options={BUCKETS} value={bucket} onChange={setBucket} />
          <label className="flex flex-col gap-1">
            <span className={LABEL}>Period</span>
            <select
              value={period}
              onChange={(e) => setPeriod(e.target.value)}
              className={`${INPUT} cursor-pointer`}
            >
              {PERIODS.map((p) => (
                <option key={p.value} value={p.value}>
                  {p.label}
                </option>
              ))}
            </select>
          </label>
          <TimeZoneSelect value={timezone} onChange={setTimezone} />
        </div>

        <div className="mb-2 flex items-baseline justify-between gap-4">
          <div className="text-xs sm:text-sm text-gray-500 dark:text-gray-400">
            {federations === null
              ? 'Loading federations…'
              : `${selected.length} of ${federations.length} federations`}
            {isProfileBucket(bucket) && ' · whole period folded onto one '}
            {bucket === 'hour_of_day' && 'day'}
            {bucket === 'day_of_week' && 'week'}
          </div>
          {stacked && (
            <div className="text-right">
              <span className="text-xl font-bold text-gray-900 dark:text-white tabular-nums">
                {metric === 'volume'
                  ? `${stacked.total.toFixed(4)} BTC`
                  : Math.round(stacked.total).toLocaleString('en-US')}
              </span>
              <span className="ml-2 text-[10px] uppercase tracking-wide text-gray-400">
                {metric === 'volume' ? 'volume' : 'transactions'} in period
              </span>
            </div>
          )}
        </div>

        {error && <div className="py-6 text-center text-sm text-red-500">Error: {error}</div>}
        <div
          className={`h-[420px] transition-opacity ${loading ? 'opacity-50' : ''}`}
          aria-busy={loading}
        >
          {stacked && stacked.series.length > 0 ? (
            <Suspense fallback={<Placeholder>Loading chart…</Placeholder>}>
              <ActivityBarChart
                labels={stacked.labels}
                series={chartSeries}
                metric={metric}
                zoomable={!isProfileBucket(bucket)}
              />
            </Suspense>
          ) : (
            <Placeholder>
              {stacked
                ? selected.length === 0
                  ? 'No federation selected'
                  : 'No activity for this selection'
                : error
                  ? ''
                  : 'Loading activity…'}
            </Placeholder>
          )}
        </div>
      </div>

      <div className={CARD}>
        <div className="mb-4 flex flex-wrap items-end gap-x-6 gap-y-3">
          <h2 className="mr-auto self-center text-base sm:text-lg font-semibold text-gray-900 dark:text-white">
            Federations
          </h2>
          <GuardianBound
            label="Min guardians"
            value={minGuardians}
            onChange={setMinGuardians}
            counts={guardianCounts}
          />
          <GuardianBound
            label="Max guardians"
            value={maxGuardians}
            onChange={setMaxGuardians}
            counts={guardianCounts}
          />
          <label className="flex flex-col gap-1">
            <span className={LABEL}>Search</span>
            <input
              type="search"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder="Name or id"
              className={`${INPUT} w-40`}
            />
          </label>
          <div className="flex flex-col gap-1">
            <span className={LABEL}>Select</span>
            <div className="flex gap-2">
              <button type="button" className={BUTTON} onClick={() => applyPreset(null)}>
                All
              </button>
              {tags.map((tag) => (
                <button
                  key={tag}
                  type="button"
                  className={`${BUTTON} capitalize`}
                  onClick={() =>
                    applyPreset(
                      new Set((federations ?? []).filter((f) => f.tags.includes(tag)).map((f) => f.id))
                    )
                  }
                >
                  {tag}
                </button>
              ))}
              <button type="button" className={BUTTON} onClick={() => applyPreset(new Set())}>
                None
              </button>
            </div>
          </div>
        </div>

        {listed.length === 0 ? (
          <div className="py-4 text-sm text-gray-500 dark:text-gray-400">
            {federations === null ? 'Loading federations…' : 'No federation matches'}
          </div>
        ) : (
          <ul className="grid max-h-80 grid-cols-1 gap-x-4 overflow-y-auto sm:grid-cols-2 lg:grid-cols-3">
            {listed.map((f) => (
              <li key={f.id}>
                <label className="flex cursor-pointer items-center gap-2 rounded px-1 py-1 text-sm hover:bg-gray-100 dark:hover:bg-gray-700/50">
                  <input
                    type="checkbox"
                    checked={selectedIds.has(f.id)}
                    onChange={() => toggle(f.id)}
                    className="h-4 w-4 shrink-0 cursor-pointer rounded border-gray-400 bg-white text-blue-600 focus:ring-blue-500 dark:border-gray-500 dark:bg-gray-700 dark:checked:border-blue-600 dark:checked:bg-blue-600"
                  />
                  <span className="truncate text-gray-900 dark:text-white">
                    {f.name || `${f.id.slice(0, 12)}…`}
                  </span>
                  <span
                    className="ml-auto shrink-0 text-xs tabular-nums text-gray-500 dark:text-gray-400"
                    title={`${f.guardians} guardians`}
                  >
                    {f.guardians}
                  </span>
                </label>
              </li>
            ))}
          </ul>
        )}
      </div>
    </div>
  );
}

const CARD =
  'bg-white dark:bg-gray-800 rounded-lg shadow-md border border-gray-200 dark:border-gray-700 p-4 sm:p-6';
const LABEL = 'text-[10px] uppercase tracking-wide text-gray-500 dark:text-gray-400';
const INPUT =
  'px-3 py-1.5 border border-gray-300 dark:border-gray-600 rounded-lg bg-gray-100 dark:bg-gray-700 text-gray-900 dark:text-white text-xs sm:text-sm';
const BUTTON = `${INPUT} cursor-pointer hover:bg-gray-200 dark:hover:bg-gray-600`;

function Placeholder({ children }: { children: ReactNode }) {
  return (
    <div className="flex h-full items-center justify-center text-sm text-gray-500 dark:text-gray-400">
      {children}
    </div>
  );
}

// Single-choice button group. Generic over the option value so each use keeps
// its own union type.
function Segmented<T extends string>({
  label,
  options,
  value,
  onChange,
}: {
  label: string;
  options: { value: T; label: string }[];
  value: T;
  onChange: (value: T) => void;
}) {
  return (
    <div className="flex flex-col gap-1">
      <span className={LABEL}>{label}</span>
      <div
        role="group"
        aria-label={label}
        className="inline-flex overflow-hidden rounded-lg border border-gray-300 dark:border-gray-600"
      >
        {options.map((option) => (
          <button
            key={option.value}
            type="button"
            aria-pressed={option.value === value}
            onClick={() => onChange(option.value)}
            className={`px-3 py-1.5 text-xs sm:text-sm ${
              option.value === value
                ? 'bg-blue-600 text-white'
                : 'bg-gray-100 text-gray-900 hover:bg-gray-200 dark:bg-gray-700 dark:text-white dark:hover:bg-gray-600'
            }`}
          >
            {option.label}
          </button>
        ))}
      </div>
    </div>
  );
}

// Guardian-count bound. A select over the counts that actually occur in the
// fleet rather than a free number field: every other value selects the same
// federations as one of these.
function GuardianBound({
  label,
  value,
  onChange,
  counts,
}: {
  label: string;
  value: number | null;
  onChange: (value: number | null) => void;
  counts: number[];
}) {
  return (
    <label className="flex flex-col gap-1">
      <span className={LABEL}>{label}</span>
      <select
        value={value ?? ''}
        onChange={(e) => onChange(e.target.value === '' ? null : Number(e.target.value))}
        className={`${INPUT} cursor-pointer`}
      >
        <option value="">Any</option>
        {counts.map((count) => (
          <option key={count} value={count}>
            {count}
          </option>
        ))}
      </select>
    </label>
  );
}

// Searchable single-select over every IANA time zone. A plain <select> of
// ~400 zones is unusable and a <datalist> hides the options until the field is
// cleared, hence the small popover: a filter field over a scrolling list.
function TimeZoneSelect({ value, onChange }: { value: string; onChange: (zone: string) => void }) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const root = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const close = (event: MouseEvent) => {
      if (!root.current?.contains(event.target as Node)) setOpen(false);
    };
    document.addEventListener('mousedown', close);
    return () => document.removeEventListener('mousedown', close);
  }, [open]);

  // "new york" should find "America/New_York".
  const needle = query.trim().toLowerCase().replace(/\s+/g, '_');
  const matches = TIME_ZONES.filter((zone) => zone.toLowerCase().includes(needle));
  const pick = (zone: string) => {
    onChange(zone);
    setOpen(false);
    setQuery('');
  };

  return (
    <div ref={root} className="relative flex flex-col gap-1">
      <span className={LABEL}>Time zone</span>
      <button
        type="button"
        aria-haspopup="listbox"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
        className={`${INPUT} flex min-w-[11rem] cursor-pointer items-center justify-between gap-2`}
      >
        <span>{value.replace(/_/g, ' ')}</span>
        <span aria-hidden="true" className="text-gray-500 dark:text-gray-400">
          ▾
        </span>
      </button>
      {open && (
        <div className="absolute left-0 top-full z-20 mt-1 w-64 rounded-lg border border-gray-300 bg-white p-2 shadow-lg dark:border-gray-600 dark:bg-gray-800">
          <input
            type="search"
            autoFocus
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter' && matches.length > 0) pick(matches[0]);
              if (e.key === 'Escape') setOpen(false);
            }}
            placeholder="Search time zones"
            aria-label="Search time zones"
            className={`${INPUT} mb-2 w-full`}
          />
          <ul role="listbox" aria-label="Time zone" className="max-h-60 overflow-y-auto">
            {matches.length === 0 && (
              <li className="px-2 py-1 text-sm text-gray-500 dark:text-gray-400">No match</li>
            )}
            {matches.map((zone) => (
              <li key={zone} role="option" aria-selected={zone === value}>
                <button
                  type="button"
                  onClick={() => pick(zone)}
                  className={`w-full rounded px-2 py-1 text-left text-sm ${
                    zone === value
                      ? 'bg-blue-600 text-white'
                      : 'text-gray-900 hover:bg-gray-100 dark:text-white dark:hover:bg-gray-700'
                  }`}
                >
                  {zone.replace(/_/g, ' ')}
                </button>
              </li>
            ))}
          </ul>
        </div>
      )}
    </div>
  );
}
