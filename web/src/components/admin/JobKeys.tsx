import { Container, KeyRound, Network, Pencil, Plus, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { api } from "../../lib/api";
import { formatDate, relativeTime } from "../../lib/format";
import { href } from "../../lib/router";
import type { JobKey, JobKeys as Keys, JobLan, Machine, NewJobKey, RegistryLogin } from "../../lib/types";
import {
  Badge,
  Button,
  Card,
  Code,
  CodeBlock,
  ConfirmDialog,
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
  Segmented,
  Spinner,
  toast,
} from "../ui";
import { Expiry, expiresIn } from "./Expiry";
import { LimitFields, limitsText, useLimits } from "./Limits";
import { LoginScope, RegistryLogins, useLogins } from "./RegistryLogins";
import { MachineScope, scopeProblem, scopeSummary, useMachines } from "./Scope";

const count = (n: number) => (n === 1 ? "1 job" : `${n} jobs`);

export function JobKeys() {
  const [data, setData] = useState<Keys | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<JobKey | "new" | null>(null);
  const [created, setCreated] = useState<{ name: string; key: NewJobKey } | null>(null);
  const [revoking, setRevoking] = useState<JobKey | null>(null);
  const machines = useMachines();
  const logins = useLogins();

  const load = useCallback(() => {
    api
      .jobKeys()
      .then((d) => {
        setData(d);
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, []);
  // How many jobs a key has changes by itself.
  useEffect(() => {
    load();
    const t = setInterval(() => !document.hidden && load(), 5000);
    return () => clearInterval(t);
  }, [load]);

  if (!data) return <Loading error={error} onRetry={load} />;

  const full = data.keys.length >= data.maxKeys;
  const newKey = (
    <Button variant="primary" icon={<Plus className="size-4" />} onClick={() => setEditing("new")} disabled={full}>
      New key
    </Button>
  );
  // As of now, while the question is open.
  const ends = revoking ? (data.keys.find((k) => k.id === revoking.id)?.jobs ?? 0) : 0;

  return (
    <div className="space-y-12">
      <Section
        title="Keys"
        description={
          <>
            Each key is for one program or computer, and expires by itself. Which machines accept jobs is set under{" "}
            <a href={href({ name: "admin", tab: "agents" })} className="font-medium text-accent hover:underline">
              Agents
            </a>
            .
          </>
        }
        actions={data.keys.length > 0 && newKey}
      >
        <ErrorNote error={error} />
        {full && <Note>You've reached the limit of {data.maxKeys} keys. Revoke one to add another.</Note>}
        <Card className="overflow-hidden">
          {data.keys.length === 0 ? (
            <EmptyState icon={<Container className="size-5" />} title="No keys yet">
              Create one to run a container on another machine, with your own files.
              <div className="mt-5">{newKey}</div>
            </EmptyState>
          ) : (
            <List>
              {data.keys.map((k) => (
                <ListItem
                  key={k.id}
                  icon={<KeyRound className="size-4" />}
                  title={k.name}
                  muted={k.expired}
                  onOpen={() => setEditing(k)}
                  badges={
                    <>
                      {k.expired && <Badge tone="bad">Expired</Badge>}
                      {k.jobs > 0 && <Badge tone="ok">{count(k.jobs)}</Badge>}
                    </>
                  }
                  actions={
                    <Menu
                      items={[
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
                  <span className="block break-words">
                    {scopeSummary(k.permissions.machines, null, machines).machines}
                    {k.permissions.limits && ` · at most ${limitsText(k.permissions.limits)}`}
                    {k.permissions.maxOpen !== undefined && ` · ${count(k.permissions.maxOpen)} at once`}
                  </span>
                  {k.permissions.logins && logins.data && (
                    <span className="block break-words">
                      Private images from{" "}
                      {logins.data.logins
                        .filter((l) => k.permissions.logins?.includes(l.id))
                        .map((l) => l.scope)
                        .join(", ")}
                    </span>
                  )}
                  <span className="block text-fg-faint">
                    Starts with {k.hint} · {k.expired ? "expired" : "expires"} {formatDate(k.expiresAt)} ·{" "}
                    {k.lastUsedAt ? `last used ${relativeTime(k.lastUsedAt)}` : "never used"}
                  </span>
                </ListItem>
              ))}
            </List>
          )}
        </Card>
        <Footnote>Whoever has a key can run any image on its machines, with access to the internet, within the limits of the key and of the
          machine.</Footnote>
      </Section>

      <RegistryLogins
        {...logins}
        onChanged={() => {
          logins.load();
          load();
        }}
      />

      <Lan />

      {editing && (
        <KeyDialog
          existing={editing === "new" ? null : editing}
          maxDays={data.maxDays}
          open={{ usual: data.defaultOpen, most: data.maxOpen }}
          machines={machines}
          logins={logins.data?.logins ?? null}
          onClose={() => setEditing(null)}
          onSaved={(c) => {
            setEditing(null);
            if (c) setCreated(c);
            else toast("Changes saved");
            load();
            // How many keys may use each.
            logins.load();
          }}
        />
      )}
      {created && <CreatedDialog created={created} onClose={() => setCreated(null)} />}
      {revoking && (
        <ConfirmDialog
          title={`Revoke “${revoking.name}”?`}
          description={
            <>
              Programs using this key lose access right away, and its jobs end, also those that run.{" "}
              {ends > 0 ? (
                <strong className="font-medium text-bad">
                  {ends === 1 ? "1 job waits or runs now." : `${ends} jobs wait or run now.`}
                </strong>
              ) : (
                "None waits or runs now."
              )}
            </>
          }
          action={ends > 0 ? `Revoke key and end ${count(ends)}` : "Revoke key"}
          onClose={() => setRevoking(null)}
          onConfirm={async () => {
            await api.revokeJobKey(revoking.id);
            toast("Key revoked");
            load();
            logins.load();
          }}
        />
      )}
    </div>
  );
}

function KeyDialog({
  existing,
  maxDays,
  open,
  machines,
  logins,
  onClose,
  onSaved,
}: {
  existing: JobKey | null;
  maxDays: number;
  /** Jobs that may wait or run. */
  open: { usual: number; most: number };
  machines: Machine[] | null;
  /** `null` until they are there, or if they can't be read: the key then keeps what it has. */
  logins: RegistryLogin[] | null;
  onClose: () => void;
  onSaved: (created: { name: string; key: NewJobKey } | null) => void;
}) {
  const before = existing?.permissions.machines ?? null;
  const [name, setName] = useState(existing?.name ?? "");
  const [days, setDays] = useState(90);
  const [chosen, setChosen] = useState<string[] | null>(before);
  const limits = useLimits(existing?.permissions.limits ?? {});
  const openBefore = String(existing?.permissions.maxOpen ?? open.usual);
  const [maxOpen, setMaxOpen] = useState(openBefore);
  const loginsBefore = existing?.permissions.logins ?? [];
  const [chosenLogins, setChosenLogins] = useState(loginsBefore);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  return (
    <Modal
      open
      persistent={
        name !== (existing?.name ?? "") ||
        JSON.stringify(chosen) !== JSON.stringify(before) ||
        limits.changed ||
        maxOpen !== openBefore ||
        JSON.stringify(chosenLogins) !== JSON.stringify(loginsBefore)
      }
      onClose={onClose}
      title={existing ? `Edit “${existing.name}”` : "New key"}
      description={
        existing
          ? `Jobs that were submitted before go on, with what they asked for.${
              loginsBefore.length > 0 ? " But those that still wait need the registry login for their image when they start." : ""
            }`
          : undefined
      }
    >
      <form
        className="space-y-5"
        onChange={() => setError(null)}
        onSubmit={async (e) => {
          e.preventDefault();
          const n = Number(maxOpen);
          const count = Number.isInteger(n) && n >= 1 && n <= open.most ? null : `A key can have between 1 and ${open.most} jobs at once.`;
          const problem = scopeProblem(chosen, null) ?? limits.problem ?? count;
          if (problem) {
            setError(problem);
            return;
          }
          setSaving(true);
          setError(null);
          // One that was deleted meanwhile can't be saved.
          const there = chosenLogins.filter((id) => logins === null || logins.some((l) => l.id === id));
          const permissions = {
            machines: chosen,
            limits: limits.limits,
            maxOpen: n,
            ...(there.length > 0 && { logins: there }),
          };
          try {
            if (existing) {
              await api.updateJobKey(existing.id, { name, permissions });
              onSaved(null);
            } else {
              onSaved({ name, key: await api.createJobKey({ name, expiresAt: expiresIn(days, maxDays), permissions }) });
            }
          } catch (err) {
            setError((err as Error).message);
            setSaving(false);
          }
        }}
      >
        <Field label="Name" hint="Which program or computer uses it.">
          <Input
            value={name}
            maxLength={64}
            autoFocus={!existing}
            required
            placeholder="Video converter"
            onChange={(e) => setName(e.target.value)}
          />
        </Field>
        <Expiry existing={existing?.expiresAt} days={days} maxDays={maxDays} onChange={setDays} />
        {/* Only machines with an agent can run jobs. */}
        <MachineScope
          value={chosen}
          onChange={(v) => {
            setChosen(v);
            setError(null);
          }}
          machines={machines && machines.filter((m) => m.kind === "agent")}
        />
        <LoginScope value={chosenLogins} onChange={setChosenLogins} logins={logins ?? []} />
        <LimitFields of={limits} hint="A machine can have limits too, and the lower one counts. A job that asks for more is refused." />
        <Field label="Jobs at once" hint="How many of its jobs may wait or run, on all machines together.">
          <Input value={maxOpen} inputMode="numeric" autoComplete="off" required onChange={(e) => setMaxOpen(e.target.value)} />
        </Field>
        <ErrorNote error={error} />
        <ModalActions>
          <Button type="button" variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" loading={saving} disabled={!name.trim()}>
            {existing ? "Save changes" : "Create key"}
          </Button>
        </ModalActions>
      </form>
    </Modal>
  );
}

/** The only time the key is shown. No command here has the key in it: it would end up in the shell's history. */
function CreatedDialog({ created, onClose }: { created: { name: string; key: NewJobKey }; onClose: () => void }) {
  return (
    <Modal open wide persistent onClose={onClose} title="Your new key" description={`“${created.name}” is ready.`}>
      <div className="space-y-4">
        <Note tone="warn">
          Copy it now, because it won't be shown again. Anyone who has it can run containers on its machines until it
          expires or you revoke it.
        </Note>
        {created.key.lanProblem && (
          <Note tone="warn">
            <span className="block font-medium">This key has no address on your LAN</span>
            It uses the public URL instead, and jobs can't run until Driftwatch knows its address: {created.key.lanProblem}.
          </Note>
        )}
        <CodeBlock filename="Key" code={created.key.token} />
        <CodeBlock filename="On a computer" code="dw login" />
        <p className="text-[13px] leading-relaxed text-fg-muted">
          <Code>dw login</Code> asks for the key and stores it. A program takes it from <Code>DRIFTWATCH_JOB_KEY_FILE</Code>,
          the path of a file with the key, or from <Code>DRIFTWATCH_JOB_KEY</Code>.
        </p>
        <ModalActions>
          <Button variant="primary" onClick={onClose}>
            Done
          </Button>
        </ModalActions>
      </div>
    </Modal>
  );
}

/** Where agents and submitters reach Driftwatch on the LAN. */
function Lan() {
  const [lan, setLan] = useState<JobLan | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState(false);
  const load = useCallback(() => {
    setError(null);
    setLan(null);
    api
      .jobLan()
      .then(setLan)
      .catch((e) => setError(e.message));
  }, []);
  useEffect(load, [load]);

  return (
    <Section
      title="Address on the LAN"
      description="Where Driftwatch is on your own network. The files of a job go through it, never over Tailscale."
      actions={
        lan && (
          <>
            <Button onClick={load}>Check again</Button>
            <Button onClick={() => setEditing(true)}>Change</Button>
          </>
        )
      }
    >
      {error ? (
        <Loading error={error} onRetry={load} />
      ) : (
        <Card className="overflow-hidden">
          {!lan ? (
            <div className="flex items-center gap-3 px-5 py-4 text-[13px] text-fg-muted">
              <Spinner /> Checking whether Driftwatch reaches itself…
            </div>
          ) : (
            <List>
              <ListItem
                icon={<Network className="size-4" />}
                title={lan.address ?? lan.set ?? "Not found"}
                badges={<Badge tone={lan.address ? "ok" : "bad"}>{lan.address ? "Works" : "Doesn't work"}</Badge>}
              >
                <span className="block">{lan.set ? "Set by hand" : "Looked up in Docker on this server"}</span>
                {lan.problem && <span className="block break-words text-bad">{lan.problem}</span>}
              </ListItem>
            </List>
          )}
        </Card>
      )}
      <Footnote>
        The address is part of each key. Keys made before a change try the old one first, then the public URL.
      </Footnote>
      {editing && lan && (
        <LanDialog
          set={lan.set}
          onClose={() => setEditing(false)}
          onSaved={() => {
            setEditing(false);
            toast("Address saved");
            load();
          }}
        />
      )}
    </Section>
  );
}

/** An IP address with a port, as the server wants it. */
const ADDRESS = /^(\d{1,3}(\.\d{1,3}){3}|\[[0-9a-f:.]+\]):\d{1,5}$/i;

function LanDialog({ set, onClose, onSaved }: { set: string | null; onClose: () => void; onSaved: () => void }) {
  const [byHand, setByHand] = useState(set !== null);
  const [address, setAddress] = useState(set ?? "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  return (
    <Modal
      open
      persistent={byHand !== (set !== null) || address !== (set ?? "")}
      onClose={onClose}
      title="Address on the LAN"
      description="Where the reverse proxy in front of Driftwatch listens."
    >
      <form
        className="space-y-5"
        onSubmit={async (e) => {
          e.preventDefault();
          if (byHand && !ADDRESS.test(address.trim())) {
            setError("Enter an IP address with its port, such as 192.168.1.10:443.");
            return;
          }
          setBusy(true);
          setError(null);
          try {
            await api.setJobLan(byHand ? address.trim() : null);
            onSaved();
          } catch (err) {
            setError((err as Error).message);
            setBusy(false);
          }
        }}
      >
        <Field
          group
          label="Address"
          hint={
            byHand
              ? "An IP address and a port. Driftwatch checks that it reaches itself there before it saves it."
              : "Driftwatch looks for the container that publishes the port of its public URL on one address."
          }
        >
          <Segmented
            className="flex w-full"
            value={byHand ? "hand" : "auto"}
            onChange={(v) => {
              setByHand(v === "hand");
              setError(null);
            }}
            items={[
              { value: "auto", label: "Find it" },
              { value: "hand", label: "Set by hand" },
            ]}
          />
          {byHand && (
            <Input
              value={address}
              aria-label="IP address and port"
              autoFocus={!set}
              autoComplete="off"
              spellCheck={false}
              placeholder="192.168.1.10:443"
              onChange={(e) => setAddress(e.target.value)}
            />
          )}
        </Field>
        <ErrorNote error={error} />
        <ModalActions>
          <Button type="button" variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" loading={busy} disabled={byHand && !address.trim()}>
            {byHand ? "Check and save" : "Save"}
          </Button>
        </ModalActions>
      </form>
    </Modal>
  );
}
