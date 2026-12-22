import {
  AlertTriangle,
  Bell,
  CaseSensitive,
  CheckCircle2,
  Container,
  FileSearch,
  KeyRound,
  LogIn,
  Pencil,
  Plus,
  RefreshCw,
  Regex,
  Send,
  Server,
  ShieldAlert,
  Trash2,
  Unplug,
  UserX,
  Wrench,
  X,
} from "lucide-react";
import { type ReactNode, useCallback, useEffect, useState } from "react";
import { api } from "../../lib/api";
import { formatDate, relativeTime } from "../../lib/format";
import type {
  Exclude,
  Machine,
  NotificationSettings,
  RuleKind,
  RuleSpec,
  SentNotification,
} from "../../lib/types";
import {
  Badge,
  Button,
  Card,
  Checkbox,
  Code,
  cx,
  EmptyState,
  ErrorNote,
  Field,
  IconButton,
  Input,
  Modal,
  ModalActions,
  SectionHeader,
  Segmented,
  Select,
  Spinner,
  Switch,
  Toggle,
} from "../ui";
import { ContainerScope, MachineScope, scopeOk, scopeSummary, useMachines, validPattern } from "./Scope";

const PRIORITIES = [
  { value: 1, label: "1 · Noise" },
  { value: 2, label: "2 · Low" },
  { value: 3, label: "3 · Normal" },
  { value: 4, label: "4 · High" },
  { value: 5, label: "5 · Urgent" },
];

/**
 * Error lines by their level, matched case-sensitively, so lowercase prose
 * ("error opening", `error=` on a WARN line) doesn't count. Covers levels as
 * ERROR, ERR (zerolog), [E] (gitea), level=error, "level":"error", nginx's
 * [error], also after a colour code (tracing's `\x1b[31mERROR`), and crashes
 * that print no level (Rust, Go, Python, Java, Node).
 */
const ERROR_PATTERN = String.raw`(\b|\x1b\[[0-9;]*m)(ERR|ERROR|FATAL|CRIT(ICAL)?|PANIC)\b|\[[EFC]\]|level=(error|fatal|panic)\b|"level": ?"(error|fatal|panic)"|\[(error|crit|alert|emerg)\]|panicked at|\bpanic:|\bfatal error:|^Traceback \(most recent call last\)|^Exception in thread|^([A-Z]\w*)?(Error|Exception): `;

type KindType = RuleKind["type"];

/** A new rule of each type, as the type switch in the dialog starts it. */
const DEFAULTS: Record<KindType, () => { name: string; priority: number; kind: RuleKind }> = {
  machineOffline: () => ({
    name: "Machine offline",
    priority: 5,
    kind: { type: "machineOffline", afterSecs: 120, recovery: true },
  }),
  container: () => ({
    name: "Container crashed",
    priority: 4,
    kind: { type: "container", stopped: true, onlyFailures: true, unhealthy: true, restarting: true, recovery: true },
  }),
  log: () => ({
    name: "Errors",
    priority: 3,
    kind: {
      type: "log",
      filter: { pattern: ERROR_PATTERN, regex: true, caseSensitive: true, exclude: [], streams: "any" },
      cooldownSecs: 600,
      includeLine: true,
    },
  }),
  hostLogin: () => ({
    name: "Unknown login",
    priority: 5,
    kind: { type: "hostLogin", cooldownSecs: 3600, includeDetails: true },
  }),
  hostWatch: () => ({ name: "Host no longer watched", priority: 5, kind: { type: "hostWatch" } }),
  hostFailedLogins: () => ({
    name: "Failed logins",
    priority: 4,
    kind: { type: "hostFailedLogins", cooldownSecs: 3600, includeDetails: true },
  }),
  hostAttention: () => ({
    name: "Host needs attention",
    priority: 3,
    kind: { type: "hostAttention", restart: true, updates: true, units: true, lists: true },
  }),
};

/** Only these rules look at containers. */
const usesContainers = (type: KindType) => type === "container" || type === "log";

function newRule(type: KindType, patch?: Partial<RuleSpec>): RuleSpec {
  return { enabled: true, machines: null, containers: null, ...DEFAULTS[type](), ...patch };
}

const KIND_ICON: Record<KindType, typeof Server> = {
  machineOffline: Server,
  container: Container,
  log: FileSearch,
  hostLogin: LogIn,
  hostWatch: ShieldAlert,
  hostFailedLogins: UserX,
  hostAttention: Wrench,
};

const PRESETS: { id: string; label: string; icon: ReactNode; spec: () => RuleSpec }[] = [
  { id: "offline", label: "A machine goes offline", icon: <Server className="size-3.5" />, spec: () => newRule("machineOffline") },
  { id: "crash", label: "A container crashes", icon: <Container className="size-3.5" />, spec: () => newRule("container") },
  { id: "errors", label: "Errors in the logs", icon: <FileSearch className="size-3.5" />, spec: () => newRule("log") },
  {
    id: "text",
    label: "A log line contains…",
    icon: <Plus className="size-3.5" />,
    spec: () => {
      const r = newRule("log", { name: "" });
      if (r.kind.type === "log") {
        r.kind = { ...r.kind, filter: { ...r.kind.filter, pattern: "", regex: false, caseSensitive: false }, cooldownSecs: 300 };
      }
      return r;
    },
  },
  { id: "login", label: "An unknown login", icon: <LogIn className="size-3.5" />, spec: () => newRule("hostLogin") },
  { id: "watch", label: "A host is no longer watched", icon: <ShieldAlert className="size-3.5" />, spec: () => newRule("hostWatch") },
  { id: "failed", label: "Failed logins", icon: <UserX className="size-3.5" />, spec: () => newRule("hostFailedLogins") },
  { id: "attention", label: "A host needs attention", icon: <Wrench className="size-3.5" />, spec: () => newRule("hostAttention") },
];

function secs(n: number): string {
  if (n === 0) return "at once";
  if (n < 60) return `${n} s`;
  if (n < 3600) return `${Math.round(n / 60)} min`;
  if (n < 86400) return `${Math.round(n / 3600)} h`;
  return `${Math.round(n / 86400)} d`;
}

function kindSummary(k: RuleKind): ReactNode {
  switch (k.type) {
    case "machineOffline":
      return `Unreachable ${k.afterSecs === 0 ? "at all" : `for ${secs(k.afterSecs)}`}${k.recovery ? ", and when it's back" : ""}`;
    case "container": {
      const what = [
        k.stopped && (k.onlyFailures ? "crashes" : "stops"),
        k.restarting && "restarts",
        k.unhealthy && "turns unhealthy",
      ].filter(Boolean) as string[];
      const list = what.length > 1 ? `${what.slice(0, -1).join(", ")} or ${what[what.length - 1]}` : what[0];
      return `A container ${list}${k.recovery ? ", and when it recovers" : ""}`;
    }
    case "log": {
      const f = k.filter;
      const stream = f.streams === "any" ? "" : ` on ${f.streams}`;
      return (
        <>
          {f.regex ? "A line matches " : "A line contains "}
          {/* Shortened, so a long pattern leaves room for the rest of the line */}
          <code className="font-mono text-fg-muted" title={f.pattern}>
            {f.pattern.length > 40 ? `${f.pattern.slice(0, 40)}…` : f.pattern}
          </code>
          {stream}
          {f.exclude.length > 0 && `, with ${f.exclude.length === 1 ? "1 exception" : `${f.exclude.length} exceptions`}`} ·
          then quiet for {secs(k.cooldownSecs)}
        </>
      );
    }
    case "hostLogin":
      return `A login that isn't approved, or any on the console · then quiet for ${secs(k.cooldownSecs)}`;
    case "hostWatch":
      return "The host's collector stops or is gone, or its login history has a gap";
    case "hostFailedLogins":
      return `Logins that fail · then quiet for ${secs(k.cooldownSecs)}`;
    case "hostAttention": {
      const what = [
        k.restart && "a restart is needed",
        k.updates && "updates are waiting",
        k.units && "a service failed",
        k.lists && "package lists are old",
      ].filter(Boolean) as string[];
      return `The host: ${what.join(", ")}`;
    }
  }
}

function priorityTone(p: number) {
  return p >= 5 ? "bad" : p >= 4 ? "warn" : "neutral";
}

/** Why the rules don't fire, if they don't. */
function inactiveReason(s: NotificationSettings): string | null {
  if (!s.available) return "Notifications are off on this server, so these rules don't fire.";
  if (!s.token) return "Connect a Switchboard source above: until then these rules don't fire.";
  if (!s.enabled) return "Sending is switched off above, so these rules don't fire.";
  return null;
}

export function Notifications() {
  const [settings, setSettings] = useState<NotificationSettings | null>(null);
  const [history, setHistory] = useState<SentNotification[] | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<{ id: number | null; spec: RuleSpec } | null>(null);
  const [deleting, setDeleting] = useState<{ id: number; name: string } | null>(null);
  const [busyRule, setBusyRule] = useState<number | null>(null);
  const machines = useMachines();

  const loadHistory = useCallback(() => {
    api
      .notificationHistory()
      .then(setHistory)
      .catch(() => setHistory((h) => h ?? []));
  }, []);
  const load = useCallback(() => {
    api
      .notifications()
      .then((s) => {
        setSettings(s);
        setLoadError(null);
      })
      .catch((e) => setLoadError(e.message));
    loadHistory();
  }, [loadHistory]);
  useEffect(load, [load]);
  // What is sent arrives from the server on its own.
  useEffect(() => {
    const t = setInterval(() => document.visibilityState === "visible" && loadHistory(), 15_000);
    return () => clearInterval(t);
  }, [loadHistory]);

  if (!settings)
    return loadError ? (
      <ErrorNote error={loadError} />
    ) : (
      <div className="flex justify-center py-12">
        <Spinner />
      </div>
    );

  const setRule = (id: number, spec: RuleSpec) =>
    setSettings((s) => s && { ...s, rules: s.rules.map((r) => (r.id === id ? { id, spec } : r)) });

  const toggleRule = async (id: number, spec: RuleSpec, enabled: boolean) => {
    setError(null);
    setBusyRule(id);
    setRule(id, { ...spec, enabled });
    try {
      await api.updateRule(id, { ...spec, enabled });
    } catch (e) {
      setRule(id, spec);
      setError(`Couldn't turn "${spec.name}" ${enabled ? "on" : "off"}: ${(e as Error).message}`);
    } finally {
      setBusyRule(null);
    }
  };

  const full = settings.rules.length >= settings.maxRules;
  const inactive = inactiveReason(settings);
  const ruleNames = new Map(settings.rules.map((r) => [r.id, r.spec?.name]));

  return (
    <div className="space-y-10">
      <Connection settings={settings} onChanged={load} />

      <section className="space-y-4">
        <SectionHeader
          title="Rules"
          description="What to be told about, where, and how loudly. Each rule has its own machines, containers and priority."
        />
        <div className="space-y-2">
          <div className="text-xs font-medium text-fg-muted">New rule</div>
          <div className="flex flex-wrap gap-2">
            {PRESETS.map((p) => (
              <Button key={p.id} icon={p.icon} onClick={() => setEditing({ id: null, spec: p.spec() })} disabled={full}>
                {p.label}
              </Button>
            ))}
          </div>
          {full && (
            <p className="text-xs text-fg-faint">
              That's the most rules there can be ({settings.maxRules}). Delete one to add another.
            </p>
          )}
        </div>
        {inactive && settings.rules.length > 0 && (
          <div className="flex items-start gap-2.5 rounded-md border border-warn/30 bg-warn/5 px-3.5 py-2.5 text-[13px] text-fg-muted">
            <AlertTriangle className="mt-0.5 size-3.5 shrink-0 text-warn" />
            {inactive}
          </div>
        )}
        <ErrorNote error={error} />
        <Card className="overflow-hidden">
          {settings.rules.length === 0 ? (
            <EmptyState icon={<Bell className="size-5" />} title="No rules yet">
              Start from one of the buttons above.
            </EmptyState>
          ) : (
            <ul className="divide-y divide-line">
              {settings.rules.map(({ id, spec }) =>
                spec ? (
                  <RuleRow
                    key={id}
                    spec={spec}
                    machines={machines}
                    busy={busyRule === id}
                    onToggle={(enabled) => toggleRule(id, spec, enabled)}
                    onEdit={() => setEditing({ id, spec })}
                    onDelete={() => setDeleting({ id, name: spec.name })}
                  />
                ) : (
                  <li key={id} className="flex items-center gap-3 px-5 py-3.5">
                    <AlertTriangle className="size-4 shrink-0 text-warn" />
                    <span className="flex-1 text-[13px] text-fg-muted">
                      Rule {id} was saved by a newer release and can't be read here. It never fires.
                    </span>
                    <IconButton
                      label="Delete"
                      onClick={() => setDeleting({ id, name: `Rule ${id}` })}
                      className="hover:!text-bad"
                    >
                      <Trash2 className="size-3.5" />
                    </IconButton>
                  </li>
                ),
              )}
            </ul>
          )}
        </Card>
        <p className="max-w-2xl text-xs leading-relaxed text-fg-faint">
          Machines and containers are checked at every poll, whether anyone has this page open or not. For log rules,
          Driftwatch follows the logs of the running containers they cover, and only while notifications are on.
        </p>
      </section>

      <History history={history} ruleNames={ruleNames} onRefresh={loadHistory} />

      {editing && (
        <RuleDialog
          key={editing.id ?? "new"}
          initial={editing.spec}
          isNew={editing.id === null}
          machines={machines}
          onClose={() => setEditing(null)}
          onSave={async (spec) => {
            if (editing.id === null) await api.createRule(spec);
            else await api.updateRule(editing.id, spec);
            setEditing(null);
            load();
          }}
        />
      )}
      {deleting && (
        <Modal
          open
          onClose={() => setDeleting(null)}
          title={`Delete "${deleting.name}"?`}
          description="It stops at once. Notifications it already sent stay in the history."
        >
          <ModalActions>
            <Button variant="ghost" onClick={() => setDeleting(null)}>
              Cancel
            </Button>
            <Button
              variant="danger"
              icon={<Trash2 className="size-3.5" />}
              onClick={async () => {
                const { id } = deleting;
                setDeleting(null);
                setError(null);
                try {
                  await api.deleteRule(id);
                } catch (e) {
                  setError((e as Error).message);
                }
                load();
              }}
            >
              Delete rule
            </Button>
          </ModalActions>
        </Modal>
      )}
    </div>
  );
}

function Connection({ settings, onChanged }: { settings: NotificationSettings; onChanged: () => void }) {
  const [token, setToken] = useState("");
  const [replacing, setReplacing] = useState(false);
  const [disconnecting, setDisconnecting] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  // The switches move at once; the server's answer settles them.
  const [enabled, setEnabled] = useState(settings.enabled);
  const [link, setLink] = useState(settings.link);
  useEffect(() => setEnabled(settings.enabled), [settings.enabled]);
  useEffect(() => setLink(settings.link), [settings.link]);
  useEffect(() => {
    if (!note) return;
    const t = setTimeout(() => setNote(null), 6000);
    return () => clearTimeout(t);
  }, [note]);

  const run = async (what: string, fn: () => Promise<unknown>, done?: string, undo?: () => void) => {
    setBusy(what);
    setError(null);
    setNote(null);
    try {
      await fn();
      if (done) setNote(done);
      onChanged();
    } catch (e) {
      undo?.();
      setError((e as Error).message);
    } finally {
      setBusy(null);
    }
  };

  const connected = !!settings.token;
  const showForm = !connected || replacing;

  return (
    <section className="space-y-4">
      <SectionHeader
        title="Switchboard"
        description="Driftwatch sends its notifications to a Switchboard source, which routes them on to Discord, your phone and so on."
      />
      {!settings.available ? (
        <Card className="px-5 py-4 text-[13px] leading-relaxed text-fg-muted">
          Notifications are off on this server. Set <Code>DRIFTWATCH_SWITCHBOARD_URL</Code> to Switchboard's address
          (such as <Code>http://switchboard:8080</Code>) in the control server's compose file, then come back here to
          add a source token.
        </Card>
      ) : (
        <Card className="divide-y divide-line">
          <div className="flex flex-wrap items-center gap-x-4 gap-y-3 px-5 py-4">
            <div
              className={cx(
                "flex size-8 shrink-0 items-center justify-center rounded-md border",
                connected ? "border-ok/30 text-ok" : "border-line-strong text-fg-faint",
              )}
            >
              {connected ? <CheckCircle2 className="size-4" /> : <Unplug className="size-4" />}
            </div>
            <div className="min-w-0 flex-1">
              <div className="flex flex-wrap items-center gap-2 text-[13px] font-medium text-fg">
                {connected ? "Connected" : "Not connected"}
                {settings.token && <Badge className="font-mono">sb_…{settings.token.hint}</Badge>}
              </div>
              <div className="mt-0.5 break-all font-mono text-xs text-fg-faint">{settings.url}</div>
            </div>
            {connected && (
              <div className="flex flex-wrap gap-2">
                <Button
                  icon={<Send className="size-3.5" />}
                  loading={busy === "test"}
                  onClick={() => run("test", api.testNotification, "Sent. Check where this source is routed.")}
                >
                  Send a test
                </Button>
                {!replacing && (
                  <Button variant="ghost" icon={<KeyRound className="size-3.5" />} onClick={() => setReplacing(true)}>
                    Replace token
                  </Button>
                )}
                <Button
                  variant="ghost"
                  icon={<Unplug className="size-3.5" />}
                  loading={busy === "disconnect"}
                  onClick={() => setDisconnecting(true)}
                >
                  Disconnect
                </Button>
              </div>
            )}
          </div>
          {showForm && (
            <form
              className="px-5 py-4"
              onSubmit={(e) => {
                e.preventDefault();
                run(
                  "connect",
                  async () => {
                    await api.setSwitchboardToken(token);
                    setToken("");
                    setReplacing(false);
                  },
                  "Connected: Switchboard took the hello message.",
                );
              }}
            >
              <Field
                label={connected ? "New source token" : "Source token"}
                hint="In Switchboard, add a source for Driftwatch, save the graph and make a token. It is stored here and never shown again."
              >
                <div className="flex flex-wrap gap-2">
                  <Input
                    type="password"
                    autoComplete="off"
                    spellCheck={false}
                    autoFocus={replacing}
                    placeholder="sb_…"
                    className="min-w-[14rem] flex-1 [&_input]:font-mono"
                    value={token}
                    onChange={(e) => setToken(e.target.value)}
                  />
                  <Button type="submit" variant="primary" loading={busy === "connect"} disabled={!token.trim()}>
                    {connected ? "Replace" : "Connect"}
                  </Button>
                  {replacing && (
                    <Button
                      variant="ghost"
                      onClick={() => {
                        setReplacing(false);
                        setToken("");
                      }}
                    >
                      Cancel
                    </Button>
                  )}
                </div>
              </Field>
            </form>
          )}
          <div className="space-y-4 px-5 py-4">
            <Toggle
              checked={enabled}
              disabled={!connected || busy === "enabled"}
              onChange={(v) => {
                setEnabled(v);
                run("enabled", () => api.updateNotificationSettings({ enabled: v }), undefined, () => setEnabled(!v));
              }}
              label="Send notifications"
              hint={
                connected
                  ? "Off: nothing is looked at or sent, and the token and rules stay as they are."
                  : "Connect a source first."
              }
            />
            <Toggle
              checked={link}
              disabled={!connected || busy === "link"}
              onChange={(v) => {
                setLink(v);
                run("link", () => api.updateNotificationSettings({ link: v }), undefined, () => setLink(!v));
              }}
              label="Link to Driftwatch"
              hint="Each notification links to the machine or container's page here."
            />
          </div>
        </Card>
      )}
      <ErrorNote error={error} />
      {note && (
        <p className="flex items-center gap-1.5 text-[13px] text-ok">
          <CheckCircle2 className="size-3.5" />
          {note}
        </p>
      )}
      {disconnecting && (
        <Modal
          open
          onClose={() => setDisconnecting(false)}
          title="Disconnect from Switchboard?"
          description="Nothing is sent until a token is added again. The token can't be shown again, so you'll need it from Switchboard (or a new one). The rules stay."
        >
          <ModalActions>
            <Button variant="ghost" onClick={() => setDisconnecting(false)}>
              Cancel
            </Button>
            <Button
              variant="danger"
              icon={<Unplug className="size-3.5" />}
              onClick={() => {
                setDisconnecting(false);
                setReplacing(false);
                run("disconnect", api.removeSwitchboardToken);
              }}
            >
              Disconnect
            </Button>
          </ModalActions>
        </Modal>
      )}
    </section>
  );
}

function RuleRow({
  spec,
  machines,
  busy,
  onToggle,
  onEdit,
  onDelete,
}: {
  spec: RuleSpec;
  machines: Machine[] | null;
  busy: boolean;
  onToggle: (enabled: boolean) => void;
  onEdit: () => void;
  onDelete: () => void;
}) {
  const scope = scopeSummary(spec.machines, spec.containers, machines);
  const Icon = KIND_ICON[spec.kind.type];
  return (
    <li className="group flex items-center gap-4 px-5 py-3.5">
      <Icon className={cx("size-4 shrink-0 text-fg-faint", !spec.enabled && "opacity-40")} />
      <button
        type="button"
        onClick={onEdit}
        className={cx("min-w-0 flex-1 rounded text-left", !spec.enabled && "opacity-50")}
      >
        <div className="flex min-w-0 items-center gap-2">
          <span className="truncate text-[13px] font-medium text-fg group-hover:underline">{spec.name}</span>
          <Badge tone={priorityTone(spec.priority)}>P{spec.priority}</Badge>
          {!spec.enabled && <Badge>Off</Badge>}
        </div>
        <div className="mt-1 truncate text-xs text-fg-faint">{kindSummary(spec.kind)}</div>
        <div className="mt-0.5 truncate text-xs text-fg-faint">
          {scope.machines}
          {usesContainers(spec.kind.type) && <> · {scope.containers}</>}
        </div>
      </button>
      <div className="flex shrink-0 items-center gap-1">
        <Switch
          checked={spec.enabled}
          disabled={busy}
          onChange={onToggle}
          label={spec.enabled ? `Turn "${spec.name}" off` : `Turn "${spec.name}" on`}
          className="mr-2"
        />
        <IconButton label="Edit" onClick={onEdit}>
          <Pencil className="size-3.5" />
        </IconButton>
        <IconButton label="Delete" onClick={onDelete} className="hover:!text-bad">
          <Trash2 className="size-3.5" />
        </IconButton>
      </div>
    </li>
  );
}

const WAITS = [0, 30, 60, 120, 300, 900, 3600];
const COOLDOWNS = [10, 60, 300, 600, 900, 3600, 21600, 86400];

function choices(list: number[], current: number) {
  return [...new Set([...list, current])].sort((a, b) => a - b);
}

const TYPES: { value: KindType; title: string; hint: string }[] = [
  { value: "machineOffline", title: "A machine is offline", hint: "Driftwatch can't reach it" },
  { value: "container", title: "A container changes", hint: "Stops, restarts, unhealthy" },
  { value: "log", title: "A log line matches", hint: "Text or a regex" },
  { value: "hostLogin", title: "An unknown login", hint: "SSH not approved, or console" },
  { value: "hostWatch", title: "A host is unwatched", hint: "Collector stopped, history gap" },
  { value: "hostFailedLogins", title: "Logins fail", hint: "Counted, then sent as one" },
  { value: "hostAttention", title: "A host needs attention", hint: "Restart, updates, services" },
];

/** What keeps the rule from being saved, in words, if anything. */
function problem(spec: RuleSpec): string | null {
  if (!spec.name.trim()) return "Give the rule a name.";
  const k = spec.kind;
  if (k.type === "container" && !(k.stopped || k.restarting || k.unhealthy))
    return "Choose what to be told about: it stops, restarts, or its health check fails.";
  if (k.type === "log" && !k.filter.pattern.trim()) return "Give the text or pattern to look for.";
  if (!scopeOk(spec.machines)) return "Choose at least one machine, or all of them.";
  if (k.type === "hostAttention" && !(k.restart || k.updates || k.units || k.lists))
    return "Choose what to be told about: a restart, updates, services or old package lists.";
  if (usesContainers(k.type)) {
    if (!scopeOk(spec.containers)) return "Give at least one container name, or choose all of them.";
    if (spec.containers?.some((p) => !validPattern(p)))
      return "Container patterns may only hold letters, digits, _ . - and the wildcards * ?";
  }
  return null;
}

/** As the server allows (`filter::MAX_EXCLUDES`). */
const MAX_EXCLUDES = 20;

/** The lines a log rule skips although they match: a list, each with its own switches. */
function Exceptions({ value, onChange }: { value: Exclude[]; onChange: (v: Exclude[]) => void }) {
  // The row just added, to focus it.
  const [added, setAdded] = useState<number | null>(null);
  const update = (i: number, p: Partial<Exclude>) => onChange(value.map((e, j) => (j === i ? { ...e, ...p } : e)));
  const add = () => {
    setAdded(value.length);
    onChange([...value, { text: "", regex: false, caseSensitive: false }]);
  };
  const flag = (on: boolean) =>
    cx(
      "inline-flex h-8 shrink-0 items-center gap-1.5 rounded-md border px-2 text-xs transition-colors duration-100",
      on
        ? "border-accent bg-accent-soft text-fg"
        : "border-line-strong bg-raised text-fg-faint hover:bg-hover hover:text-fg",
    );
  return (
    <Field
      group
      label="Except lines with"
      hint={
        value.length > 0 ? (
          <>
            A line is skipped if it contains any of these. Each is plain text and ignores case, unless you turn on{" "}
            <b className="font-medium text-fg-muted">Regex</b> (Rust syntax, matched anywhere in the line) or{" "}
            <b className="font-medium text-fg-muted">Match case</b> for it.
          </>
        ) : (
          "Optional. Lines that also contain one of these texts or patterns are skipped."
        )
      }
    >
      <div className="space-y-2">
        {value.map((e, i) => (
          <div key={i} className="flex items-center gap-1.5">
            <Input
              className="min-w-0 flex-1 [&_input]:font-mono"
              value={e.text}
              spellCheck={false}
              autoFocus={added === i}
              aria-label={`Exception ${i + 1}`}
              placeholder={e.regex ? String.raw`retry \d+/\d+` : "unexpected EOF"}
              onChange={(ev) => update(i, { text: ev.target.value })}
            />
            <button
              type="button"
              aria-pressed={e.regex}
              title="Regular expression (Rust syntax). Off: plain text, found anywhere in the line."
              className={flag(e.regex)}
              onClick={() => update(i, { regex: !e.regex })}
            >
              <Regex className="size-3.5" />
              Regex
            </button>
            <button
              type="button"
              aria-pressed={e.caseSensitive}
              title="Match upper and lower case exactly. Off: case is ignored."
              className={flag(e.caseSensitive)}
              onClick={() => update(i, { caseSensitive: !e.caseSensitive })}
            >
              <CaseSensitive className="size-3.5" />
              Match case
            </button>
            <IconButton label="Remove this exception" onClick={() => onChange(value.filter((_, j) => j !== i))}>
              <X className="size-3.5" />
            </IconButton>
          </div>
        ))}
        <Button
          size="sm"
          variant="ghost"
          icon={<Plus className="size-3.5" />}
          disabled={value.length >= MAX_EXCLUDES}
          onClick={add}
        >
          {value.length === 0 ? "Add an exception" : "Add another"}
        </Button>
      </div>
    </Field>
  );
}

function RuleDialog({
  initial,
  isNew,
  machines,
  onClose,
  onSave,
}: {
  initial: RuleSpec;
  isNew: boolean;
  machines: Machine[] | null;
  onClose: () => void;
  onSave: (spec: RuleSpec) => Promise<void>;
}) {
  const [spec, setSpec] = useState<RuleSpec>(initial);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const set = (p: Partial<RuleSpec>) => setSpec((s) => ({ ...s, ...p }));
  const setKind = (k: RuleKind) => set({ kind: k });
  const k = spec.kind;

  const changeType = (type: KindType) => {
    if (type === k.type) return;
    const was = DEFAULTS[k.type]();
    const next = DEFAULTS[type]();
    setSpec((s) => ({
      ...s,
      kind: next.kind,
      // A name and priority still as the old type started them follow the type.
      name: !s.name.trim() || s.name === was.name ? next.name : s.name,
      priority: s.priority === was.priority ? next.priority : s.priority,
      containers: usesContainers(type) ? s.containers : null,
    }));
    setError(null);
  };

  const dirty = JSON.stringify(spec) !== JSON.stringify(initial);

  return (
    <Modal
      open
      wide
      persistent={dirty}
      onClose={onClose}
      title={isNew ? "New notification rule" : `Edit "${initial.name}"`}
      description="Notifications go to your Switchboard source, which decides where they end up."
    >
      <form
        className="space-y-6"
        noValidate
        onSubmit={async (e) => {
          e.preventDefault();
          const p = problem(spec);
          if (p) {
            setError(p);
            return;
          }
          setSaving(true);
          setError(null);
          try {
            await onSave({ ...spec, name: spec.name.trim() });
          } catch (err) {
            setError((err as Error).message);
            setSaving(false);
          }
        }}
      >
        <div className="grid gap-4 sm:grid-cols-[1fr_11rem]">
          <Field label="Name" hint={k.type === "log" ? "Notification titles start with it." : undefined}>
            <Input
              value={spec.name}
              autoFocus={isNew}
              maxLength={64}
              placeholder={k.type === "log" ? "Payment errors" : undefined}
              onChange={(e) => set({ name: e.target.value })}
            />
          </Field>
          <Field label="Priority" hint="Switchboard's 1 to 5.">
            <Select
              className="h-8 w-full text-[13px]"
              value={spec.priority}
              onChange={(e) => set({ priority: Number(e.target.value) })}
            >
              {PRIORITIES.map((p) => (
                <option key={p.value} value={p.value}>
                  {p.label}
                </option>
              ))}
            </Select>
          </Field>
        </div>

        <Field group label="When">
          <div className="grid gap-2 sm:grid-cols-3">
            {TYPES.map((t) => {
              const Icon = KIND_ICON[t.value];
              const on = k.type === t.value;
              return (
                <button
                  key={t.value}
                  type="button"
                  aria-pressed={on}
                  onClick={() => changeType(t.value)}
                  className={cx(
                    "flex items-start gap-2.5 rounded-md border px-3 py-2.5 text-left transition-colors duration-100",
                    on ? "border-accent bg-accent-soft" : "border-line-strong hover:bg-hover",
                  )}
                >
                  <Icon className={cx("mt-0.5 size-3.5 shrink-0", on ? "text-accent" : "text-fg-faint")} />
                  <span className="min-w-0">
                    <span className="block text-[13px] font-medium text-fg">{t.title}</span>
                    <span className="block text-xs text-fg-faint">{t.hint}</span>
                  </span>
                </button>
              );
            })}
          </div>
          <div className="mt-3 rounded-md border border-line bg-panel p-4">
            {k.type === "machineOffline" && (
              <div className="space-y-4">
                <Field
                  label="After it has been unreachable for"
                  hint="So a short blip says nothing."
                >
                  <Select
                    className="h-8 w-40 text-[13px]"
                    value={k.afterSecs}
                    onChange={(e) => setKind({ ...k, afterSecs: Number(e.target.value) })}
                  >
                    {choices(WAITS, k.afterSecs).map((s) => (
                      <option key={s} value={s}>
                        {secs(s)}
                      </option>
                    ))}
                  </Select>
                </Field>
                <Checkbox
                  checked={k.recovery}
                  onChange={(recovery) => setKind({ ...k, recovery })}
                  label="Also when it is back online"
                />
              </div>
            )}

            {k.type === "container" && (
              <div className="space-y-3">
                <Checkbox checked={k.stopped} onChange={(stopped) => setKind({ ...k, stopped })} label="It stops" />
                <div className="pl-6">
                  <Checkbox
                    checked={k.stopped && k.onlyFailures}
                    disabled={!k.stopped}
                    onChange={(onlyFailures) => setKind({ ...k, onlyFailures })}
                    label="Only when it fails"
                    hint="Exit codes 0 and 143 (a clean stop, as from docker stop or a redeploy) don't count. 137 does: it is a kill, also by the out-of-memory killer."
                  />
                </div>
                <Checkbox
                  checked={k.restarting}
                  onChange={(restarting) => setKind({ ...k, restarting })}
                  label="It restarts"
                  hint="Docker is restarting it, or it restarted since the last poll."
                />
                <Checkbox
                  checked={k.unhealthy}
                  onChange={(unhealthy) => setKind({ ...k, unhealthy })}
                  label="Its health check fails"
                />
                <div className="border-t border-line pt-3">
                  <Checkbox
                    checked={k.recovery}
                    onChange={(recovery) => setKind({ ...k, recovery })}
                    label="Also when it runs well again"
                    hint="After a minute up (and not unhealthy). Until then the rule doesn't repeat itself for that container."
                  />
                </div>
              </div>
            )}

            {k.type === "log" && (
              <div className="space-y-4">
                <Field
                  label={k.filter.regex ? "Regular expression" : "Text"}
                  hint={
                    k.filter.regex ? (
                      <>
                        Rust regex syntax, such as <Code>{String.raw`\b(error|panic)\b`}</Code>.
                      </>
                    ) : (
                      "Found anywhere in the line, as typed."
                    )
                  }
                >
                  <Input
                    className="[&_input]:font-mono"
                    value={k.filter.pattern}
                    spellCheck={false}
                    autoFocus={isNew && !k.filter.pattern && !!spec.name}
                    placeholder={k.filter.regex ? String.raw`\btimeout\b` : "connection refused"}
                    onChange={(e) => setKind({ ...k, filter: { ...k.filter, pattern: e.target.value } })}
                  />
                </Field>
                <div className="flex flex-wrap gap-x-6 gap-y-2">
                  <Checkbox
                    checked={k.filter.regex}
                    onChange={(regex) => setKind({ ...k, filter: { ...k.filter, regex } })}
                    label="Regular expression"
                  />
                  <Checkbox
                    checked={k.filter.caseSensitive}
                    onChange={(caseSensitive) => setKind({ ...k, filter: { ...k.filter, caseSensitive } })}
                    label="Match case"
                  />
                </div>
                <Exceptions
                  value={k.filter.exclude}
                  onChange={(exclude) => setKind({ ...k, filter: { ...k.filter, exclude } })}
                />
                <div className="flex flex-wrap gap-x-6 gap-y-4">
                  <Field group label="Output">
                    <Segmented
                      className="h-8"
                      value={k.filter.streams}
                      onChange={(streams) => setKind({ ...k, filter: { ...k.filter, streams } })}
                      items={[
                        { value: "any", label: "Both" },
                        { value: "stdout", label: "stdout" },
                        { value: "stderr", label: "stderr" },
                      ]}
                    />
                  </Field>
                  <Field label="Then quiet for">
                    <Select
                      className="h-8 w-32 text-[13px]"
                      value={k.cooldownSecs}
                      onChange={(e) => setKind({ ...k, cooldownSecs: Number(e.target.value) })}
                    >
                      {choices(COOLDOWNS, k.cooldownSecs).map((s) => (
                        <option key={s} value={s}>
                          {secs(s)}
                        </option>
                      ))}
                    </Select>
                  </Field>
                </div>
                <p className="-mt-1 text-xs leading-relaxed text-fg-faint">
                  After a notification, more matches in the same container are counted for this long and sent as one.
                </p>
                <div className="border-t border-line pt-4">
                  <Checkbox
                    checked={k.includeLine}
                    onChange={(includeLine) => setKind({ ...k, includeLine })}
                    label="Put the line in the notification"
                    hint="Turn off if logs may hold secrets: notifications are kept by Switchboard and shown wherever it sends them."
                  />
                </div>
              </div>
            )}

            {(k.type === "hostLogin" || k.type === "hostFailedLogins") && (
              <div className="space-y-4">
                <Field
                  label="Then quiet for"
                  hint={
                    k.type === "hostLogin"
                      ? "More logins with the same user, key and address are counted for this long and sent as one. Approve logins under Settings → Logins."
                      : "More failures on the same machine are counted for this long and sent as one."
                  }
                >
                  <Select
                    className="h-8 w-32 text-[13px]"
                    value={k.cooldownSecs}
                    onChange={(e) => setKind({ ...k, cooldownSecs: Number(e.target.value) })}
                  >
                    {choices(COOLDOWNS, k.cooldownSecs).map((s) => (
                      <option key={s} value={s}>
                        {secs(s)}
                      </option>
                    ))}
                  </Select>
                </Field>
                <Checkbox
                  checked={k.includeDetails}
                  onChange={(includeDetails) => setKind({ ...k, includeDetails })}
                  label={k.type === "hostLogin" ? "Put the address and key in the notification" : "Put user names and addresses in the notification"}
                  hint="Notifications are kept by Switchboard and shown wherever it sends them."
                />
              </div>
            )}

            {k.type === "hostWatch" && (
              <p className="text-[13px] leading-relaxed text-fg-muted">
                When the collector on a host stands still for 2 minutes while the machine is online, when its data is
                gone or can't be read, and when its login history was reset or has a gap. Machines that never had a
                collector say nothing.
              </p>
            )}

            {k.type === "hostAttention" && (
              <div className="space-y-3">
                <Checkbox checked={k.restart} onChange={(restart) => setKind({ ...k, restart })} label="It needs a restart" />
                <Checkbox
                  checked={k.updates}
                  onChange={(updates) => setKind({ ...k, updates })}
                  label="Updates are waiting"
                  hint="Once per version."
                />
                <Checkbox
                  checked={k.units}
                  onChange={(units) => setKind({ ...k, units })}
                  label="A service failed"
                  hint="Once, until it has been well for 10 minutes."
                />
                <Checkbox
                  checked={k.lists}
                  onChange={(lists) => setKind({ ...k, lists })}
                  label="Its package lists are more than 3 days old"
                />
              </div>
            )}
          </div>
        </Field>

        <div className="grid gap-5 sm:grid-cols-2">
          <MachineScope value={spec.machines} onChange={(machines) => set({ machines })} machines={machines} />
          {usesContainers(k.type) && (
            <ContainerScope
              value={spec.containers}
              onChange={(containers) => set({ containers })}
              machines={machines}
              machineScope={spec.machines}
            />
          )}
        </div>

        <Toggle checked={spec.enabled} onChange={(enabled) => set({ enabled })} label="Rule is on" />
        <ErrorNote error={error} />
        <ModalActions>
          <Button variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" loading={saving}>
            {isNew ? "Add rule" : "Save"}
          </Button>
        </ModalActions>
      </form>
    </Modal>
  );
}

function History({
  history,
  ruleNames,
  onRefresh,
}: {
  history: SentNotification[] | null;
  ruleNames: Map<number, string | undefined>;
  onRefresh: () => void;
}) {
  return (
    <section className="space-y-4">
      <SectionHeader
        title="Sent"
        description="The latest notifications, newest first. Tests aren't listed."
        actions={
          <Button size="sm" variant="ghost" icon={<RefreshCw className="size-3.5" />} onClick={onRefresh}>
            Refresh
          </Button>
        }
      />
      <Card className="overflow-hidden">
        {history === null ? (
          <div className="flex justify-center py-10">
            <Spinner />
          </div>
        ) : history.length === 0 ? (
          <EmptyState icon={<Send className="size-5" />} title="Nothing sent yet">
            What the rules send shows up here.
          </EmptyState>
        ) : (
          <ul className="max-h-[32rem] divide-y divide-line overflow-y-auto">
            {history.map((n) => {
              const rule = n.ruleId !== null ? ruleNames.get(n.ruleId) : undefined;
              return (
                <li key={n.id} className="px-5 py-3">
                  <div className="flex items-center gap-2">
                    <span className="min-w-0 flex-1 truncate text-[13px] font-medium text-fg" title={n.title}>
                      {n.title}
                    </span>
                    <Badge tone={priorityTone(n.priority)}>P{n.priority}</Badge>
                    <Badge tone={n.status === "sent" ? "ok" : n.status === "failed" ? "bad" : n.code ? "warn" : "neutral"}>
                      {n.status === "failed" && n.code
                        ? `failed: ${n.code}`
                        : n.status === "pending" && n.code
                          ? `trying again: ${n.code}`
                          : n.status}
                    </Badge>
                    <span className="w-16 shrink-0 text-right text-xs text-fg-faint" title={formatDate(n.at)}>
                      {relativeTime(n.at)}
                    </span>
                  </div>
                  {n.body && (
                    <div className="mt-1 line-clamp-3 whitespace-pre-wrap break-all font-mono text-xs leading-relaxed text-fg-muted">
                      {n.body}
                    </div>
                  )}
                  {n.ruleId !== null && (
                    <div className="mt-1 text-xs text-fg-faint">
                      {rule ? `Rule "${rule}"` : "A rule since deleted"}
                    </div>
                  )}
                </li>
              );
            })}
          </ul>
        )}
      </Card>
    </section>
  );
}
