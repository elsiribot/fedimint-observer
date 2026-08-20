import { lazy, Suspense, useEffect, useMemo, useState } from 'react';
import { api } from '../services/api';
import type { ActivityByDay } from '../utils/activityLayers';
import { buildStackedSeries, dailyTotals, trailingAverage } from '../utils/activityLayers';

// Same chart component the federation-details page uses (stacked area, dataZoom
// range slider, legend toggles per type).
const TransactionChart = lazy(() =>
  import('./TransactionChart').then((m) => ({ default: m.TransactionChart }))
);

const THIRTY_DAYS_MS = 30 * 24 * 60 * 60 * 1000;

// Fleet-wide daily activity by transaction type, across all federations. Reuses
// the federation-page chart: stacked-by-type, volume/count toggle, and a range
// slider that defaults to the last 30 days but drags out to the full history.
// The 102.5-sat test txns are excluded server-side (federation_tx_kind_daily).
export function GlobalActivityStackedChart() {
  const [data, setData] = useState<ActivityByDay | null>(null);
  const [metric, setMetric] = useState<'volume' | 'count'>('count');
  const [error, setError] = useState(false);
  // null = follow the computed default (last 30d); set once the user drags.
  const [zoom, setZoom] = useState<{ start: number; end: number } | null>(null);

  useEffect(() => {
    let cancelled = false;
    api
      .getGlobalStackedActivity()
      .then((d) => {
        if (!cancelled) setData(d);
      })
      .catch(() => {
        if (!cancelled) setError(true);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const stacked = useMemo(() => buildStackedSeries(data ?? {}, metric), [data, metric]);

  // Default range = last 30 days, expressed as a start percent of the full
  // series (the slider still drags out to 0% = full history).
  const initialZoom = useMemo(() => {
    const ts = stacked.timestamps;
    if (ts.length === 0) return { start: 0, end: 100 };
    const cutoff = ts[ts.length - 1] - THIRTY_DAYS_MS;
    let idx = ts.findIndex((t) => t >= cutoff);
    if (idx === -1) idx = 0;
    return { start: (idx / ts.length) * 100, end: 100 };
  }, [stacked]);

  // Reset to the default range when the underlying data changes (not on a
  // metric toggle, so a user's chosen range survives switching volume/count).
  useEffect(() => {
    setZoom(null);
  }, [stacked.timestamps.length]);
  const activeZoom = zoom ?? initialZoom;

  const total = useMemo(
    () => stacked.series.reduce((sum, layer) => sum + layer.data.reduce((a, b) => a + b, 0), 0),
    [stacked]
  );

  // 30-day trailing average of the daily total (stack height), drawn as an
  // overlay line so the smoothed trend is legible through the noisy daily bars.
  const overlay = useMemo(
    () => ({
      name: '30d avg',
      color: '#f9fafb',
      data: trailingAverage(dailyTotals(stacked), 30),
    }),
    [stacked]
  );

  if (error) return null;
  if (!data) {
    return (
      <div className="py-10 text-center text-sm text-gray-500 dark:text-gray-400">
        Loading activity…
      </div>
    );
  }
  if (stacked.series.length === 0) return null;

  return (
    <div className="bg-white dark:bg-gray-800 rounded-lg shadow-md border border-gray-200 dark:border-gray-700 p-4 sm:p-6">
      <div className="mb-4 flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h2 className="text-base sm:text-lg font-semibold text-gray-900 dark:text-white">
            Network activity
          </h2>
          <p className="text-xs sm:text-sm text-gray-500 dark:text-gray-400">
            Daily {metric === 'volume' ? 'volume' : 'transactions'} by type across all federations,
            with a 30-day trailing average. Drag the slider to change the range; click a type in the
            legend to toggle it. (102.5-sat test txns excluded.)
          </p>
        </div>
        <div className="flex items-center gap-3 shrink-0">
          <div className="text-right">
            <div className="text-xl font-bold text-gray-900 dark:text-white tabular-nums">
              {metric === 'volume'
                ? `${total.toFixed(4)} BTC`
                : Math.round(total).toLocaleString('en-US')}
            </div>
            <div className="text-[10px] uppercase tracking-wide text-gray-400">
              all-time {metric === 'volume' ? 'volume' : 'transactions'}
            </div>
          </div>
          <select
            value={metric}
            onChange={(e) => setMetric(e.target.value as 'volume' | 'count')}
            aria-label="Chart metric"
            className="px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-gray-100 dark:bg-gray-700 text-gray-900 dark:text-white text-xs sm:text-sm cursor-pointer"
          >
            <option value="count">Transactions</option>
            <option value="volume">Volume</option>
          </select>
        </div>
      </div>
      <Suspense
        fallback={
          <div className="flex items-center justify-center h-[400px] text-gray-500 dark:text-gray-400">
            Loading chart…
          </div>
        }
      >
        <TransactionChart
          dates={stacked.dates}
          series={stacked.series.map((s) => ({ name: s.label, color: s.color, data: s.data }))}
          chartMetric={metric}
          zoomStart={activeZoom.start}
          zoomEnd={activeZoom.end}
          onZoomChange={(start, end) => setZoom({ start, end })}
          overlay={overlay}
        />
      </Suspense>
    </div>
  );
}
