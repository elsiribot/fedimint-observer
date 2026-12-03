import { describe, it, expect } from 'vitest';
import {
  bucketKeys,
  bucketLabel,
  buildModuleSeries,
  daysAgo,
  kindToModule,
  selectFederations,
  NO_FILTER,
} from './activityStats';
import type { ActivityByDay } from './activityLayers';

describe('kindToModule', () => {
  it('maps the kinds of both grains onto their module', () => {
    expect(kindToModule('peg_in')).toBe('wallet');
    expect(kindToModule('peg_out_v2')).toBe('walletv2');
    expect(kindToModule('ecash_transfer')).toBe('mint');
    expect(kindToModule('ecash_transfer_v2')).toBe('mintv2');
    expect(kindToModule('ln')).toBe('ln');
    expect(kindToModule('ln_receive')).toBe('ln');
    expect(kindToModule('lnv2')).toBe('lnv2');
    expect(kindToModule('lnv2_send')).toBe('lnv2');
    expect(kindToModule('stability_pool')).toBe('stability_pool');
  });

  it('falls back to other for unknown kinds', () => {
    expect(kindToModule('some_future_kind')).toBe('other');
  });
});

describe('selectFederations', () => {
  const fleet = [
    { id: 'a', guardians: 4 },
    { id: 'b', guardians: 7 },
    { id: 'c', guardians: 10 },
    { id: 'd', guardians: 13 },
  ];
  const ids = (filter: Parameters<typeof selectFederations>[1]) =>
    selectFederations(fleet, filter).map((f) => f.id);

  it('selects everything without a filter', () => {
    expect(ids(NO_FILTER)).toEqual(['a', 'b', 'c', 'd']);
  });

  it('applies inclusive guardian bounds', () => {
    expect(ids({ ...NO_FILTER, minGuardians: 10 })).toEqual(['c', 'd']);
    expect(ids({ ...NO_FILTER, maxGuardians: 7 })).toEqual(['a', 'b']);
    expect(ids({ ...NO_FILTER, minGuardians: 7, maxGuardians: 10 })).toEqual(['b', 'c']);
  });

  it('intersects an explicit pick with the guardian range', () => {
    const picked = new Set(['a', 'c']);
    expect(ids({ ...NO_FILTER, picked })).toEqual(['a', 'c']);
    expect(ids({ minGuardians: 10, maxGuardians: null, picked })).toEqual(['c']);
    expect(ids({ ...NO_FILTER, picked: new Set() })).toEqual([]);
  });
});

describe('bucketKeys', () => {
  it('fills gaps between the first and last day', () => {
    expect(bucketKeys(['2026-03-03', '2026-02-27'], 'day')).toEqual([
      '2026-02-27',
      '2026-02-28',
      '2026-03-01',
      '2026-03-02',
      '2026-03-03',
    ]);
  });

  it('steps weeks by seven days and months by calendar month', () => {
    expect(bucketKeys(['2026-01-05', '2026-01-26'], 'week')).toEqual([
      '2026-01-05',
      '2026-01-12',
      '2026-01-19',
      '2026-01-26',
    ]);
    expect(bucketKeys(['2025-11-01', '2026-02-01'], 'month')).toEqual([
      '2025-11-01',
      '2025-12-01',
      '2026-01-01',
      '2026-02-01',
    ]);
  });

  it('always spans the whole profile', () => {
    expect(bucketKeys(['13'], 'hour_of_day')).toHaveLength(24);
    expect(bucketKeys([], 'day_of_week')).toEqual(['1', '2', '3', '4', '5', '6', '7']);
  });

  it('is empty for a time series without data', () => {
    expect(bucketKeys([], 'week')).toEqual([]);
  });
});

describe('bucketLabel', () => {
  it('labels each bucket type', () => {
    expect(bucketLabel('7', 'hour_of_day')).toBe('07:00');
    expect(bucketLabel('1', 'day_of_week')).toBe('Mon');
    expect(bucketLabel('7', 'day_of_week')).toBe('Sun');
    expect(bucketLabel('2026-02-01', 'month')).toBe('Feb 2026');
    expect(bucketLabel('2026-02-01', 'day')).toBe('Feb 1, 2026');
  });
});

describe('buildModuleSeries', () => {
  const data: ActivityByDay = {
    '2026-01-05': {
      ln_send: { num_transactions: 2, amount_transferred: 100_000_000_000 },
      ln_receive: { num_transactions: 1, amount_transferred: 50_000_000_000 },
      peg_in: { num_transactions: 1, amount_transferred: 200_000_000_000 },
    },
    '2026-01-19': {
      lnv2: { num_transactions: 4, amount_transferred: 0 },
      mystery: { num_transactions: 1, amount_transferred: 0 },
    },
  };

  it('stacks counts by module over a gap-filled axis', () => {
    const s = buildModuleSeries(data, 'week', 'count');
    expect(s.keys).toEqual(['2026-01-05', '2026-01-12', '2026-01-19']);
    expect(s.series.map((l) => l.key)).toEqual(['wallet', 'ln', 'lnv2', 'other']);
    expect(s.series.find((l) => l.key === 'ln')?.data).toEqual([3, 0, 0]);
    expect(s.series.find((l) => l.key === 'lnv2')?.data).toEqual([0, 0, 4]);
    expect(s.total).toBe(9);
  });

  it('converts volume to BTC and drops modules without any', () => {
    const s = buildModuleSeries(data, 'week', 'volume');
    expect(s.series.map((l) => l.key)).toEqual(['wallet', 'ln']);
    expect(s.series.find((l) => l.key === 'ln')?.data).toEqual([1.5, 0, 0]);
    expect(s.total).toBe(3.5);
  });

  it('places profile buckets on the fixed axis', () => {
    const s = buildModuleSeries(
      { '13': { ln: { num_transactions: 5, amount_transferred: 0 } } },
      'hour_of_day',
      'count'
    );
    expect(s.labels[13]).toBe('13:00');
    expect(s.series[0].data[13]).toBe(5);
    expect(s.series[0].data.filter((v) => v > 0)).toHaveLength(1);
  });
});

describe('daysAgo', () => {
  it('returns the local calendar day in the given zone', () => {
    const now = new Date('2026-03-10T01:30:00Z');
    expect(daysAgo(30, 'UTC', now)).toBe('2026-02-08');
    // 01:30 UTC is still the previous evening in New York.
    expect(daysAgo(30, 'America/New_York', now)).toBe('2026-02-07');
  });
});
