import { Bell, CheckCircle2, KeyRound, Pencil, Plus, Send, Trash2, TriangleAlert, Unplug } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { api } from "../../lib/api";
import { formatDate, relativeTime } from "../../lib/format";
import type { Machine, NotificationSettings, RuleSpec, SentNotification } from "../../lib/types";
import {
  Badge,
  Button,
  Card,
  Code,
  ConfirmDialog,
  cx,
  EmptyState,
  ErrorNote,
  Field,
  Footnote,
  Input,
  List,
  ListItem,
  Loading,
  Menu,
  Note,
  Section,
  SettingRow,
  Switch,
  toast,
} from "../ui";
import { RuleDialog } from "./RuleDialog";
import { kindSummary, priorityLabel, priorityTone, templateOf, usesContainers } from "./rules";
import { scopeSummary, useMachines } from "./Scope";

/** Why the rules don't fire, if they don't. */
function inactiveReason(s: NotificationSettings): string | null {
  if (!s.available) return "Notifications aren't set up on this server, so these rules don't do anything yet.";
  if (!s.token) return "Connect Switchboard first. Until then, these rules don't do anything.";
  if (!s.enabled) return "Notifications are paused, so these rules don't do anything right now.";
  return null;
}

export function Notifications() {
  const [settings, setSettings] = useState<NotificationSettings | null>(null);
  const [history, setHistory] = useState<SentNotification[] | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [editing, setEditing] = useState<{ id: number | null; spec: RuleSpec | null } | null>(null);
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

  if (!settings) return <Loading error={loadError} onRetry={load} />;

  const setRule = (id: number, spec: RuleSpec) =>
    setSettings((s) => s && { ...s, rules: s.rules.map((r) => (r.id === id ? { id, spec } : r)) });

  const toggleRule = async (id: number, spec: RuleSpec, enabled: boolean) => {
    setBusyRule(id);
    setRule(id, { ...spec, enabled });
    try {
      await api.updateRule(id, { ...spec, enabled });
    } catch (e) {
      setRule(id, spec);
      toast(`Couldn't turn “${spec.name}” ${enabled ? "on" : "off"}: ${(e as Error).message}`, true);
    } finally {
      setBusyRule(null);
    }
  };

  const full = settings.rules.length >= settings.maxRules;
  const inactive = inactiveReason(settings);
  const ruleNames = new Map(settings.rules.map((r) => [r.id, r.spec?.name ?? `Rule ${r.id}`]));
  const newRule = (
    <Button
      variant="primary"
      icon={<Plus className="size-4" />}
      disabled={full}
      onClick={() => setEditing({ id: null, spec: null })}
    >
      New rule
    </Button>
  );

  return (
    <div className="space-y-12">
      <Connection settings={settings} onChanged={load} />

      <Section
        title="Rules"
        description="Each rule sends a notification when something happens on the machines and containers you choose."
        actions={settings.rules.length > 0 && newRule}
      >
        {inactive && settings.rules.length > 0 && <Note tone="warn">{inactive}</Note>}
        {full && (
          <Note>
            You've reached the limit of {settings.maxRules} rules. Delete one to add another.
          </Note>
        )}
        <Card className="overflow-hidden">
          {settings.rules.length === 0 ? (
            <EmptyState icon={<Bell className="size-5" />} title="No rules yet">
              Create one to hear about crashes, errors in the logs, unknown logins and more.
              <div className="mt-5">{newRule}</div>
            </EmptyState>
          ) : (
            <List>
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
                  <ListItem
                    key={id}
                    icon={<TriangleAlert className="size-4 text-warn" />}
                    title={`Rule ${id}`}
                    actions={
                      <Menu
                        items={[
                          {
                            label: "Delete",
                            icon: <Trash2 className="size-3.5" />,
                            danger: true,
                            onSelect: () => setDeleting({ id, name: `Rule ${id}` }),
                          },
                        ]}
                      />
                    }
                  >
                    Saved by a newer version of Driftwatch. This version can't read it, so it does nothing.
                  </ListItem>
                ),
              )}
            </List>
          )}
        </Card>
        {settings.rules.length > 0 && (
          <Footnote>Rules keep working when Driftwatch isn't open in a browser.</Footnote>
        )}
      </Section>

      <History history={history} ruleNames={ruleNames} />

      {editing && (
        <RuleDialog
          key={editing.id ?? "new"}
          initial={editing.spec}
          machines={machines}
          onClose={() => setEditing(null)}
          onSave={async (spec) => {
            if (editing.id === null) await api.createRule(spec);
            else await api.updateRule(editing.id, spec);
            setEditing(null);
            toast(editing.id === null ? `Rule “${spec.name}” created` : "Changes saved");
            load();
          }}
        />
      )}
      {deleting && (
        <ConfirmDialog
          title={`Delete “${deleting.name}”?`}
          description="You won't get notifications from this rule anymore. The ones it already sent stay in the history."
          action="Delete rule"
          onClose={() => setDeleting(null)}
          onConfirm={async () => {
            await api.deleteRule(deleting.id);
            toast("Rule deleted");
            load();
          }}
        />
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
  // The switches move at once; the server's answer settles them.
  const [enabled, setEnabled] = useState(settings.enabled);
  const [link, setLink] = useState(settings.link);
  useEffect(() => setEnabled(settings.enabled), [settings.enabled]);
  useEffect(() => setLink(settings.link), [settings.link]);

  const run = async (what: string, fn: () => Promise<unknown>, done?: string, undo?: () => void) => {
    setBusy(what);
    setError(null);
    try {
      await fn();
      if (done) toast(done);
      onChanged();
    } catch (e) {
      undo?.();
      setError((e as Error).message);
    } finally {
      setBusy(null);
    }
  };

  const connected = !!settings.token;

  return (
    <Section
      title="Switchboard"
      description="Driftwatch sends notifications to Switchboard, which passes them on to Discord, your phone and so on."
    >
      {!settings.available ? (
        <Note>
          Notifications aren't set up on this server. To use them, set <Code>DRIFTWATCH_SWITCHBOARD_URL</Code> to
          Switchboard's address, such as <Code>http://switchboard:8080</Code>, in the control server's compose file and
          restart it.
        </Note>
      ) : (
        <Card className="divide-y divide-line">
          <div className="flex flex-wrap items-center gap-x-4 gap-y-3 px-5 py-4">
            <div
              className={cx(
                "flex size-9 shrink-0 items-center justify-center rounded-lg",
                connected ? "bg-ok/10 text-ok" : "bg-active text-fg-faint",
              )}
            >
              {connected ? <CheckCircle2 className="size-4.5" /> : <Unplug className="size-4.5" />}
            </div>
            <div className="min-w-44 flex-1">
              <div className="text-[13px] font-medium text-fg">{connected ? "Connected" : "Not connected"}</div>
              <div className="mt-0.5 break-words text-xs text-fg-muted">
                {settings.url}
                {settings.token && ` · token ending in ${settings.token.hint}`}
              </div>
            </div>
            {connected && (
              <div className="flex items-center gap-2">
                <Button
                  size="sm"
                  icon={<Send className="size-3.5" />}
                  loading={busy === "test"}
                  onClick={() => run("test", api.testNotification, "Test sent. It arrives wherever Switchboard sends it.")}
                >
                  Send test
                </Button>
                <Menu
                  items={[
                    {
                      label: "Replace token",
                      icon: <KeyRound className="size-3.5" />,
                      onSelect: () => setReplacing(true),
                    },
                    {
                      label: "Disconnect",
                      icon: <Unplug className="size-3.5" />,
                      danger: true,
                      onSelect: () => setDisconnecting(true),
                    },
                  ]}
                />
              </div>
            )}
          </div>
          {(!connected || replacing) && (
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
                  "Connected to Switchboard",
                );
              }}
            >
              <Field
                label={connected ? "New source token" : "Source token"}
                hint="In Switchboard, add a source for Driftwatch, save the graph, then create a token and paste it here."
              >
                <div className="flex flex-wrap gap-2">
                  <Input
                    type="password"
                    autoComplete="off"
                    spellCheck={false}
                    autoFocus={replacing}
                    placeholder="sb_…"
                    className="min-w-56 flex-1 [&_input]:font-mono"
                    value={token}
                    onChange={(e) => setToken(e.target.value)}
                  />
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
                  <Button type="submit" variant="primary" loading={busy === "connect"} disabled={!token.trim()}>
                    {connected ? "Replace token" : "Connect"}
                  </Button>
                </div>
              </Field>
            </form>
          )}
          {connected && (
            <>
              <SettingRow
                title="Send notifications"
                description="Turn off to pause all rules. Your rules and the connection are kept."
                checked={enabled}
                disabled={busy === "enabled"}
                onChange={(v) => {
                  setEnabled(v);
                  run("enabled", () => api.updateNotificationSettings({ enabled: v }), undefined, () => setEnabled(!v));
                }}
              />
              <SettingRow
                title="Include a link"
                description="Each notification links to the machine or container in Driftwatch."
                checked={link}
                disabled={busy === "link"}
                onChange={(v) => {
                  setLink(v);
                  run("link", () => api.updateNotificationSettings({ link: v }), undefined, () => setLink(!v));
                }}
              />
            </>
          )}
        </Card>
      )}
      <ErrorNote error={error} />
      {disconnecting && (
        <ConfirmDialog
          title="Disconnect from Switchboard?"
          description="Notifications stop until you connect again. You'll need the token from Switchboard, or a new one, because Driftwatch can't show it. Your rules are kept."
          action="Disconnect"
          onClose={() => setDisconnecting(false)}
          onConfirm={async () => {
            await api.removeSwitchboardToken();
            setReplacing(false);
            toast("Disconnected from Switchboard");
            onChanged();
          }}
        />
      )}
    </Section>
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
  const Icon = templateOf(spec.kind).icon;
  return (
    <ListItem
      icon={<Icon className="size-4" />}
      title={spec.name}
      muted={!spec.enabled}
      onOpen={onEdit}
      badges={<Badge tone={priorityTone(spec.priority)}>{priorityLabel(spec.priority)}</Badge>}
      actions={
        <>
          <Switch
            checked={spec.enabled}
            disabled={busy}
            onChange={onToggle}
            label={spec.enabled ? `Turn “${spec.name}” off` : `Turn “${spec.name}” on`}
          />
          <Menu
            items={[
              { label: "Edit", icon: <Pencil className="size-3.5" />, onSelect: onEdit },
              { label: "Delete", icon: <Trash2 className="size-3.5" />, danger: true, onSelect: onDelete },
            ]}
          />
        </>
      }
    >
      <span className="block break-words">{kindSummary(spec.kind)}</span>
      <span className="block break-words text-fg-faint">
        {scope.machines}
        {usesContainers(spec.kind.type) && <> · {scope.containers}</>}
      </span>
    </ListItem>
  );
}

const HISTORY_PAGE = 8;

function status(n: SentNotification): { text: string; tone: "ok" | "bad" | "warn" | "neutral" } {
  if (n.status === "sent") return { text: "Sent", tone: "ok" };
  if (n.status === "failed") return { text: "Failed", tone: "bad" };
  return n.code ? { text: "Retrying", tone: "warn" } : { text: "Sending", tone: "neutral" };
}

function History({ history, ruleNames }: { history: SentNotification[] | null; ruleNames: Map<number, string> }) {
  const [shown, setShown] = useState(HISTORY_PAGE);
  return (
    <Section title="History" description="Notifications sent recently, newest first. Tests aren't listed.">
      <Card className="overflow-hidden">
        {history === null ? (
          <Loading />
        ) : history.length === 0 ? (
          <EmptyState icon={<Send className="size-5" />} title="Nothing sent yet">
            Notifications show up here once a rule sends one.
          </EmptyState>
        ) : (
          <>
            <List>
              {history.slice(0, shown).map((n) => {
                const s = status(n);
                return (
                  <li key={n.id} className="px-5 py-3.5">
                    <div className="flex items-start gap-4">
                      <span className="min-w-0 flex-1 break-words text-[13px] font-medium text-fg">{n.title}</span>
                      <span className="shrink-0 text-xs leading-5 text-fg-faint" title={formatDate(n.at)}>
                        {relativeTime(n.at)}
                      </span>
                    </div>
                    {n.body && (
                      <div className="mt-1 line-clamp-3 whitespace-pre-wrap font-mono text-xs leading-relaxed text-fg-muted [overflow-wrap:anywhere]">
                        {n.body}
                      </div>
                    )}
                    <div className="mt-2 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-fg-faint">
                      <Badge tone={s.tone}>{s.text}</Badge>
                      {n.status !== "sent" && n.code && <span className="font-mono">{n.code}</span>}
                      <span>
                        {priorityLabel(n.priority)} priority
                        {n.ruleId !== null && ` · ${ruleNames.get(n.ruleId) ?? "Deleted rule"}`}
                      </span>
                    </div>
                  </li>
                );
              })}
            </List>
            {history.length > shown && (
              <div className="border-t border-line p-2">
                <Button variant="ghost" size="sm" className="w-full" onClick={() => setShown(shown + 25)}>
                  Show more
                </Button>
              </div>
            )}
          </>
        )}
      </Card>
    </Section>
  );
}
