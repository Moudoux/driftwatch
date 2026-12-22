import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api } from "../lib/api";
import { bytes, percent, rate } from "../lib/format";
import type { Machine, UsageBucket, UsageHistory as History } from "../lib/types";
import { CardTitle, Segmented } from "./ui";

const RANGES = [
  { value: "3600", label: "Hour", seconds: 3600 },
  { value: "86400", label: "Day", seconds: 86400 },
  { value: "604800", label: "Week", seconds: 604800 },
] as const;
type Range = (typeof RANGES)[number]["value"];

/** A new point arrives once a minute. */
const REFRESH_MS = 60_000;

/** CPU, memory and network of a machine over the last hour, day or week. */
export function UsageHistory({ m }: { m: Machine }) {
  const [range, setRange] = useState<Range>("3600");
  const [history, setHistory] = useState<History | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(() => {
    api
      .usageHistory(m.id, Number(range))
      .then((h) => {
        setHistory(h);
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, [m.id, range]);

  useEffect(() => {
    load();
    const t = setInterval(() => !document.hidden && load(), REFRESH_MS);
    const onVis = () => !document.hidden && load();
    document.addEventListener("visibilitychange", onVis);
    return () => {
      clearInterval(t);
      document.removeEventListener("visibilitychange", onVis);
    };
  }, [load]);

  const ranges = RANGES.filter((r) => !history || r.seconds <= Math.max(1, history.keepDays) * 86400);
  const now = Date.now() / 1000;
  const until = history ? Math.max(now, history.since + Number(range)) : now;

  let body: React.ReactNode;
  if (error) body = <Note>Couldn't load the history: {error}</Note>;
  else if (!history) body = <Note>Loading…</Note>;
  else if (history.keepDays === 0) body = <Note>Usage history is turned off (DRIFTWATCH_USAGE_HISTORY_DAYS=0).</Note>;
  else if (history.points.length === 0)
    body = <Note>Nothing recorded yet. The first values appear in a minute or two.</Note>;
  else {
    const p = history.points;
    const memTotal = p.reduce((t, b) => Math.max(t, b.memTotal ?? 0), 0);
    const memShare = (b: UsageBucket) => (b.memUsed !== null && b.memTotal ? (b.memUsed / b.memTotal) * 100 : null);
    const showPeak = history.step > 60;
    const common = { points: p, since: history.since, until, step: history.step };
    body = (
      <div className="grid grid-cols-1 gap-x-8 gap-y-5 lg:grid-cols-3">
        <TimeChart
          {...common}
          title="CPU"
          max={100}
          axis={(v) => `${v}%`}
          series={[
            {
              label: showPeak ? "Average" : "CPU",
              color: "var(--series-1)",
              value: (b) => b.cpu,
              format: percent,
            },
          ]}
          extra={showPeak ? (b) => (b.cpuMax !== null ? `peak ${percent(b.cpuMax)}` : null) : undefined}
        />
        <TimeChart
          {...common}
          title="Memory"
          max={100}
          axis={(v) => `${v}%`}
          series={[{ label: "Memory", color: "var(--series-1)", value: memShare, format: percent }]}
          extra={(b) => (b.memUsed !== null ? `${bytes(b.memUsed)} of ${bytes(b.memTotal ?? memTotal)}` : null)}
        />
        <TimeChart
          {...common}
          title="Network"
          axis={(v) => rate(v)}
          series={[
            { label: "Received", color: "var(--series-1)", value: (b) => b.rxRate, format: rate },
            { label: "Sent", color: "var(--series-2)", value: (b) => b.txRate, format: rate },
          ]}
        />
      </div>
    );
  }

  return (
    <div>
      <div className="mb-4 flex items-center justify-between gap-3">
        <div className="flex flex-wrap items-baseline gap-x-2">
          <CardTitle>History</CardTitle>
          {history && history.step > 60 && (
            <span className="text-xs text-fg-faint">{duration(history.step)} averages</span>
          )}
        </div>
        <Segmented
          value={range}
          onChange={setRange}
          items={ranges.map((r) => ({ value: r.value, label: r.label }))}
        />
      </div>
      {body}
    </div>
  );
}

function Note({ children }: { children: React.ReactNode }) {
  return <div className="flex h-28 items-center justify-center text-center text-xs text-fg-faint">{children}</div>;
}

const duration = (s: number) => (s % 3600 === 0 ? `${s / 3600} h` : `${Math.round(s / 60)} min`);

interface Series {
  label: string;
  color: string;
  value: (b: UsageBucket) => number | null;
  format: (v: number | null) => string;
}

const HEIGHT = 120;
const PAD = { top: 6, right: 4, bottom: 18, left: 52 };

/** A round top for the y axis: 1, 2 or 5 times a power of ten, in 1024-steps for bytes. */
function niceMax(v: number): number {
  if (!(v > 0)) return 1;
  let unit = 1;
  while (v / unit >= 1000) unit *= 1024;
  const m = v / unit;
  const p = 10 ** Math.floor(Math.log10(m));
  const top = [1, 2, 5, 10].find((s) => s * p >= m)! * p;
  // 1000 KB reads better as 1 MB.
  return top === 1000 ? unit * 1024 : top * unit;
}

function timeLabel(t: number, withDate: boolean): string {
  const d = new Date(t * 1000);
  return withDate
    ? d.toLocaleDateString(undefined, { weekday: "short", day: "numeric" })
    : d.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
}

function TimeChart({
  title,
  points,
  since,
  until,
  step,
  series,
  max,
  axis,
  extra,
}: {
  title: string;
  points: UsageBucket[];
  since: number;
  until: number;
  step: number;
  series: Series[];
  /** Fixed top of the y axis; otherwise from the data. */
  max?: number;
  axis: (v: number) => string;
  /** More to say about one bucket in the readout. */
  extra?: (b: UsageBucket) => string | null;
}) {
  const box = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(300);
  const [hover, setHover] = useState<number | null>(null);

  useEffect(() => {
    const el = box.current;
    if (!el) return;
    const ro = new ResizeObserver(([e]) => setWidth(Math.max(120, e.contentRect.width)));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const top = useMemo(
    () =>
      max ??
      niceMax(points.reduce((t, b) => Math.max(t, ...series.map((s) => s.value(b) ?? 0)), 0)),
    [max, points, series],
  );
  const plotW = width - PAD.left - PAD.right;
  const plotH = HEIGHT - PAD.top - PAD.bottom;
  // A bucket is drawn at its middle, but never past now.
  const tOf = (b: UsageBucket) => Math.min(b.at + step / 2, until);
  const x = (t: number) => PAD.left + ((t - since) / Math.max(1, until - since)) * plotW;
  const y = (v: number) => PAD.top + plotH - (Math.min(v, top) / top) * plotH;

  const paths = series.map((s) => {
    let d = "";
    let area = "";
    const dots: [number, number][] = [];
    let run: [number, number][] = [];
    const flush = () => {
      // A point with no neighbour draws no line: show it as a dot.
      if (run.length === 1) dots.push(run[0]);
      if (run.length > 1) {
        const line = run.map(([px, py], i) => `${i ? "L" : "M"}${px.toFixed(1)},${py.toFixed(1)}`).join("");
        d += line;
        const base = (PAD.top + plotH).toFixed(1);
        area += `${line}L${run[run.length - 1][0].toFixed(1)},${base}L${run[0][0].toFixed(1)},${base}Z`;
      }
      run = [];
    };
    points.forEach((b, i) => {
      const v = s.value(b);
      // A missing bucket (the machine was away) breaks the line.
      if (v === null || (i > 0 && b.at - points[i - 1].at > step * 1.5)) flush();
      if (v !== null) run.push([x(tOf(b)), y(v)]);
    });
    flush();
    return { d, area, dots };
  });

  const ticks = useMemo(() => {
    const span = until - since;
    // Ranges run a little over: they start on a whole stretch.
    const every = span <= 2 * 3600 ? 900 : span <= 2 * 86400 ? 6 * 3600 : 86400;
    const out: number[] = [];
    // Local midnights and hours.
    const offset = new Date().getTimezoneOffset() * 60;
    for (let t = Math.ceil((since - offset) / every) * every + offset; t < until; t += every) out.push(t);
    return { list: out, withDate: every >= 86400 };
  }, [since, until]);

  const pick = (clientX: number) => {
    const rect = box.current?.getBoundingClientRect();
    if (!rect || !points.length) return;
    const t = since + ((clientX - rect.left - PAD.left) / plotW) * (until - since);
    let best = 0;
    points.forEach((b, i) => {
      if (Math.abs(tOf(b) - t) < Math.abs(tOf(points[best]) - t)) best = i;
    });
    setHover(best);
  };

  const shown = hover !== null ? points[hover] : points[points.length - 1];
  /** Hovered: that bucket's. Otherwise the latest known: the newest bucket may have no rate yet. */
  const valueOf = (s: Series) => {
    if (hover !== null) return s.value(shown);
    for (let i = points.length - 1; i >= 0; i--) {
      const v = s.value(points[i]);
      if (v !== null) return v;
    }
    return null;
  };
  const hx = hover !== null ? x(tOf(points[hover])) : null;
  const readout = extra?.(shown);

  return (
    <div className="min-w-0">
      <div className="mb-1 flex min-w-0 items-baseline justify-between gap-2">
        <span className="text-xs text-fg-faint">{title}</span>
        <span className="truncate text-xs text-fg-faint">
          {hover !== null
            ? new Date(shown.at * 1000).toLocaleString(undefined, { dateStyle: "short", timeStyle: "short" })
            : "Latest"}
        </span>
      </div>
      {/* The values in text: the legend, and the readout for the hovered time. */}
      <div className="mb-1 flex flex-wrap gap-x-3 text-[13px] tabular-nums">
        {series.map((s) => (
          <span key={s.label} className="inline-flex items-center gap-1.5 whitespace-nowrap">
            <span className="h-0.5 w-3 rounded-full" style={{ background: s.color }} />
            {series.length > 1 && <span className="text-fg-faint">{s.label}</span>}
            <span className="font-semibold text-fg">{s.format(valueOf(s))}</span>
          </span>
        ))}
        {readout && <span className="whitespace-nowrap text-xs leading-5 text-fg-faint">{readout}</span>}
      </div>
      <div
        ref={box}
        tabIndex={0}
        role="img"
        aria-label={`${title} over time. Use the arrow keys to read values.`}
        className="relative touch-none select-none rounded-sm"
        onPointerMove={(e) => pick(e.clientX)}
        onPointerDown={(e) => pick(e.clientX)}
        onPointerLeave={() => setHover(null)}
        onBlur={() => setHover(null)}
        onKeyDown={(e) => {
          if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
          e.preventDefault();
          const last = points.length - 1;
          const cur = hover ?? last;
          setHover(Math.max(0, Math.min(last, cur + (e.key === "ArrowLeft" ? -1 : 1))));
        }}
      >
        <svg width={width} height={HEIGHT} className="block overflow-visible">
          {[0, 0.5, 1].map((f) => (
            <g key={f}>
              <line
                x1={PAD.left}
                x2={width - PAD.right}
                y1={y(top * f)}
                y2={y(top * f)}
                stroke="var(--line)"
                strokeWidth={1}
              />
              <text
                x={PAD.left - 6}
                y={y(top * f)}
                dy="0.32em"
                textAnchor="end"
                className="fill-fg-faint text-[10px] tabular-nums"
              >
                {axis(top * f)}
              </text>
            </g>
          ))}
          {/* A label that would stick out past the plot is left out. */}
          {ticks.list.filter((t) => x(t) >= PAD.left + 24 && x(t) <= width - PAD.right - 28).map((t) => (
            <text
              key={t}
              x={x(t)}
              y={HEIGHT - 4}
              textAnchor="middle"
              className="fill-fg-faint text-[10px] tabular-nums"
            >
              {timeLabel(t, ticks.withDate)}
            </text>
          ))}
          {series.length === 1 && <path d={paths[0].area} fill={series[0].color} opacity={0.12} />}
          {paths.map((p, i) => (
            <path
              key={series[i].label}
              d={p.d}
              fill="none"
              stroke={series[i].color}
              strokeWidth={2}
              strokeLinejoin="round"
              strokeLinecap="round"
            />
          ))}
          {paths.flatMap((p, i) =>
            p.dots.map(([px, py]) => <circle key={`${i}:${px}`} cx={px} cy={py} r={2} fill={series[i].color} />),
          )}
          {hx !== null && (
            <g>
              <line x1={hx} x2={hx} y1={PAD.top} y2={PAD.top + plotH} stroke="var(--line-strong)" strokeWidth={1} />
              {series.map((s) => {
                const v = s.value(shown);
                return v === null ? null : (
                  <circle
                    key={s.label}
                    cx={hx}
                    cy={y(v)}
                    r={4}
                    fill={s.color}
                    stroke="var(--raised)"
                    strokeWidth={2}
                  />
                );
              })}
            </g>
          )}
        </svg>
      </div>
    </div>
  );
}
