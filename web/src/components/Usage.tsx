import { bytes, percent, rate, uptime } from "../lib/format";
import type { ContainerInfo, HostInfo, Machine, NetStats } from "../lib/types";
import { cx } from "./ui";

const count = (n: number, what: string) => `${n} ${what}${n === 1 ? "" : "s"}`;
const hyperthreaded = (i: HostInfo) => typeof i.cores === "number" && i.cores !== i.cpus;

export const hardware = (i: HostInfo) =>
  [
    i.cpuModel,
    hyperthreaded(i) ? `${count(i.cores!, "core")}, ${count(i.cpus, "thread")}` : count(i.cpus, "core"),
    i.arch,
  ]
    .filter(Boolean)
    .join(" · ");

export const software = (i: HostInfo) => `${i.hostname} · ${i.os} · Docker ${i.dockerVersion}`;

/** Thin usage bar. Its colour says how full it is: normal, nearly, almost out. */
function Meter({ label, value }: { label: string; value: number | null }) {
  const v = Math.min(100, Math.max(0, value ?? 0));
  const tone = v >= 95 ? "bg-bad" : v >= 85 ? "bg-warn" : "bg-accent";
  return (
    <div
      role="meter"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(v)}
      aria-valuetext={value === null ? "unknown" : percent(value)}
      className="relative h-1.5 overflow-hidden rounded-full"
    >
      <div className={cx("absolute inset-0 opacity-15", tone)} />
      <div className={cx("absolute inset-y-0 left-0 rounded-full", tone)} style={{ width: `${v}%` }} />
    </div>
  );
}

function Cell({
  label,
  value,
  detail,
  meter,
  title,
}: {
  label: string;
  value: React.ReactNode;
  detail?: React.ReactNode;
  meter?: number | null;
  title?: string;
}) {
  return (
    <div className="min-w-0" title={title}>
      <div className="text-xs text-fg-muted">{label}</div>
      <div className="mt-0.5 truncate text-[15px] font-semibold tabular-nums tracking-tight text-fg">{value}</div>
      {meter !== undefined && (
        <div className="my-1.5">
          <Meter label={label} value={meter} />
        </div>
      )}
      {detail && <div className="truncate text-xs tabular-nums text-fg-faint">{detail}</div>}
    </div>
  );
}

export function NetRates({ net }: { net: NetStats }) {
  return (
    <>
      <span title="Received">↓ {rate(net.rxRate)}</span> <span title="Sent">↑ {rate(net.txRate)}</span>
    </>
  );
}

export function NetTotals({ net }: { net: NetStats }) {
  return (
    <>
      ↓ {bytes(net.rx)} ↑ {bytes(net.tx)}
    </>
  );
}

const share = (a: { used: number; total: number } | null | undefined) =>
  a && a.total > 0 ? (a.used / a.total) * 100 : null;

/** CPU, memory, disk, network and uptime of a machine. */
export function HostUsage({ m }: { m: Machine }) {
  const s = m.stats;
  if (m.statsError) return <div className="text-xs text-fg-muted">Usage isn't available: {m.statsError}</div>;
  // What df shows: reserved blocks count as neither used nor available.
  const disk = s?.disk ?? null;
  const diskShare = disk ? share({ used: disk.used, total: disk.used + disk.available }) : null;
  return (
    <div className="grid grid-cols-2 gap-x-6 gap-y-4 sm:grid-cols-3">
      <Cell
        label="CPU"
        value={percent(s?.cpu)}
        meter={s?.cpu ?? null}
        detail={m.info ? `of ${count(m.info.cpus, hyperthreaded(m.info) ? "thread" : "core")}` : undefined}
      />
      <Cell
        label="Memory"
        value={percent(share(s?.mem))}
        meter={share(s?.mem)}
        detail={s?.mem ? `${bytes(s.mem.used)} of ${bytes(s.mem.total)}` : m.info && `${bytes(m.info.memTotal)} total`}
      />
      <Cell
        label="Disk"
        value={percent(diskShare)}
        meter={diskShare}
        detail={disk ? `${bytes(disk.used)} of ${bytes(disk.total)}` : "–"}
        title={disk ? `${bytes(disk.available)} free on the disk Docker uses` : undefined}
      />
      <div className="order-last col-span-2 min-w-0 sm:order-none">
        {s && !s.net ? (
          <Cell label="Network" value="–" detail="Needs the /sys mounts, see the README" />
        ) : (
          <Cell
            label="Network"
            value={s?.net ? <NetRates net={s.net} /> : "–"}
            detail={s?.net ? <><NetTotals net={s.net} /> since boot</> : "–"}
          />
        )}
      </div>
      <Cell
        label="Uptime"
        value={uptime(s?.bootedAt)}
        detail={s?.bootedAt ? `since ${new Date(s.bootedAt * 1000).toLocaleDateString(undefined, { dateStyle: "medium" })}` : "–"}
      />
    </div>
  );
}

/** One line with the usage of one container, or of a whole compose project. */
export function ContainersUsage({ m, containers }: { m: Machine; containers: ContainerInfo[] }) {
  const all = m.stats?.containers;
  const stats = containers.flatMap((c) => (all?.[c.id] ? [{ id: c.id, ...all[c.id] }] : []));
  if (!m.online || stats.length === 0) return null;

  const sum = (values: (number | null | undefined)[]) => {
    const known = values.filter((v) => v !== null && v !== undefined);
    return known.length ? known.reduce((a, b) => a + b, 0) : null;
  };
  const mem = sum(stats.map((s) => s.mem?.used));
  const only = stats.length === 1 ? stats[0] : undefined;
  const limit = only?.mem && m.info && only.mem.total < m.info.memTotal ? only.mem.total : null;
  // Containers that share a network all report its traffic: count it once.
  const nets = [...new Map(stats.flatMap((s) => (s.net ? [[s.netFrom ?? s.id, s.net] as const] : []))).values()];
  const net: NetStats | null = nets.length
    ? {
        rx: sum(nets.map((n) => n.rx)) ?? 0,
        tx: sum(nets.map((n) => n.tx)) ?? 0,
        rxRate: sum(nets.map((n) => n.rxRate)),
        txRate: sum(nets.map((n) => n.txRate)),
      }
    : null;
  const sizes = containers.flatMap((c) => (m.sizes[c.id] ? [m.sizes[c.id]] : []));
  const items: [string, React.ReactNode, string?][] = [
    ["CPU", percent(sum(stats.map((s) => s.cpu))), "100% is one core"],
    ["Memory", limit ? `${bytes(mem)} of ${bytes(limit)}` : bytes(mem)],
  ];
  if (net) items.push(["Network", <NetRates key="n" net={net} />, `${bytes(net.rx)} received, ${bytes(net.tx)} sent since start`]);
  if (sizes.length)
    items.push(["Disk", bytes(sum(sizes.map((s) => s.written))), "Written inside the container, without volumes and the image"]);
  if (only) items.push(["Up", uptime(only.startedAt)]);
  return (
    <div className="flex flex-wrap gap-x-5 gap-y-1 px-5 pb-3 text-xs tabular-nums">
      {items.map(([label, value, title]) => (
        <span key={label} title={title} className="whitespace-nowrap text-fg-muted">
          <span className="text-fg-faint">{label}</span> {value}
        </span>
      ))}
    </div>
  );
}
