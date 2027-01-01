import { ArrowDown, ArrowUp, Box } from "lucide-react";
import { useMemo, useState } from "react";
import { bytes, health, percent, relativeTime, stateColor, uptime } from "../lib/format";
import { href, navigate } from "../lib/router";
import type { ContainerInfo, ContainerSize, ContainerStats, Machine } from "../lib/types";
import { HostState } from "./HostState";
import { expectedAway, PowerActions, powerText } from "./Power";
import { TurnOff } from "./TurnOff";
import { Card, cx, EmptyState, ErrorNote, Note, PageHeader, StatusDot } from "./ui";
import { hardware, HostUsage, NetRates, NetTotals, software } from "./Usage";
import { UsageHistory } from "./UsageHistory";

interface Entry {
  c: ContainerInfo;
  s?: ContainerStats;
  size?: ContainerSize;
}

const label = (c: ContainerInfo) => (c.project && c.service ? c.service : c.name);
const byName = (a: Entry, b: Entry) =>
  (a.c.project ?? "\uffff").localeCompare(b.c.project ?? "\uffff") || label(a.c).localeCompare(label(b.c));

/** What each column sorts by; containers without a value go last. */
const COLUMNS = {
  cpu: { title: "CPU", hint: "100% is one full core", value: (e: Entry) => e.s?.cpu },
  mem: { title: "Memory", hint: undefined, value: (e: Entry) => e.s?.mem?.used },
  net: {
    title: "Network",
    hint: "Current rate, then the total since the container started",
    value: (e: Entry) => (e.s?.net ? (e.s.net.rxRate ?? 0) + (e.s.net.txRate ?? 0) : null),
  },
  disk: {
    title: "Disk",
    hint: "Data written inside the container (without volumes), then the size of its image",
    value: (e: Entry) => e.size?.written,
  },
  up: {
    title: "Uptime",
    hint: undefined,
    value: (e: Entry) => (e.s?.startedAt ? Date.now() / 1000 - e.s.startedAt : null),
  },
} as const;
type Column = keyof typeof COLUMNS;
type Sort = { by: Column | "name"; desc: boolean };

export function MachinePage({ m }: { m: Machine }) {
  const [sort, setSort] = useState<Sort>({ by: "name", desc: false });
  const rows = useMemo(() => {
    const entries: Entry[] = m.containers.map((c) => ({ c, s: m.stats?.containers[c.id], size: m.sizes[c.id] }));
    const { by, desc } = sort;
    if (by === "name") return entries.sort((a, b) => (desc ? -1 : 1) * byName(a, b));
    const value = COLUMNS[by].value;
    return entries.sort((a, b) => {
      const [x, y] = [value(a) ?? null, value(b) ?? null];
      if (x === null || y === null) return x === y ? byName(a, b) : x === null ? 1 : -1;
      return (desc ? y - x : x - y) || byName(a, b);
    });
  }, [m.containers, m.stats, m.sizes, sort]);

  const header = (by: Sort["by"], title: string, hint?: string) => {
    const active = sort.by === by;
    const Arrow = sort.desc ? ArrowDown : ArrowUp;
    return (
      <th
        key={by}
        aria-sort={active ? (sort.desc ? "descending" : "ascending") : undefined}
        className={cx("px-4 py-2.5 font-medium first:pl-5 last:pr-5", by === "name" ? "text-left" : "text-right")}
      >
        <button
          type="button"
          title={hint ? `Sort by ${title.toLowerCase()}. ${hint}` : `Sort by ${title.toLowerCase()}`}
          onClick={() => setSort({ by, desc: active ? !sort.desc : by !== "name" })}
          className={cx("inline-flex items-center gap-1 rounded hover:text-fg", active && "text-fg")}
        >
          {title}
          {active && <Arrow className="size-3" />}
        </button>
      </th>
    );
  };

  return (
    <div className="relative h-full overflow-y-auto">
      <PageHeader
        title={
          <span className="flex items-center gap-2.5">
            <StatusDot online={m.online} off={expectedAway(m)} />
            <span className="truncate">{m.name}</span>
          </span>
        }
        description={
          m.info ? (
            <>
              {hardware(m.info)}
              <span className="block text-fg-faint">{software(m.info)}</span>
            </>
          ) : (
            m.address
          )
        }
        actions={<PowerActions m={m} />}
      />
      <div className="space-y-5 px-5 pb-16 pt-6 sm:px-8">
        {expectedAway(m) && <Note>{powerText(m.power)}</Note>}
        {m.online && m.power && !m.power.phase && <TurnOff machine={m.id} name={() => m.name} />}
        {!m.online && !expectedAway(m) && (
          <Note tone="bad">
            <div className="font-medium">
              {m.lastSeen ? `Offline, last seen ${relativeTime(m.lastSeen)}` : "Not connected yet"}
            </div>
            {m.error && <div className="mt-0.5">{m.error}</div>}
          </Note>
        )}
        {m.online && (
          <Card className="px-5 py-4">
            <HostUsage m={m} />
          </Card>
        )}
        <Card className="px-5 py-4">
          <UsageHistory m={m} />
        </Card>
        {m.stats?.containersError && (
          <ErrorNote
            error={`Docker doesn't report usage per container: ${m.stats.containersError.slice(0, 200)}. If a proxy guards the Docker API, allow GET /containers/<id>/stats.`}
          />
        )}
        {m.online && m.containers.length === 0 && (
          <Card>
            <EmptyState icon={<Box className="size-5" />} title="No containers">
              Docker containers on this machine show up here.
            </EmptyState>
          </Card>
        )}
        {m.online && m.containers.length > 0 && (
          <Card className="relative overflow-x-auto">
            <table className="w-full min-w-[46rem] text-[13px]">
              <thead className="border-b border-line text-xs text-fg-faint">
                <tr>
                  {header("name", "Container")}
                  {(Object.keys(COLUMNS) as Column[]).map((k) => header(k, COLUMNS[k].title, COLUMNS[k].hint))}
                </tr>
              </thead>
              <tbody>
                {rows.map((e) => (
                  <Row key={e.c.id} e={e} m={m} />
                ))}
              </tbody>
            </table>
          </Card>
        )}
        <HostState m={m} />
      </div>
    </div>
  );
}

function Value({ top, bottom }: { top: React.ReactNode; bottom?: React.ReactNode }) {
  return (
    <td className="whitespace-nowrap px-4 py-3 text-right align-top tabular-nums text-fg last:pr-5">
      {top}
      <div className="mt-0.5 text-xs text-fg-faint">{bottom}</div>
    </td>
  );
}

function Row({ e: { c, s, size }, m }: { e: Entry; m: Machine }) {
  const limited = s?.mem && m.info && s.mem.total < m.info.memTotal;
  const shares = s?.netFrom ? m.containers.find((x) => x.id === s.netFrom) : undefined;
  const h = health(c.status);
  return (
    <tr
      // The whole row opens the container, as its link does. Not after selecting text in it.
      onClick={(ev) => {
        if ((ev.target as HTMLElement).closest("a") || window.getSelection()?.toString()) return;
        navigate({ name: "container", machine: m.id, container: c.name });
      }}
      className="group cursor-pointer border-b border-line transition-colors duration-75 last:border-b-0 hover:bg-hover"
    >
      <td className="max-w-64 py-3 pl-5 pr-4 align-top">
        <a
          href={href({ name: "container", machine: m.id, container: c.name })}
          title={`${c.name}\n${c.image}`}
          className="flex items-center gap-2 text-fg group-hover:underline"
        >
          <span className={cx("size-1.5 shrink-0 rounded-full", stateColor(c.state))} />
          <span className="truncate font-medium">{label(c)}</span>
        </a>
        <div className="mt-0.5 truncate pl-3.5 text-xs text-fg-faint">{c.project ?? c.image}</div>
      </td>
      <Value top={percent(s?.cpu)} />
      <Value top={bytes(s?.mem?.used)} bottom={limited && s?.mem ? `of ${bytes(s.mem.total)}` : undefined} />
      <Value
        top={s?.net ? <NetRates net={s.net} /> : "–"}
        bottom={s?.net ? shares ? `shared with ${label(shares)}` : <NetTotals net={s.net} /> : undefined}
      />
      <Value top={bytes(size?.written)} bottom={size ? `image ${bytes(size.image)}` : undefined} />
      <Value
        top={c.state === "running" ? uptime(s?.startedAt) : c.state}
        bottom={
          h === "unhealthy" ? (
            <span className="text-bad">unhealthy</span>
          ) : c.state === "running" ? (
            h
          ) : (
            c.status.replace(/^Exited \((\d+)\)/, "code $1,")
          )
        }
      />
    </tr>
  );
}
