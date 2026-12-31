import { ChevronRight, Plus, Server } from "lucide-react";
import { health, relativeTime, stateColor } from "../lib/format";
import { href, navigate } from "../lib/router";
import type { Machine } from "../lib/types";
import { expectedAway, powerText } from "./Power";
import { groupContainers } from "./Sidebar";
import { HostUsage, hardware, software } from "./Usage";
import { Button, Card, cx, EmptyState, List, Loading, StatusDot } from "./ui";

function Stat({ label, value, of }: { label: string; value: number; of?: number }) {
  return (
    <div>
      <div className="text-xs text-fg-muted">{label}</div>
      <div className="mt-1 text-2xl font-semibold tabular-nums tracking-tight text-fg">
        {value}
        {of !== undefined && <span className="text-base font-medium text-fg-faint"> of {of}</span>}
      </div>
    </div>
  );
}

interface Issue {
  key: string;
  href: string;
  name: string;
  where?: string;
  what: string;
  bad: boolean;
}

/** What is wrong right now: machines that are away, containers that aren't well. */
function issues(machines: Machine[]): Issue[] {
  const out: Issue[] = [];
  for (const m of machines) {
    if (expectedAway(m)) continue;
    if (!m.online) {
      out.push({
        key: m.id,
        href: href({ name: "machine", machine: m.id }),
        name: m.name,
        what: m.lastSeen ? `offline, last seen ${relativeTime(m.lastSeen)}` : "not connected yet",
        bad: true,
      });
      continue;
    }
    for (const c of m.containers) {
      const what =
        c.state === "restarting"
          ? "restarting"
          : c.state === "dead"
            ? "dead"
            : health(c.status) === "unhealthy"
              ? "unhealthy"
              : null;
      if (what)
        out.push({
          key: `${m.id}/${c.id}`,
          href: href({ name: "container", machine: m.id, container: c.name }),
          name: c.name,
          where: m.name,
          what,
          bad: what !== "restarting",
        });
    }
  }
  return out;
}

export function Overview({ machines, loaded }: { machines: Machine[]; loaded: boolean }) {
  const containers = machines.flatMap((m) => m.containers);
  const projects = new Set(
    machines.flatMap((m) => m.containers.filter((c) => c.project).map((c) => `${m.id}/${c.project}`)),
  );
  const wrong = issues(machines);

  return (
    <div className="h-full overflow-y-auto">
      <div className="px-5 pb-16 pt-6 sm:px-8 sm:pt-7">
        <h1 className="text-xl font-semibold tracking-tight text-fg">Overview</h1>
        {!loaded ? (
          <Loading />
        ) : machines.length === 0 ? (
          <Card className="mt-6">
            <EmptyState icon={<Server className="size-5" />} title="No machines yet">
              Add an agent on each server you want to see logs from.
              <div className="mt-5 flex justify-center">
                <Button
                  variant="primary"
                  icon={<Plus className="size-4" />}
                  onClick={() => navigate({ name: "admin", tab: "agents" })}
                >
                  Add agent
                </Button>
              </div>
            </EmptyState>
          </Card>
        ) : (
          <>
            <div className="mt-5 flex flex-wrap gap-x-12 gap-y-4">
              <Stat label="Machines online" value={machines.filter((m) => m.online).length} of={machines.length} />
              <Stat
                label="Containers running"
                value={containers.filter((c) => c.state === "running").length}
                of={containers.length}
              />
              <Stat label="Compose projects" value={projects.size} />
            </div>

            {wrong.length > 0 && (
              <section className="mt-7">
                <h2 className="mb-2.5 text-[13px] font-semibold text-fg">Needs attention</h2>
                <Card className="overflow-hidden">
                  <List>
                    {wrong.map((i) => (
                      <li key={i.key}>
                        <a
                          href={i.href}
                          className="flex min-h-11 items-center gap-3 px-5 py-2.5 text-[13px] -outline-offset-2 transition-colors duration-75 hover:bg-hover"
                        >
                          <span className={cx("size-2 shrink-0 rounded-full", i.bad ? "bg-bad" : "bg-warn")} />
                          <span className="min-w-0 flex-1 break-words text-fg-muted">
                            <span className="font-medium text-fg">{i.name}</span>
                            {i.where && ` on ${i.where}`} is {i.what}
                          </span>
                          <ChevronRight className="size-4 shrink-0 text-fg-faint" />
                        </a>
                      </li>
                    ))}
                  </List>
                </Card>
              </section>
            )}

            <section className="mt-7">
              <h2 className="mb-2.5 text-[13px] font-semibold text-fg">Machines</h2>
              <div className="grid items-start gap-4 xl:grid-cols-2">
                {machines.map((m) => (
                  <MachineCard key={m.id} m={m} />
                ))}
              </div>
            </section>
          </>
        )}
      </div>
    </div>
  );
}

function MachineCard({ m }: { m: Machine }) {
  const groups = groupContainers(m.containers);
  const running = m.containers.filter((c) => c.state === "running").length;
  return (
    <Card className="overflow-hidden">
      <a
        href={href({ name: "machine", machine: m.id })}
        className="flex items-start gap-3 px-5 py-4 -outline-offset-2 transition-colors duration-75 hover:bg-hover"
      >
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-2">
            <StatusDot online={m.online} off={expectedAway(m)} />
            <h3 className="truncate text-sm font-semibold text-fg">{m.name}</h3>
            {m.kind === "local" && <span className="text-xs text-fg-faint">local</span>}
          </div>
          <div className="mt-1 space-y-0.5 pl-4 text-xs text-fg-faint">
            {m.info ? (
              <>
                <div className="text-fg-muted">{hardware(m.info)}</div>
                <div>{software(m.info)}</div>
              </>
            ) : (
              (m.address ?? "")
            )}
          </div>
        </div>
        <div className="shrink-0 text-right text-xs tabular-nums text-fg-faint">
          {m.online ? (
            <>
              <div className="text-fg-muted">
                {running}/{m.containers.length} running
              </div>
              {m.latencyMs !== null && <div title="Time to reach the agent">{m.latencyMs} ms</div>}
            </>
          ) : (
            <div>{powerText(m.power) ?? (m.lastSeen ? `Last seen ${relativeTime(m.lastSeen)}` : "Not connected yet")}</div>
          )}
        </div>
      </a>
      {!m.online && !expectedAway(m) && m.error && <div className="border-t border-line break-words px-5 py-3 text-xs text-bad">{m.error}</div>}
      {m.online && (
        <div className="border-t border-line px-5 py-4">
          <HostUsage m={m} />
        </div>
      )}
      {m.online && groups.length > 0 && (
        <div className="border-t border-line">
          {groups.map((g) =>
            g.project ? (
              <a
                key={g.project}
                href={href({ name: "project", machine: m.id, project: g.project })}
                className="flex h-10 items-center gap-3 border-b border-line px-5 text-[13px] -outline-offset-2 transition-colors duration-75 last:border-b-0 hover:bg-hover"
              >
                <span className="truncate font-medium text-fg">{g.project}</span>
                <span className="flex min-w-0 flex-1 items-center gap-1">
                  {g.containers.map((c) => (
                    <span
                      key={c.id}
                      title={`${c.service ?? c.name}: ${c.state}`}
                      className={cx("size-1.5 shrink-0 rounded-full", stateColor(c.state))}
                    />
                  ))}
                </span>
                <span className="text-xs tabular-nums text-fg-faint">
                  {g.containers.filter((c) => c.state === "running").length}/{g.containers.length}
                </span>
              </a>
            ) : (
              <div key="loose" className="flex flex-wrap gap-1.5 px-5 py-3">
                {g.containers.map((c) => (
                  <a
                    key={c.id}
                    href={href({ name: "container", machine: m.id, container: c.name })}
                    className="inline-flex h-7 items-center gap-1.5 rounded-lg border border-line-strong px-2.5 text-xs text-fg-muted transition-colors duration-75 hover:bg-hover hover:text-fg"
                  >
                    <span className={cx("size-1.5 rounded-full", stateColor(c.state))} />
                    {c.name}
                  </a>
                ))}
              </div>
            ),
          )}
        </div>
      )}
    </Card>
  );
}
