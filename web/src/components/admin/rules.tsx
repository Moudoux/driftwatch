import { Container, FileSearch, LogIn, PackageCheck, Server, ShieldAlert, TextSearch, UserX, Wrench } from "lucide-react";
import type { ReactNode } from "react";
import type { RuleKind, RuleSpec } from "../../lib/types";
import { scopeProblem } from "./Scope";

export const PRIORITIES = [
  { value: 5, label: "Urgent" },
  { value: 4, label: "High" },
  { value: 3, label: "Normal" },
  { value: 2, label: "Low" },
  { value: 1, label: "Noise" },
];

export const priorityLabel = (p: number) => PRIORITIES.find((x) => x.value === p)?.label ?? `Priority ${p}`;

export function priorityTone(p: number) {
  return p >= 5 ? "bad" : p >= 4 ? "warn" : "neutral";
}

/**
 * Error lines by their level, matched case-sensitively, so lowercase prose
 * ("error opening", `error=` on a WARN line) doesn't count. Covers levels as
 * ERROR, ERR (zerolog), [E] (gitea), level=error, "level":"error", nginx's
 * [error], also after a colour code (tracing's `\x1b[31mERROR`), and crashes
 * that print no level (Rust, Go, Python, Java, Node).
 */
export const ERROR_PATTERN = String.raw`(\b|\x1b\[[0-9;]*m)(ERR|ERROR|FATAL|CRIT(ICAL)?|PANIC)\b|\[[EFC]\]|level=(error|fatal|panic)\b|"level": ?"(error|fatal|panic)"|\[(error|crit|alert|emerg)\]|panicked at|\bpanic:|\bfatal error:|^Traceback \(most recent call last\)|^Exception in thread|^([A-Z]\w*)?(Error|Exception): `;

type KindType = RuleKind["type"];
type LogKind = Extract<RuleKind, { type: "log" }>;

/** Whether a log rule still looks for errors the way Driftwatch suggests. */
export const isErrorFilter = (f: LogKind["filter"]) => f.pattern === ERROR_PATTERN && f.regex && f.caseSensitive;

/** Only these rules look at containers. */
export const usesContainers = (type: KindType) =>
  type === "container" || type === "containerUpdated" || type === "log";

export interface Template {
  id: string;
  title: string;
  hint: string;
  icon: typeof Server;
  name: string;
  priority: number;
  kind: RuleKind;
}

const log = (filter: Partial<LogKind["filter"]>, cooldownSecs: number): LogKind => ({
  type: "log",
  filter: { pattern: "", regex: false, caseSensitive: false, exclude: [], streams: "any", ...filter },
  cooldownSecs,
  includeLine: true,
  quietDuringUpgrades: true,
});

/** What a rule can be about, as the first step of a new one offers it. */
export const TEMPLATE_GROUPS: { title: string; templates: Template[] }[] = [
  {
    title: "Machines and containers",
    templates: [
      {
        id: "machineOffline",
        title: "Machine goes offline",
        hint: "Driftwatch can't reach it anymore",
        icon: Server,
        name: "Machine offline",
        priority: 5,
        kind: { type: "machineOffline", afterSecs: 120, recovery: true },
      },
      {
        id: "container",
        title: "Container has a problem",
        hint: "It crashes, restarts or turns unhealthy",
        icon: Container,
        name: "Container crashed",
        priority: 4,
        kind: {
          type: "container",
          stopped: true,
          onlyFailures: true,
          unhealthy: true,
          restarting: true,
          recovery: true,
        },
      },
      {
        id: "containerUpdated",
        title: "Container is updated",
        hint: "A new version of its image is deployed",
        icon: PackageCheck,
        name: "Container updated",
        priority: 3,
        kind: { type: "containerUpdated" },
      },
    ],
  },
  {
    title: "Logs",
    templates: [
      {
        id: "errors",
        title: "Errors in the logs",
        hint: "Common error levels and crashes",
        icon: FileSearch,
        name: "Errors",
        priority: 3,
        kind: log({ pattern: ERROR_PATTERN, regex: true, caseSensitive: true }, 600),
      },
      {
        id: "text",
        title: "Specific text in the logs",
        hint: "Words or a pattern you choose",
        icon: TextSearch,
        name: "",
        priority: 3,
        kind: log({}, 300),
      },
    ],
  },
  {
    title: "Server security and upkeep",
    templates: [
      {
        id: "hostLogin",
        title: "Unknown login",
        hint: "Someone logs in who isn't approved",
        icon: LogIn,
        name: "Unknown login",
        priority: 5,
        kind: { type: "hostLogin", cooldownSecs: 3600, includeDetails: true },
      },
      {
        id: "hostFailedLogins",
        title: "Failed logins",
        hint: "Someone tries to log in and can't",
        icon: UserX,
        name: "Failed logins",
        priority: 4,
        kind: { type: "hostFailedLogins", cooldownSecs: 3600, includeDetails: true },
      },
      {
        id: "hostAttention",
        title: "Server needs attention",
        hint: "Restart needed, updates, failed services",
        icon: Wrench,
        name: "Server needs attention",
        priority: 3,
        kind: { type: "hostAttention", restart: true, updates: true, units: true, lists: true },
      },
      {
        id: "hostWatch",
        title: "Server is no longer watched",
        hint: "Its host collector stops reporting",
        icon: ShieldAlert,
        name: "Server no longer watched",
        priority: 5,
        kind: { type: "hostWatch" },
      },
    ],
  },
];

const TEMPLATES = TEMPLATE_GROUPS.flatMap((g) => g.templates);

/** The template a rule's kind belongs to. */
export function templateOf(kind: RuleKind): Template {
  const id = kind.type !== "log" ? kind.type : isErrorFilter(kind.filter) ? "errors" : "text";
  return TEMPLATES.find((t) => t.id === id)!;
}

/** A rule from a template. With `from`, that rule changed to it: what the user chose stays. */
export function applyTemplate(t: Template, from: RuleSpec | null): RuleSpec {
  const kind = structuredClone(t.kind);
  if (!from) return { enabled: true, machines: null, containers: null, name: t.name, priority: t.priority, kind };
  const was = templateOf(from.kind);
  if (was.id === t.id) return from;
  return {
    ...from,
    kind,
    // A name and priority still as the old template gave them follow the new one.
    name: !from.name.trim() || from.name === was.name ? t.name : from.name,
    priority: from.priority === was.priority ? t.priority : from.priority,
    containers: usesContainers(kind.type) ? from.containers : null,
  };
}

/** A length of time in words: "2 minutes". */
export function span(n: number): string {
  const [v, unit] =
    n < 60 ? [n, "second"] : n < 3600 ? [n / 60, "minute"] : n < 86400 ? [n / 3600, "hour"] : [n / 86400, "day"];
  const r = Math.round(v * 10) / 10;
  return `${r} ${unit}${r === 1 ? "" : "s"}`;
}

function anyOf(items: (string | false)[]): string {
  const list = items.filter(Boolean) as string[];
  return list.length > 1 ? `${list.slice(0, -1).join(", ")} or ${list[list.length - 1]}` : (list[0] ?? "");
}

/** What a rule reacts to, as one sentence. */
export function kindSummary(k: RuleKind): ReactNode {
  switch (k.type) {
    case "machineOffline":
      return `When a machine is unreachable${k.afterSecs === 0 ? "" : ` for ${span(k.afterSecs)}`}${k.recovery ? ", and when it's back" : ""}`;
    case "container":
      return `When a container ${anyOf([
        k.stopped && (k.onlyFailures ? "crashes" : "stops"),
        k.restarting && "restarts",
        k.unhealthy && "turns unhealthy",
      ])}${k.recovery ? ", and when it recovers" : ""}`;
    case "containerUpdated":
      return "When a container is recreated with a new image";
    case "log": {
      const f = k.filter;
      const n = f.exclude.length;
      return (
        <>
          {isErrorFilter(f) ? (
            "When an error is logged"
          ) : (
            <>
              When a log line {f.regex ? "matches" : "contains"}{" "}
              <code className="font-mono text-fg" title={f.pattern}>
                {f.pattern.length > 40 ? `${f.pattern.slice(0, 40)}…` : f.pattern}
              </code>
            </>
          )}
          {f.streams !== "any" && ` on ${f.streams}`}
          {n > 0 && `, with ${n} exception${n === 1 ? "" : "s"}`}
        </>
      );
    }
    case "hostLogin":
      return "When someone logs in without approval, or on the console";
    case "hostWatch":
      return "When a server's collector stops, disappears or has a gap in its login history";
    case "hostFailedLogins":
      return "When logins to a server fail";
    case "hostAttention":
      return `When ${anyOf([
        k.restart && "a restart is needed",
        k.updates && "updates are waiting",
        k.units && "a service failed",
        k.lists && "package lists are old",
      ])}`;
  }
}

/** What keeps the rule from being saved, in words, if anything. */
export function problem(spec: RuleSpec): string | null {
  const k = spec.kind;
  if (k.type === "container" && !(k.stopped || k.restarting || k.unhealthy))
    return "Choose at least one container problem to be notified about.";
  if (k.type === "log" && !k.filter.pattern.trim()) return "Enter the text or pattern to look for.";
  if (k.type === "hostAttention" && !(k.restart || k.updates || k.units || k.lists))
    return "Choose at least one thing to be notified about.";
  const scope = scopeProblem(spec.machines, usesContainers(k.type) ? spec.containers : null);
  if (scope) return scope;
  if (!spec.name.trim()) return "Give the rule a name.";
  return null;
}
