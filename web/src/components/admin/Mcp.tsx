import { Bot, History, KeyRound, Pencil, Plus, Trash2, TriangleAlert } from "lucide-react";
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
  CopyButton,
  EmptyState,
  ErrorNote,
  Field,
  IconButton,
  Input,
  Modal,
  ModalActions,
  SectionHeader,
  Select,
  Spinner,
} from "../ui";
import { ContainerScope, MachineScope, scopeSummary, useMachines } from "./Scope";

const EXPIRY_DAYS = [7, 30, 90, 180, 365];
const LOG_HOURS: { value: number | null; label: string }[] = [
  { value: null, label: "All of it" },
  { value: 1, label: "The last hour" },
  { value: 24, label: "The last day" },
  { value: 168, label: "The last week" },
  { value: 720, label: "The last 30 days" },
];

const DEFAULT_PERMISSIONS: McpPermissions = {
  machines: null,
  containers: null,
  logs: true,
  logHours: null,
  usage: true,
  notifications: false,
};

function permissionBadges(p: McpPermissions): string[] {
  const out = ["containers"];
  if (p.logs) out.push(p.logHours ? `logs · ${p.logHours % 24 ? `${p.logHours} h` : `${p.logHours / 24} d`}` : "logs");
  if (p.usage) out.push("usage");
  if (p.notifications) out.push("notifications");
  return out;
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
      .then(setData)
      .catch((e) => setError(e.message));
  }, []);
  useEffect(load, [load]);

  if (!data)
    return error ? (
      <ErrorNote error={error} />
    ) : (
      <div className="flex justify-center py-12">
        <Spinner />
      </div>
    );

  return (
    <div className="space-y-4">
      <SectionHeader
        title="Agent access (MCP)"
        description="Let an AI agent, such as Claude, look through containers' logs and state to help you debug. Read only: an agent can't start, stop or change anything."
        actions={
          <Button
            variant="primary"
            icon={<Plus className="size-3.5" />}
            onClick={() => setEditing("new")}
            disabled={data.keys.length >= data.maxKeys}
          >
            New key
          </Button>
        }
      />
      <Card className="flex flex-wrap items-center gap-3 px-5 py-3">
        <span className="text-xs text-fg-faint">Endpoint</span>
        <code className="min-w-0 flex-1 break-all font-mono text-[13px] text-fg">{data.endpoint}</code>
        <CopyButton text={data.endpoint} />
      </Card>
      <ErrorNote error={error} />

      <Card className="overflow-hidden">
        {data.keys.length === 0 ? (
          <EmptyState icon={<Bot className="size-5" />} title="No keys yet">
            Each key has its own machines, containers and permissions, and expires.
          </EmptyState>
        ) : (
          <ul className="divide-y divide-line">
            {data.keys.map((k) => {
              const scope = scopeSummary(k.permissions.machines, k.permissions.containers, machines);
              return (
                <li key={k.id} className="flex items-center gap-3 px-5 py-3.5">
                  <KeyRound className="size-4 shrink-0 text-fg-faint" />
                  <div className={k.expired ? "min-w-0 flex-1 opacity-50" : "min-w-0 flex-1"}>
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="truncate text-[13px] font-medium text-fg">{k.name}</span>
                      <span className="font-mono text-xs text-fg-faint">…{k.hint}</span>
                      {k.expired && <Badge tone="bad">Expired</Badge>}
                      {permissionBadges(k.permissions).map((b) => (
                        <Badge key={b}>{b}</Badge>
                      ))}
                    </div>
                    <div className="mt-0.5 truncate text-xs text-fg-faint">
                      {scope.machines} · {scope.containers}
                    </div>
                    <div className="mt-0.5 text-xs text-fg-faint">
                      {k.expired ? "Expired" : "Expires"} {formatDate(k.expiresAt)} · last used{" "}
                      {relativeTime(k.lastUsedAt)} · {k.calls7d} calls this week
                    </div>
                  </div>
                  <IconButton label="Activity" onClick={() => setActivity(k)}>
                    <History className="size-3.5" />
                  </IconButton>
                  <IconButton label="Edit" onClick={() => setEditing(k)}>
                    <Pencil className="size-3.5" />
                  </IconButton>
                  <IconButton label="Revoke" onClick={() => setRevoking(k)} className="hover:!text-bad">
                    <Trash2 className="size-3.5" />
                  </IconButton>
                </li>
              );
            })}
          </ul>
        )}
      </Card>
      <p className="text-xs leading-relaxed text-fg-faint">
        Only a hash of each key is stored. Log lines can hold anything your programs print, secrets included: give a key
        only the containers it needs.
      </p>

      {editing && (
        <KeyDialog
          existing={editing === "new" ? null : editing}
          maxDays={data.maxDays}
          machines={machines}
          onClose={() => setEditing(null)}
          onSaved={(c) => {
            setEditing(null);
            if (c) setCreated(c);
            load();
          }}
        />
      )}
      {created && <CreatedDialog endpoint={data.endpoint} created={created} onClose={() => setCreated(null)} />}
      {activity && <ActivityDialog keyInfo={activity} onClose={() => setActivity(null)} />}
      {revoking && (
        <Modal
          open
          onClose={() => setRevoking(null)}
          title={`Revoke "${revoking.name}"?`}
          description="Agents using it lose access at once, and its activity is deleted."
        >
          <ModalActions>
            <Button variant="ghost" onClick={() => setRevoking(null)}>
              Cancel
            </Button>
            <Button
              variant="danger"
              icon={<Trash2 className="size-3.5" />}
              onClick={async () => {
                const id = revoking.id;
                setRevoking(null);
                try {
                  await api.revokeMcpKey(id);
                } catch (e) {
                  setError((e as Error).message);
                }
                load();
              }}
            >
              Revoke key
            </Button>
          </ModalActions>
        </Modal>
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
      onClose={onClose}
      title={existing ? `Edit "${existing.name}"` : "New MCP key"}
      description={
        existing ? "Changes apply to the agent's next request." : "The key is shown once, when it is made."
      }
    >
      <form
        className="space-y-5"
        onSubmit={async (e) => {
          e.preventDefault();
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
        <div className="grid gap-4 sm:grid-cols-[1fr_auto]">
          <Field label="Name" hint="Which agent or machine uses it.">
            <Input value={name} maxLength={64} autoFocus={!existing} onChange={(e) => setName(e.target.value)} />
          </Field>
          {existing ? (
            <Field label="Expires">
              <div className="flex h-8 items-center text-[13px] text-fg-muted">{formatDate(existing.expiresAt)}</div>
            </Field>
          ) : (
            <Field label="Expires in">
              <Select className="h-8 w-32 text-[13px]" value={days} onChange={(e) => setDays(Number(e.target.value))}>
                {EXPIRY_DAYS.filter((d) => d <= maxDays).map((d) => (
                  <option key={d} value={d}>
                    {d} days
                  </option>
                ))}
              </Select>
            </Field>
          )}
        </div>

        <div className="grid gap-4 sm:grid-cols-2">
          <MachineScope value={p.machines} onChange={(machines) => set({ machines })} machines={machines} />
          <ContainerScope
            value={p.containers}
            onChange={(containers) => set({ containers })}
            machines={machines}
            machineScope={p.machines}
          />
        </div>

        <Field group label="It may">
          <div className="space-y-3 rounded-md border border-line bg-panel p-4">
            <Checkbox checked disabled onChange={() => {}} label="List machines and containers, with their state" />
            <Checkbox
              checked={p.logs}
              onChange={(logs) => set({ logs })}
              label="Read and search logs"
              hint="get_logs and search_logs. Searching runs on the machine, so only the matches travel."
            />
            {p.logs && (
              <div className="flex flex-wrap items-center gap-2 pl-6 text-[13px] text-fg-muted">
                <span className="whitespace-nowrap">Going back</span>
                <Select
                  className="h-8 w-40 text-[13px]"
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
              label="See CPU, memory, disk and network use"
            />
            <Checkbox
              checked={p.notifications}
              onChange={(notifications) => set({ notifications })}
              label="See notification rules and what was sent"
              hint="All of them, whatever the machines and containers above."
            />
          </div>
        </Field>

        <ErrorNote error={error} />
        <ModalActions>
          <Button type="button" variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" loading={saving}>
            {existing ? "Save" : "Make key"}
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
    <Modal open wide onClose={onClose} title={`Key "${created.key.name}" is ready`}>
      <div className="space-y-4">
        <div className="flex items-start gap-2 rounded-md border border-warn/30 px-3 py-2 text-[13px] text-warn">
          <TriangleAlert className="mt-0.5 size-3.5 shrink-0" />
          Copy it now: it is not shown again. Anyone with it can read what the key allows until it expires or is
          revoked.
        </div>
        <CodeBlock filename="key" code={created.token} />
        <CodeBlock filename="Claude Code" code={claude} />
        <CodeBlock filename=".mcp.json (other MCP clients)" code={json} />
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
    <Modal open wide onClose={onClose} title={`What "${keyInfo.name}" did`} description="Tool calls of the last 30 days, newest first.">
      <ErrorNote error={error} />
      {entries === null ? (
        <div className="flex justify-center py-8">
          <Spinner />
        </div>
      ) : entries.length === 0 ? (
        <p className="py-6 text-center text-[13px] text-fg-muted">No calls yet.</p>
      ) : (
        <ul className="max-h-[60vh] divide-y divide-line overflow-y-auto rounded-md border border-line">
          {entries.map((e) => (
            <li key={e.id} className="px-3 py-2">
              <div className="flex items-center gap-2">
                <code className="font-mono text-xs text-fg">{e.tool}</code>
                {!e.ok && <Badge tone="bad">refused</Badge>}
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
            Older
          </Button>
        </div>
      )}
    </Modal>
  );
}
