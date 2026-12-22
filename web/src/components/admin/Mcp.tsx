import { Bot, History, KeyRound, Pencil, Plus, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { api } from "../../lib/api";
import { formatDate, relativeTime } from "../../lib/format";
import type { Machine, McpActivity, McpKey, McpKeys, McpPermissions } from "../../lib/types";
import {
  Badge,
  Button,
  Card,
  Checkbox,
  CodeBlock,
  ConfirmDialog,
  CopyButton,
  EmptyState,
  ErrorNote,
  Field,
  Footnote,
  Input,
  List,
  ListItem,
  Loading,
  Menu,
  Modal,
  ModalActions,
  Note,
  Section,
  Select,
  Spinner,
  toast,
} from "../ui";
import { span } from "./rules";
import { ContainerScope, MachineScope, scopeProblem, scopeSummary, useMachines } from "./Scope";

const EXPIRY_DAYS = [7, 30, 90, 180, 365];
const LOG_HOURS: { value: number | null; label: string }[] = [
  { value: null, label: "No limit" },
  { value: 1, label: "Last hour" },
  { value: 24, label: "Last day" },
  { value: 168, label: "Last week" },
  { value: 720, label: "Last 30 days" },
];

const DEFAULT_PERMISSIONS: McpPermissions = {
  machines: null,
  containers: null,
  logs: true,
  logHours: null,
  usage: true,
  notifications: false,
};

function permissionSummary(p: McpPermissions): string {
  const out = ["container state"];
  if (p.logs) out.push(p.logHours ? `logs from the last ${span(p.logHours * 3600).replace(/^1 /, "")}` : "logs");
  if (p.usage) out.push("usage");
  if (p.notifications) out.push("notifications");
  return out.length > 1 ? `${out.slice(0, -1).join(", ")} and ${out[out.length - 1]}` : out[0];
}

export function Mcp() {
  const [data, setData] = useState<McpKeys | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<McpKey | "new" | null>(null);
  const [created, setCreated] = useState<{ key: McpKey; token: string } | null>(null);
  const [revoking, setRevoking] = useState<McpKey | null>(null);
  const [activity, setActivity] = useState<McpKey | null>(null);
  const machines = useMachines();

  const load = useCallback(() => {
    api
      .mcpKeys()
      .then((d) => {
        setData(d);
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, []);
  useEffect(load, [load]);

  if (!data) return <Loading error={error} onRetry={load} />;

  const full = data.keys.length >= data.maxKeys;
  const newKey = (
    <Button variant="primary" icon={<Plus className="size-4" />} onClick={() => setEditing("new")} disabled={full}>
      New key
    </Button>
  );

  return (
    <div className="space-y-12">
      <Section title="Endpoint" description="Where MCP clients connect. They need a key to get in.">
        <Card className="flex items-center gap-3 py-2 pl-5 pr-2">
          <code className="min-w-0 flex-1 break-all font-mono text-[13px] text-fg">{data.endpoint}</code>
          <CopyButton text={data.endpoint} />
        </Card>
      </Section>

      <Section
        title="Keys"
        description="Each key has its own machines, containers and permissions, and expires by itself."
        actions={data.keys.length > 0 && newKey}
      >
        <ErrorNote error={error} />
        {full && <Note>You've reached the limit of {data.maxKeys} keys. Revoke one to add another.</Note>}
        <Card className="overflow-hidden">
          {data.keys.length === 0 ? (
            <EmptyState icon={<Bot className="size-5" />} title="No keys yet">
              Create one to connect Claude or another MCP client.
              <div className="mt-5">{newKey}</div>
            </EmptyState>
          ) : (
            <List>
              {data.keys.map((k) => {
                const scope = scopeSummary(k.permissions.machines, k.permissions.containers, machines);
                return (
                  <ListItem
                    key={k.id}
                    icon={<KeyRound className="size-4" />}
                    title={k.name}
                    muted={k.expired}
                    onOpen={() => setEditing(k)}
                    badges={k.expired && <Badge tone="bad">Expired</Badge>}
                    actions={
                      <Menu
                        items={[
                          { label: "View activity", icon: <History className="size-3.5" />, onSelect: () => setActivity(k) },
                          { label: "Edit", icon: <Pencil className="size-3.5" />, onSelect: () => setEditing(k) },
                          {
                            label: "Revoke",
                            icon: <Trash2 className="size-3.5" />,
                            danger: true,
                            onSelect: () => setRevoking(k),
                          },
                        ]}
                      />
                    }
                  >
                    <span className="block break-words">Can see {permissionSummary(k.permissions)}</span>
                    <span className="block break-words">
                      {scope.machines} · {scope.containers}
                    </span>
                    <span className="block text-fg-faint">
                      Ends in {k.hint} · {k.expired ? "expired" : "expires"} {formatDate(k.expiresAt)} ·{" "}
                      {k.lastUsedAt
                        ? `last used ${relativeTime(k.lastUsedAt)}, ${k.calls7d === 1 ? "1 call" : `${k.calls7d} calls`} this week`
                        : "never used"}
                    </span>
                  </ListItem>
                );
              })}
            </List>
          )}
        </Card>
        <Footnote>
          Logs can contain anything your programs print, including secrets. Give each key only the containers it needs.
        </Footnote>
      </Section>

      {editing && (
        <KeyDialog
          existing={editing === "new" ? null : editing}
          maxDays={data.maxDays}
          machines={machines}
          onClose={() => setEditing(null)}
          onSaved={(c) => {
            setEditing(null);
            if (c) setCreated(c);
            else toast("Changes saved");
            load();
          }}
        />
      )}
      {created && <CreatedDialog endpoint={data.endpoint} created={created} onClose={() => setCreated(null)} />}
      {activity && <ActivityDialog keyInfo={activity} onClose={() => setActivity(null)} />}
      {revoking && (
        <ConfirmDialog
          title={`Revoke “${revoking.name}”?`}
          description="Clients using this key lose access right away, and its activity is deleted."
          action="Revoke key"
          onClose={() => setRevoking(null)}
          onConfirm={async () => {
            await api.revokeMcpKey(revoking.id);
            toast("Key revoked");
            load();
          }}
        />
      )}
    </div>
  );
}

function KeyDialog({
  existing,
  maxDays,
  machines,
  onClose,
  onSaved,
}: {
  existing: McpKey | null;
  maxDays: number;
  machines: Machine[] | null;
  onClose: () => void;
  onSaved: (created: { key: McpKey; token: string } | null) => void;
}) {
  const [name, setName] = useState(existing?.name ?? "Claude");
  const [days, setDays] = useState(90);
  const [p, setP] = useState<McpPermissions>(existing?.permissions ?? DEFAULT_PERMISSIONS);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const set = (x: Partial<McpPermissions>) => setP((cur) => ({ ...cur, ...x }));

  return (
    <Modal
      open
      wide
      persistent={name !== (existing?.name ?? "Claude") || JSON.stringify(p) !== JSON.stringify(existing?.permissions ?? DEFAULT_PERMISSIONS)}
      onClose={onClose}
      title={existing ? `Edit “${existing.name}”` : "New key"}
      description={existing ? "Changes apply from the client's next request." : undefined}
    >
      <form
        className="space-y-6"
        onSubmit={async (e) => {
          e.preventDefault();
          const problem = scopeProblem(p.machines, p.containers);
          if (problem) {
            setError(problem);
            return;
          }
          setSaving(true);
          setError(null);
          try {
            if (existing) {
              await api.updateMcpKey(existing.id, { name, permissions: p });
              onSaved(null);
            } else {
              const expiresAt = Math.floor(Date.now() / 1000) + Math.min(days, maxDays) * 86400;
              onSaved(await api.createMcpKey({ name, expiresAt, permissions: p }));
            }
          } catch (err) {
            setError((err as Error).message);
            setSaving(false);
          }
        }}
      >
        <div className="grid gap-x-6 gap-y-5 sm:grid-cols-[1fr_11rem]">
          <Field label="Name" hint="Which client or computer uses it.">
            <Input value={name} maxLength={64} autoFocus={!existing} onChange={(e) => setName(e.target.value)} />
          </Field>
          {existing ? (
            <Field label="Expires">
              <div className="flex h-9 items-center text-[13px] text-fg-muted">{formatDate(existing.expiresAt)}</div>
            </Field>
          ) : (
            <Field label="Expires in">
              <Select className="h-9 w-full" value={days} onChange={(e) => setDays(Number(e.target.value))}>
                {EXPIRY_DAYS.filter((d) => d <= maxDays).map((d) => (
                  <option key={d} value={d}>
                    {d} days
                  </option>
                ))}
              </Select>
            </Field>
          )}
        </div>

        <div className="grid gap-x-6 gap-y-5 border-t border-line pt-5 sm:grid-cols-2">
          <MachineScope value={p.machines} onChange={(machines) => set({ machines })} machines={machines} />
          <ContainerScope
            value={p.containers}
            onChange={(containers) => set({ containers })}
            machines={machines}
            machineScope={p.machines}
          />
        </div>

        <Field group label="Permissions" className="border-t border-line pt-5">
          <div className="space-y-3 pt-1">
            <Checkbox checked disabled onChange={() => {}} label="See machines and containers and their state" hint="Always allowed." />
            <Checkbox
              checked={p.logs}
              onChange={(logs) => set({ logs })}
              label="Read and search logs"
                          />
            {p.logs && (
              <div className="flex flex-wrap items-center gap-2 pl-6.5 text-[13px] text-fg-muted">
                <span className="whitespace-nowrap">How far back</span>
                <Select
                  className="w-36" aria-label="How far back"
                  value={p.logHours ?? ""}
                  onChange={(e) => set({ logHours: e.target.value ? Number(e.target.value) : null })}
                >
                  {LOG_HOURS.map((h) => (
                    <option key={h.label} value={h.value ?? ""}>
                      {h.label}
                    </option>
                  ))}
                </Select>
              </div>
            )}
            <Checkbox
              checked={p.usage}
              onChange={(usage) => set({ usage })}
              label="See CPU, memory, disk and network usage"
            />
            <Checkbox
              checked={p.notifications}
              onChange={(notifications) => set({ notifications })}
              label="See notification rules and history"
              hint="For everything, not only the machines and containers chosen above."
            />
          </div>
        </Field>

        <ErrorNote error={error} />
        <ModalActions>
          <Button type="button" variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" loading={saving}>
            {existing ? "Save changes" : "Create key"}
          </Button>
        </ModalActions>
      </form>
    </Modal>
  );
}

function CreatedDialog({
  endpoint,
  created,
  onClose,
}: {
  endpoint: string;
  created: { key: McpKey; token: string };
  onClose: () => void;
}) {
  const claude = `claude mcp add --transport http driftwatch ${endpoint} \\\n  --header "Authorization: Bearer ${created.token}"`;
  const json = JSON.stringify(
    {
      mcpServers: {
        driftwatch: { type: "http", url: endpoint, headers: { Authorization: `Bearer ${created.token}` } },
      },
    },
    null,
    2,
  );
  return (
    <Modal
      open
      wide
      persistent
      onClose={onClose}
      title="Your new key"
      description={`“${created.key.name}” is ready. Connect your client with one of these.`}
    >
      <div className="space-y-4">
        <Note tone="warn">
          Copy it now, because it won't be shown again. Anyone who has it can read what the key allows until it expires
          or you revoke it.
        </Note>
        <CodeBlock filename="Key" code={created.token} />
        <CodeBlock filename="Claude Code" code={claude} />
        <CodeBlock filename="Other clients (.mcp.json)" code={json} />
        <ModalActions>
          <Button variant="primary" onClick={onClose}>
            Done
          </Button>
        </ModalActions>
      </div>
    </Modal>
  );
}

function ActivityDialog({ keyInfo, onClose }: { keyInfo: McpKey; onClose: () => void }) {
  const [entries, setEntries] = useState<McpActivity["entries"] | null>(null);
  const [next, setNext] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const more = useCallback(
    (before?: number) => {
      api
        .mcpActivity(keyInfo.id, before)
        .then((a) => {
          setEntries((cur) => [...(before ? (cur ?? []) : []), ...a.entries]);
          setNext(a.next);
        })
        .catch((e) => setError(e.message));
    },
    [keyInfo.id],
  );
  useEffect(() => more(), [more]);
  return (
    <Modal open wide onClose={onClose} title={`Activity of “${keyInfo.name}”`} description="Requests from the last 30 days, newest first.">
      <ErrorNote error={error} />
      {entries === null ? (
        <div className="flex justify-center py-8">
          <Spinner />
        </div>
      ) : entries.length === 0 ? (
        <p className="py-6 text-center text-[13px] text-fg-muted">This key hasn't been used yet.</p>
      ) : (
        <ul className="divide-y divide-line rounded-lg border border-line">
          {entries.map((e) => (
            <li key={e.id} className="px-4 py-3">
              <div className="flex items-center gap-2">
                <code className="font-mono text-xs text-fg">{e.tool}</code>
                {!e.ok && <Badge tone="bad">Refused</Badge>}
                <span className="ml-auto text-xs text-fg-faint">{relativeTime(e.at)}</span>
              </div>
              <div className="mt-0.5 break-all text-xs text-fg-muted">{e.summary}</div>
            </li>
          ))}
        </ul>
      )}
      {next && (
        <div className="mt-3 flex justify-center">
          <Button size="sm" onClick={() => more(next)}>
            Show older
          </Button>
        </div>
      )}
    </Modal>
  );
}
