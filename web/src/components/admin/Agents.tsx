import { Container, Pencil, Plus, Power, RotateCcw, Server, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { api } from "../../lib/api";
import { formatDate, relativeTime } from "../../lib/format";
import type { AgentRow, AgentSnippet, MachineStatus, PowerState } from "../../lib/types";
import {
  Badge,
  Button,
  Card,
  Code,
  ConfirmDialog,
  EmptyState,
  ErrorNote,
  Field,
  Input,
  List,
  ListItem,
  Loading,
  Menu,
  Modal,
  ModalActions,
  Section,
  toast,
} from "../ui";
import { expectedAway, powerText } from "../Power";
import { JobsDialog } from "./JobsDialog";
import { PowerDialog } from "./PowerDialog";
import { SnippetDialog } from "./SnippetDialog";

type Entry = { agent: AgentRow; status: MachineStatus; power: PowerState | null; acceptsJobs: boolean };

function slug(s: string) {
  return (
    s
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-+|-+$/g, "")
      .slice(0, 40) || "agent"
  );
}

export function Agents({ onChanged }: { onChanged: () => void }) {
  const [entries, setEntries] = useState<Entry[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const [editing, setEditing] = useState<AgentRow | null>(null);
  const [deleting, setDeleting] = useState<AgentRow | null>(null);
  const [powering, setPowering] = useState<AgentRow | null>(null);
  const [jobsOf, setJobsOf] = useState<AgentRow | null>(null);
  const [reissuing, setReissuing] = useState<AgentRow | null>(null);
  const [snippet, setSnippet] = useState<{ agent: AgentRow; snippet: AgentSnippet; reissued?: boolean } | null>(null);

  const load = useCallback(() => {
    api
      .agents()
      .then((e) => {
        setEntries(e);
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, []);

  useEffect(() => {
    load();
    const t = setInterval(() => !document.hidden && load(), 5000);
    return () => clearInterval(t);
  }, [load]);

  const add = (
    <Button variant="primary" icon={<Plus className="size-4" />} onClick={() => setAdding(true)}>
      Add agent
    </Button>
  );
  if (!entries) return <Loading error={error} onRetry={load} />;

  return (
    <>
      <Section
        title={entries.length === 1 ? "1 agent" : `${entries.length} agents`}
        description="Driftwatch connects to each agent over Tailscale, encrypted and verified on both sides with mutual TLS."
        actions={entries.length > 0 && add}
      >
        <ErrorNote error={error} />
        <Card className="overflow-hidden">
          {entries.length === 0 ? (
            <EmptyState icon={<Server className="size-5" />} title="No agents yet">
              Add one for each machine you want to see logs from.
              <div className="mt-5">{add}</div>
            </EmptyState>
          ) : (
            <List>
              {entries.map(({ agent: a, status: s, power, acceptsJobs }) => {
                const off = expectedAway({ online: s.online, power });
                return (
                <ListItem
                  key={a.id}
                  icon={<Server className="size-4" />}
                  title={a.name}
                  badges={
                    <>
                      <Badge tone={s.online ? "ok" : off ? "neutral" : "bad"}>
                        <span className="size-1.5 rounded-full bg-current" />
                        {s.online ? "Online" : off ? "Off" : "Offline"}
                      </Badge>
                      {acceptsJobs && <Badge>Accepts jobs</Badge>}
                    </>
                  }
                  actions={
                    <Menu
                      items={[
                        { label: "Edit", icon: <Pencil className="size-3.5" />, onSelect: () => setEditing(a) },
                        { label: "Power control", icon: <Power className="size-3.5" />, onSelect: () => setPowering(a) },
                        { label: "Jobs", icon: <Container className="size-3.5" />, onSelect: () => setJobsOf(a) },
                        {
                          label: "Reissue certificate",
                          icon: <RotateCcw className="size-3.5" />,
                          onSelect: () => setReissuing(a),
                        },
                        {
                          label: "Remove",
                          icon: <Trash2 className="size-3.5" />,
                          danger: true,
                          onSelect: () => setDeleting(a),
                        },
                      ]}
                    />
                  }
                >
                  {s.online ? (
                    <span className="block">
                      {s.containers.length === 1 ? "1 container" : `${s.containers.length} containers`}
                      {s.latencyMs !== null && ` · ${s.latencyMs} ms away`}
                      {s.info && ` · version ${s.info.version}`}
                    </span>
                  ) : off ? (
                    <span className="block">{powerText(power)}</span>
                  ) : (
                    <>
                      {s.error && <span className="block break-words text-bad">{s.error}</span>}
                      <span className="block">
                        {s.lastSeen ? `Last seen ${relativeTime(s.lastSeen)}` : "Hasn't connected yet"}
                      </span>
                    </>
                  )}
                  <span className="block break-words text-fg-faint" title={`Certificate SHA-256 ${a.fingerprint}`}>
                    {a.address}:{a.port} · certificate from {formatDate(a.certIssuedAt)}
                  </span>
                </ListItem>
                );
              })}
            </List>
          )}
        </Card>
      </Section>

      {(adding || editing) && (
        <AgentForm
          agent={editing ?? undefined}
          onClose={() => {
            setAdding(false);
            setEditing(null);
          }}
          onSaved={(res) => {
            setAdding(false);
            setEditing(null);
            if (res) setSnippet(res);
            else toast("Changes saved");
            load();
            onChanged();
          }}
        />
      )}
      {snippet && (
        <SnippetDialog
          onClose={() => setSnippet(null)}
          agent={snippet.agent}
          snippet={snippet.snippet}
          reissued={snippet.reissued}
          online={entries.some((e) => e.agent.id === snippet.agent.id && e.status.online)}
        />
      )}
      {powering && (
        <PowerDialog
          agent={powering}
          onClose={() => setPowering(null)}
          onSaved={() => {
            setPowering(null);
            load();
            onChanged();
          }}
        />
      )}
      {jobsOf && <JobsDialog agent={jobsOf} onClose={() => setJobsOf(null)} onSaved={load} />}
      {reissuing && (
        <ConfirmDialog
          title={`Reissue the certificate for ${reissuing.name}?`}
          description="The current certificate stops working right away. The machine is offline until you put the new one on it."
          action="Reissue certificate"
          danger={false}
          onClose={() => setReissuing(null)}
          onConfirm={async () => {
            setSnippet({ ...(await api.reissueAgent(reissuing.id)), reissued: true });
            load();
          }}
        />
      )}
      {deleting && (
        <ConfirmDialog
          title={`Remove ${deleting.name}?`}
          description="Driftwatch stops connecting to this machine and forgets its certificate. The agent's containers keep running there until you remove them yourself."
          action="Remove agent"
          onClose={() => setDeleting(null)}
          onConfirm={async () => {
            await api.deleteAgent(deleting.id);
            toast(`${deleting.name} removed`);
            load();
            onChanged();
          }}
        />
      )}
    </>
  );
}

function AgentForm({
  onClose,
  onSaved,
  agent,
}: {
  onClose: () => void;
  onSaved: (res?: { agent: AgentRow; snippet: AgentSnippet }) => void;
  agent?: AgentRow;
}) {
  const [name, setName] = useState(agent?.name ?? "");
  const [address, setAddress] = useState(agent?.address ?? "");
  const [port, setPort] = useState(String(agent?.port ?? 7443));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const defaultAddress = `driftwatch-${slug(name)}`;

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      const body = { name, address: address.trim() || undefined, port: Number(port) || 7443 };
      if (agent) {
        await api.updateAgent(agent.id, body);
        onSaved();
      } else {
        onSaved(await api.createAgent(body));
      }
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open
      persistent={name !== (agent?.name ?? "") || address !== (agent?.address ?? "")}
      onClose={onClose}
      title={agent ? `Edit ${agent.name}` : "Add an agent"}
      description={agent ? undefined : "Next, you'll get the files to start the agent on this machine."}
    >
      <form onSubmit={submit} className="space-y-5">
        <Field label="Name" hint={agent ? undefined : "Shown in the sidebar."}>
          <Input
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder="NAS"
            autoFocus
            required
            maxLength={64}
          />
        </Field>
        <Field
          label="Tailscale name or IP address"
          hint={
            <>
              A short MagicDNS name is enough.
              {!agent && (
                <>
                  {" "}
                  Leave empty to use <Code>{defaultAddress}</Code>.
                </>
              )}
            </>
          }
        >
          <Input value={address} onChange={(e) => setAddress(e.target.value)} placeholder={agent ? "" : defaultAddress} />
        </Field>
        <Field label="Port">
          <Input className="w-28" value={port} onChange={(e) => setPort(e.target.value.replace(/\D/g, ""))} inputMode="numeric" />
        </Field>
        <ErrorNote error={error} />
        <ModalActions>
          <Button type="button" variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" loading={busy} disabled={!name.trim()}>
            {agent ? "Save changes" : "Continue"}
          </Button>
        </ModalActions>
      </form>
    </Modal>
  );
}
