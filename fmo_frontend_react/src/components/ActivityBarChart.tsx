import { useMemo } from 'react';
import ReactEChartsCore from 'echarts-for-react/lib/core';
import * as echarts from 'echarts/core';
import { BarChart } from 'echarts/charts';
import {
  GridComponent,
  TooltipComponent,
  DataZoomComponent,
  LegendComponent,
} from 'echarts/components';
import { CanvasRenderer } from 'echarts/renderers';
import type { ChartSeries } from './TransactionChart';

echarts.use([
  BarChart,
  GridComponent,
  TooltipComponent,
  DataZoomComponent,
  LegendComponent,
  CanvasRenderer,
]);

interface ActivityBarChartProps {
  labels: string[];
  series: ChartSeries[];
  metric: 'volume' | 'count';
  // Range slider under the axis; pointless for the short fixed-length profiles.
  zoomable: boolean;
}

function formatValue(value: number, metric: 'volume' | 'count'): string {
  return metric === 'volume'
    ? `${value.toFixed(8)} BTC`
    : `${Math.round(value).toLocaleString('en-US')} transactions`;
}

// Stacked bar chart, one bar per bucket and one segment per series. Colors and
// tooltip mirror TransactionChart so both charts read as one family.
export function ActivityBarChart({ labels, series, metric, zoomable }: ActivityBarChartProps) {
  const option = useMemo(
    () => ({
      grid: { left: '3%', right: '4%', bottom: zoomable ? '15%' : '4%', top: '15%', containLabel: true },
      legend: {
        top: 0,
        textStyle: { color: '#9ca3af', fontSize: 11 },
        icon: 'roundRect',
      },
      xAxis: {
        type: 'category',
        data: labels,
        axisLabel: { rotate: zoomable ? 45 : 0, fontSize: 10, color: '#9ca3af' },
        axisLine: { lineStyle: { color: '#374151' } },
      },
      yAxis: {
        type: 'value',
        axisLabel: {
          fontSize: 10,
          color: '#9ca3af',
          formatter: (value: number) => {
            if (metric === 'volume') {
              return value !== 0 && value < 0.001 ? value.toExponential(1) : value.toFixed(3);
            }
            return Math.round(value).toLocaleString('en-US');
          },
        },
        axisLine: { lineStyle: { color: '#374151' } },
        splitLine: { lineStyle: { color: '#374151', type: 'dashed' } },
      },
      tooltip: {
        trigger: 'axis',
        axisPointer: { type: 'shadow' },
        backgroundColor: '#1f2937',
        borderColor: '#374151',
        textStyle: { color: '#fff', fontSize: 12 },
        formatter: (
          params: { axisValue: string; marker: string; seriesName: string; value: number }[]
        ) => {
          let result = `${params[0].axisValue}<br/>`;
          let total = 0;
          for (const param of params) {
            const value = param.value ?? 0;
            total += value;
            if (value > 0) {
              result += `${param.marker} ${param.seriesName}: ${formatValue(value, metric)}<br/>`;
            }
          }
          return `${result}<span style="opacity:0.7">Total: ${formatValue(total, metric)}</span>`;
        },
      },
      dataZoom: zoomable
        ? [
            { type: 'inside' },
            {
              type: 'slider',
              height: 25,
              bottom: 10,
              borderColor: '#3b82f6',
              fillerColor: 'rgba(59, 130, 246, 0.2)',
              handleStyle: { color: '#3b82f6' },
              moveHandleSize: 10,
              textStyle: { color: '#9ca3af', fontSize: 10 },
            },
          ]
        : [],
      series: series.map((s) => ({
        name: s.name,
        type: 'bar',
        stack: 'total',
        data: s.data,
        itemStyle: { color: s.color },
        emphasis: { focus: 'series' },
        barMaxWidth: 48,
      })),
    }),
    [labels, series, metric, zoomable]
  );

  return (
    <ReactEChartsCore
      echarts={echarts}
      option={option}
      notMerge={true}
      lazyUpdate={true}
      style={{ height: '420px', width: '100%' }}
      opts={{ renderer: 'canvas' }}
    />
  );
}
