import { Bell, BellOff, Container, FileSearch, Pencil, Plus, Send, Server, Trash2, Unplug } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { api } from "../../lib/api";
import { relativeTime } from "../../lib/format";
import type { Machine, NotificationSettings, RuleKind, RuleSpec, SentNotification } from "../../lib/types";
import {
  Badge,
  Button,
  Card,
  Checkbox,
  Code,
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
  Toggle,
} from "../ui";
import { ContainerScope, MachineScope, scopeSummary, useMachines } from "./Scope";

const PRIORITIES = [
  { value: 1, label: "1 · Noise" },
  { value: 2, label: "2 · Low" },
  { value: 3, label: "3 · Normal" },
  { value: 4, label: "4 · High" },
  { value: 5, label: "5 · Urgent" },
];

const ERROR_PATTERN = String.raw`\b(error|panic|fatal|exception)\b`;

const PRESETS: { id: string; label: string; icon: React.ReactNode; spec: () => RuleSpec }[] = [
  {
    id: "offline",
    label: "A machine goes offline",
    icon: <Server className="size-3.5" />,
    spec: () => ({
      name: "Machine offline",
      enabled: true,
      priority: 5,
      machines: null,
      containers: null,
      kind: { type: "machineOffline", afterSecs: 120, recovery: true },
    }),
  },
  {
    id: "crash",
    label: "A container crashes",
    icon: <Container className="size-3.5" />,
    spec: () => ({
      name: "Container crashed",
      enabled: true,
      priority: 4,
      machines: null,
      containers: null,
      kind: { type: "container", stopped: true, onlyFailures: true, unhealthy: true, restarting: true, recovery: true },
    }),
  },
  {
    id: "errors",
    label: "Errors in the logs",
    icon: <FileSearch className="size-3.5" />,
    spec: () => ({
      name: "Errors",
      enabled: true,
      priority: 3,
      machines: null,
      containers: null,
      kind: {
        type: "log",
        filter: { pattern: ERROR_PATTERN, regex: true, caseSensitive: false, exclude: "", streams: "any" },
        cooldownSecs: 600,
        includeLine: true,
      },
    }),
  },
  {
    id: "text",
    label: "A log line contains…",
    icon: <FileSearch className="size-3.5" />,
    spec: () => ({
      name: "",
      enabled: true,
      priority: 3,
      machines: null,
      containers: null,
      kind: {
        type: "log",
        filter: { pattern: "", regex: false, caseSensitive: false, exclude: "", streams: "any" },
        cooldownSecs: 300,
        includeLine: true,
      },
    }),
  },
];

function secs(n: number): string {
  if (n === 0) return "at once";
  if (n < 60) return `${n} s`;
  if (n < 3600) return `${Math.round(n / 60)} min`;
  if (n < 86400) return `${Math.round(n / 3600)} h`;
  return `${Math.round(n / 86400)} d`;
}

function kindSummary(k: RuleKind): string {
  switch (k.type) {
    case "machineOffline":
      return `Offline for ${secs(k.afterSecs)}${k.recovery ? ", and back" : ""}`;
    case "container": {
      const what = [
        k.stopped && (k.onlyFailures ? "crashes" : "stops"),
        k.restarting && "restarts",
        k.unhealthy && "turns unhealthy",
      ].filter(Boolean);
      return `Container ${what.join(", ")}${k.recovery ? ", and recovers" : ""}`;
    }
    case "log": {
      const f = k.filter;
      const stream = f.streams === "any" ? "" : ` on ${f.streams}`;
      return `${f.regex ? "Matches" : "Contains"} ${f.pattern}${stream} · quiet for ${secs(k.cooldownSecs)}`;
    }
  }
}

export function Notifications() {
  const [settings, setSettings] = useState<NotificationSettings | null>(null);
  const [history, setHistory] = useState<SentNotification[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<{ id: number | null; spec: RuleSpec } | null>(null);
  const [deleting, setDeleting] = useState<{ id: number; name: string } | null>(null);
  const machines = useMachines();

  const load = useCallback(() => {
    api
      .notifications()
      .then(setSettings)
      .catch((e) => setError(e.message));
    api
      .notificationHistory()
      .then(setHistory)
      .catch(() => setHistory([]));
  }, []);
  useEffect(load, [load]);

  const run = async (fn: () => Promise<unknown>) => {
    setError(null);
    try {
      await fn();
      load();
    } catch (e) {
      setError((e as Error).message);
    }
  };

  if (!settings)
    return error ? (
      <ErrorNote error={error} />
    ) : (
      <div className="flex justify-center py-12">
        <Spinner />
      </div>
    );

  return (
    <div className="space-y-10">
      <Connection settings={settings} onChanged={load} />
      <ErrorNote error={error} />

      <div className="space-y-4">
        <SectionHeader
          title="Rules"
          description="What to be told about, where, and how loudly. Every rule has its own machines, containers and priority."
        />
        <div className="flex flex-wrap gap-2">
          {PRESETS.map((p) => (
            <Button
              key={p.id}
              icon={p.id === "text" ? <Plus className="size-3.5" /> : p.icon}
              onClick={() => setEditing({ id: null, spec: p.spec() })}
              disabled={settings.rules.length >= settings.maxRules}
            >
              {p.label}
            </Button>
          ))}
        </div>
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
                    onToggle={(enabled) => run(() => api.updateRule(id, { ...spec, enabled }))}
                    onEdit={() => setEditing({ id, spec })}
                    onDelete={() => setDeleting({ id, name: spec.name })}
                  />
                ) : (
                  <li key={id} className="flex items-center gap-3 px-4 py-3">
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
        <p className="text-xs leading-relaxed text-fg-faint">
          Machines and containers are checked at every poll, whether anyone has this page open or not. For log rules,
          Driftwatch follows the logs of the running containers they cover, and only while notifications are on.
        </p>
      </div>

      <History history={history} />

      {editing && (
        <RuleDialog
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
        <Modal open onClose={() => setDeleting(null)} title={`Delete "${deleting.name}"?`}>
          <ModalActions>
            <Button variant="ghost" onClick={() => setDeleting(null)}>
              Cancel
            </Button>
            <Button
              variant="danger"
              icon={<Trash2 className="size-3.5" />}
              onClick={() => {
                const id = deleting.id;
                setDeleting(null);
                run(() => api.deleteRule(id));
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
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);

  const run = async (what: string, fn: () => Promise<unknown>, done?: string) => {
    setBusy(what);
    setError(null);
    setNote(null);
    try {
      await fn();
      if (done) setNote(done);
      onChanged();
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="space-y-4">
      <SectionHeader
        title="Switchboard"
        description="Driftwatch sends its notifications to a Switchboard source, which routes them on to Discord, your phone and so on."
      />
      {!settings.available ? (
        <Card className="px-4 py-3 text-[13px] leading-relaxed text-fg-muted">
          Notifications are off on this server. Set <Code>DRIFTWATCH_SWITCHBOARD_URL</Code> to Switchboard's address
          (such as <Code>http://switchboard:8080</Code>) in the control server's compose file, then come back here to
          add a source token.
        </Card>
      ) : (
        <Card className="divide-y divide-line">
          <div className="flex flex-wrap items-center gap-3 px-4 py-3">
            <div className="min-w-0 flex-1">
              <div className="flex items-center gap-2 text-[13px] font-medium text-fg">
                {settings.token ? (
                  <>
                    Connected <Badge tone="ok">sb_…{settings.token.hint}</Badge>
                  </>
                ) : (
                  "Not connected"
                )}
              </div>
              <div className="mt-0.5 break-all text-xs text-fg-faint">{settings.url}</div>
            </div>
            {settings.token && (
              <>
                <Button
                  icon={<Send className="size-3.5" />}
                  loading={busy === "test"}
                  onClick={() => run("test", api.testNotification, "Sent. Check where this source is routed.")}
                >
                  Send a test
                </Button>
                <Button
                  variant="ghost"
                  icon={<Unplug className="size-3.5" />}
                  loading={busy === "disconnect"}
                  onClick={() => run("disconnect", api.removeSwitchboardToken)}
                >
                  Disconnect
                </Button>
              </>
            )}
          </div>
          <form
            className="flex flex-wrap items-end gap-2 px-4 py-3"
            onSubmit={(e) => {
              e.preventDefault();
              run(
                "connect",
                async () => {
                  await api.setSwitchboardToken(token);
                  setToken("");
                },
                "Connected: Switchboard took the hello message.",
              );
            }}
          >
            <div className="min-w-[16rem] flex-1">
              <Field
                label={settings.token ? "Replace the token" : "Source token"}
                hint="In Switchboard, add a source for Driftwatch, save the graph and make a token. It is stored here and never shown again."
              >
                <Input
                  type="password"
                  autoComplete="off"
                  spellCheck={false}
                  placeholder="sb_…"
                  value={token}
                  onChange={(e) => setToken(e.target.value)}
                />
              </Field>
            </div>
            <Button type="submit" variant="primary" loading={busy === "connect"} disabled={!token.trim()}>
              Connect
            </Button>
          </form>
          <div className="space-y-3 px-4 py-3">
            <Toggle
              checked={settings.enabled}
              onChange={(enabled) => run("enabled", () => api.updateNotificationSettings({ enabled }))}
              label="Send notifications"
              hint="Off: nothing is looked at or sent, and the token and rules stay as they are."
            />
            <Toggle
              checked={settings.link}
              onChange={(link) => run("link", () => api.updateNotificationSettings({ link }))}
              label="Link to Driftwatch"
              hint="Each notification links to the machine or container's page here."
            />
          </div>
        </Card>
      )}
      <ErrorNote error={error} />
      {note && <p className="text-[13px] text-ok">{note}</p>}
    </div>
  );
}

function RuleRow({
  spec,
  machines,
  onToggle,
  onEdit,
  onDelete,
}: {
  spec: RuleSpec;
  machines: Machine[] | null;
  onToggle: (enabled: boolean) => void;
  onEdit: () => void;
  onDelete: () => void;
}) {
  const scope = scopeSummary(spec.machines, spec.containers, machines);
  const Icon = spec.kind.type === "machineOffline" ? Server : spec.kind.type === "container" ? Container : FileSearch;
  return (
    <li className="flex items-center gap-3 px-4 py-3">
      <Icon className={spec.enabled ? "size-4 shrink-0 text-fg-faint" : "size-4 shrink-0 text-fg-faint opacity-40"} />
      <div className={spec.enabled ? "min-w-0 flex-1" : "min-w-0 flex-1 opacity-50"}>
        <div className="flex flex-wrap items-center gap-2">
          <span className="truncate text-[13px] font-medium text-fg">{spec.name}</span>
          <Badge tone={spec.priority >= 5 ? "bad" : spec.priority >= 4 ? "warn" : "neutral"}>P{spec.priority}</Badge>
          {!spec.enabled && <Badge>Off</Badge>}
        </div>
        <div className="mt-0.5 truncate text-xs text-fg-faint" title={kindSummary(spec.kind)}>
          {kindSummary(spec.kind)}
        </div>
        <div className="mt-0.5 truncate text-xs text-fg-faint">
          {scope.machines}
          {spec.kind.type !== "machineOffline" && <> · {scope.containers}</>}
        </div>
      </div>
      <IconButton label={spec.enabled ? "Turn off" : "Turn on"} onClick={() => onToggle(!spec.enabled)}>
        {spec.enabled ? <Bell className="size-3.5" /> : <BellOff className="size-3.5" />}
      </IconButton>
      <IconButton label="Edit" onClick={onEdit}>
        <Pencil className="size-3.5" />
      </IconButton>
      <IconButton label="Delete" onClick={onDelete} className="hover:!text-bad">
        <Trash2 className="size-3.5" />
      </IconButton>
    </li>
  );
}

const WAITS = [0, 30, 60, 120, 300, 900, 3600];
const COOLDOWNS = [10, 60, 300, 600, 900, 3600, 21600, 86400];

function choices(list: number[], current: number) {
  return [...new Set([...list, current])].sort((a, b) => a - b);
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

  const changeType = (type: RuleKind["type"]) => {
    if (type === k.type) return;
    const preset = PRESETS.find((p) => p.spec().kind.type === type)!.spec();
    set({ kind: preset.kind, containers: type === "machineOffline" ? null : spec.containers });
  };

  return (
    <Modal
      open
      wide
      onClose={onClose}
      title={isNew ? "New notification rule" : `Edit "${initial.name}"`}
      description="Notifications go to your Switchboard source, which decides where they end up."
    >
      <form
        className="space-y-5"
        onSubmit={async (e) => {
          e.preventDefault();
          setSaving(true);
          setError(null);
          try {
            await onSave(spec);
          } catch (err) {
            setError((err as Error).message);
            setSaving(false);
          }
        }}
      >
        <div className="grid gap-4 sm:grid-cols-[1fr_auto]">
          <Field label="Name" hint="The notification's title starts with it, for log rules.">
            <Input value={spec.name} autoFocus={isNew} maxLength={64} onChange={(e) => set({ name: e.target.value })} />
          </Field>
          <Field label="Priority" hint="Switchboard's 1 to 5.">
            <Select
              className="h-8 text-[13px]"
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

        <Field label="When">
          <Segmented
            value={k.type}
            onChange={changeType}
            items={[
              { value: "machineOffline", label: "A machine is offline" },
              { value: "container", label: "A container changes state" },
              { value: "log", label: "A log line matches" },
            ]}
          />
        </Field>

        {k.type === "machineOffline" && (
          <div className="space-y-3 rounded-md border border-line p-3">
            <Field label="Wait" hint="How long Driftwatch must fail to reach it first, so a short blip says nothing.">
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
          <div className="space-y-2.5 rounded-md border border-line p-3">
            <Checkbox checked={k.stopped} onChange={(stopped) => setKind({ ...k, stopped })} label="It stops" />
            <div className="pl-6">
              <Checkbox
                checked={k.onlyFailures}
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
            <Checkbox
              checked={k.recovery}
              onChange={(recovery) => setKind({ ...k, recovery })}
              label="Also when it runs well again"
              hint="After a minute up (and not unhealthy). Until then the rule doesn't repeat itself for that container."
            />
          </div>
        )}

        {k.type === "log" && (
          <div className="space-y-4 rounded-md border border-line p-3">
            <Field
              label={k.filter.regex ? "Regular expression" : "Text"}
              hint={
                k.filter.regex
                  ? "Rust regex syntax, such as \\b(error|panic)\\b."
                  : "Found anywhere in the line, as typed."
              }
            >
              <Input
                className="font-mono"
                value={k.filter.pattern}
                spellCheck={false}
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
            <Field label="Except lines with" hint="Optional. Lines that also match this are skipped.">
              <Input
                className="font-mono"
                value={k.filter.exclude}
                spellCheck={false}
                onChange={(e) => setKind({ ...k, filter: { ...k.filter, exclude: e.target.value } })}
              />
            </Field>
            <div className="flex flex-wrap gap-6">
              <Field label="Output">
                <Segmented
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
                  className="h-7 w-32"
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
            <p className="-mt-2 text-xs leading-relaxed text-fg-faint">
              After a notification, more matches in the same container are counted for this long and sent as one.
            </p>
            <Checkbox
              checked={k.includeLine}
              onChange={(includeLine) => setKind({ ...k, includeLine })}
              label="Put the line in the notification"
              hint="Turn off if logs may hold secrets: notifications are kept by Switchboard and shown wherever it sends them."
            />
          </div>
        )}

        <div className="grid gap-4 sm:grid-cols-2">
          <MachineScope value={spec.machines} onChange={(machines) => set({ machines })} machines={machines} />
          {k.type !== "machineOffline" && (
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
          <Button type="button" variant="ghost" onClick={onClose}>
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

function History({ history }: { history: SentNotification[] | null }) {
  return (
    <div className="space-y-4">
      <SectionHeader title="Sent" description="The latest notifications, newest first." />
      <Card className="overflow-hidden">
        {history === null ? (
          <div className="flex justify-center py-8">
            <Spinner />
          </div>
        ) : history.length === 0 ? (
          <EmptyState icon={<Send className="size-5" />} title="Nothing sent yet" />
        ) : (
          <ul className="max-h-[28rem] divide-y divide-line overflow-y-auto">
            {history.map((n) => (
              <li key={n.id} className="px-4 py-2.5">
                <div className="flex items-center gap-2">
                  <span className="min-w-0 flex-1 truncate text-[13px] font-medium text-fg">{n.title}</span>
                  <Badge tone={n.status === "sent" ? "ok" : n.status === "failed" ? "bad" : "neutral"}>
                    {n.status === "failed" && n.code ? `failed: ${n.code}` : n.status}
                  </Badge>
                  <span className="shrink-0 text-xs text-fg-faint">{relativeTime(n.at)}</span>
                </div>
                {n.body && (
                  <div className="mt-0.5 line-clamp-2 whitespace-pre-wrap break-all font-mono text-xs text-fg-muted">
                    {n.body}
                  </div>
                )}
              </li>
            ))}
          </ul>
        )}
      </Card>
    </div>
  );
}
