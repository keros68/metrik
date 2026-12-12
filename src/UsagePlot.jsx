import { useEffect, useMemo, useRef } from "react";
import uPlot from "uplot";
import { agentPalette } from "./agentColors.js";
import { t, useLanguage } from "./i18n.js";
import { compactTokens } from "./tokenFormat.js";

const AXIS_FONT = '12px "Geist Variable", "Segoe UI Variable", sans-serif';

// 坐标轴/网格用中性灰，随主题切换取值：canvas 由 JS 绘制，收不到 CSS 变量。
const AXIS_COLORS = {
  light: { axis: "#667085", grid: "rgba(15, 23, 42, 0.08)" },
  dark: { axis: "#7f8796", grid: "rgba(255, 255, 255, 0.075)" },
};

function computeNiceAxisSplits(max) {
  const safeMax = Number.isFinite(max) && max > 0 ? max : 1;
  const rawStep = safeMax / 5;
  const magnitude = 10 ** Math.floor(Math.log10(rawStep));
  const normalized = rawStep / magnitude;
  const factor = normalized <= 1 ? 1 : normalized <= 2 ? 2 : normalized <= 2.5 ? 2.5 : normalized <= 5 ? 5 : 10;
  const step = Math.max(1, Math.round(factor * magnitude));
  const count = Math.floor(safeMax / step);
  if (count < 1) {
    return [0, Math.max(1, Math.floor(safeMax))];
  }
  return Array.from({ length: count + 1 }, (_, index) => index * step);
}

export function UsagePlot({ series, visibleAgents, selectedAgent, agentLabels = {}, formatTokens, dark = false }) {
  const shellRef = useRef(null);
  const hostRef = useRef(null);
  const tooltipRef = useRef(null);
  const tooltipTimeRef = useRef(null);
  const tooltipValueRef = useRef(null);
  // 坐标轴刻度由 uPlot 画在 canvas 上，数字格式跟随语言；切换语言时重建图表。
  const language = useLanguage();

  // "全部"时按 Agent 分色画多条线，只画周期内有数据的；全为零时保底一条，避免空图。
  const activeAgents = useMemo(() => {
    if (selectedAgent !== "all") return [selectedAgent];
    const withData = visibleAgents.filter((agent) =>
      series.some((point) => Number(point.tokens?.[agent] || 0) > 0),
    );
    return withData.length ? withData : visibleAgents.slice(0, 1);
  }, [selectedAgent, series, visibleAgents]);
  const multiLine = activeAgents.length > 1;
  const primaryColor = agentPalette(activeAgents[0]).stroke;

  const accessibleRows = useMemo(() => series.map((point) => ({
    label: point.label,
    values: activeAgents.map((agent) => Number(point.tokens?.[agent] || 0)),
  })), [series, activeAgents]);

  useEffect(() => {
    const shell = shellRef.current;
    const host = hostRef.current;
    const tooltip = tooltipRef.current;
    if (!shell || !host || !tooltip || !series.length) return undefined;

    const data = [
      series.map((_, index) => index),
      ...activeAgents.map((agent) => series.map((point) => Number(point.tokens?.[agent] || 0))),
    ];

    const xStride = series.length <= 7 ? 1 : series.length <= 25 ? 4 : 5;
    const axisTone = dark ? AXIS_COLORS.dark : AXIS_COLORS.light;

    const plot = new uPlot(
      {
        width: Math.max(1, host.clientWidth),
        height: Math.max(1, host.clientHeight),
        padding: [12, 20, 0, 0],
        legend: { show: false },
        cursor: {
          drag: { x: false, y: false },
          points: { size: 8, width: 3 },
        },
        scales: {
          x: { time: false },
          y: {
            range: (_u, min, max) => [Math.min(0, min), Math.max(1, max * 1.18)],
          },
        },
        axes: [
          {
            stroke: axisTone.axis,
            font: AXIS_FONT,
            size: 26,
            gap: 9,
            grid: { show: false },
            ticks: { show: false },
            splits: () => series.map((_, index) => index).filter((index) => index % xStride === 0),
            values: (_u, values) => values.map((value) => series[Math.round(value)]?.label || ""),
          },
          {
            stroke: axisTone.axis,
            font: AXIS_FONT,
            size: 49,
            gap: 8,
            ticks: { show: false },
            grid: { stroke: axisTone.grid, width: 1, dash: [3, 6] },
            splits: (_u, _axis, _min, max) => computeNiceAxisSplits(max),
            values: (_u, values) => values.map(compactTokens),
          },
        ],
        series: [
          {},
          ...activeAgents.map((agent) => ({
            label: agentLabels[agent] || agent,
            stroke: agentPalette(agent).stroke,
            width: 2,
            // 低透明面积填充：多线时也保留，柔和不压盖。
            fill: agentPalette(agent).fill,
            paths: uPlot.paths.spline(),
            points: { show: false },
          })),
        ],
        hooks: {
          setCursor: [
            (u) => {
              const index = u.cursor.idx;
              if (index == null || index < 0 || !series[index]) {
                tooltip.hidden = true;
                return;
              }

              tooltip.hidden = false;
              tooltipTimeRef.current.textContent = series[index].label;
              const valueHost = tooltipValueRef.current;
              valueHost.replaceChildren();
              activeAgents.forEach((agent, agentIndex) => {
                const row = document.createElement("strong");
                row.style.setProperty("--series-color", agentPalette(agent).stroke);
                row.textContent = multiLine
                  ? `${agentLabels[agent] || agent} ${formatTokens(data[agentIndex + 1][index])}`
                  : `${formatTokens(data[agentIndex + 1][index])} tokens`;
                valueHost.appendChild(row);
              });

              const x = u.over.offsetLeft + u.cursor.left;
              const y = u.over.offsetTop + u.cursor.top;
              const width = tooltip.offsetWidth;
              const height = tooltip.offsetHeight;
              const left = x + 14 + width <= shell.clientWidth ? x + 14 : Math.max(0, x - width - 14);
              const top = Math.max(0, Math.min(y - height / 2, shell.clientHeight - height));
              tooltip.style.transform = `translate3d(${left}px, ${top}px, 0)`;
            },
          ],
          ready: [
            () => {
              tooltip.hidden = true;
            },
          ],
        },
      },
      data,
      host,
    );

    const observer = new ResizeObserver((entries) => {
      const entry = entries[0];
      if (!entry) return;
      const { width, height } = entry.contentRect;
      if (width > 0 && height > 0) {
        plot.setSize({ width: Math.floor(width), height: Math.floor(height) });
      }
    });
    observer.observe(host);

    // 坐标轴文字画在 canvas 上，不会随网页字体加载自动重绘；字体就绪后重画一次，
    // 否则首屏可能一直停在回退字体上。
    let disposed = false;
    document.fonts?.ready.then(() => {
      if (!disposed) plot.redraw(false, true);
    });

    return () => {
      disposed = true;
      observer.disconnect();
      plot.destroy();
      host.replaceChildren();
    };
  }, [activeAgents, agentLabels, formatTokens, multiLine, series, dark, language]);

  return (
    <div className="usage-plot-shell" ref={shellRef} style={{ "--series-color": primaryColor }}>
      <div className="usage-plot" ref={hostRef} />
      <div className="chart-tooltip chart-tooltip--floating" ref={tooltipRef} hidden>
        <span ref={tooltipTimeRef} />
        <div className="chart-tooltip-values" ref={tooltipValueRef} />
      </div>
      <div className="sr-only">
        <table>
          <caption>{t("当前筛选条件下的用量趋势数据")}</caption>
          <thead>
            <tr>
              <th scope="col">{t("时间")}</th>
              {activeAgents.map((agent) => (
                <th scope="col" key={agent}>{agentLabels[agent] || agent}</th>
              ))}
            </tr>
          </thead>
          <tbody>
            {accessibleRows.map((row, index) => (
              <tr key={`${row.label}-${index}`}>
                <th scope="row">{row.label}</th>
                {row.values.map((value, valueIndex) => (
                  <td key={valueIndex}>{formatTokens(value)}</td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}
