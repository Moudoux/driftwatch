import { Check, ShieldAlert, ShieldCheck, Trash2 } from "lucide-react";
import { type ReactNode, useCallback, useEffect, useState } from "react";
import { api } from "../lib/api";
import { formatDate, relativeTime } from "../lib/format";
import type { HostView, KnownLogin, Machine, SeenLogin } from "../lib/types";
import { Badge, Button, Card, Code, EmptyState, ErrorNote, Field, IconButton, Input, Modal, ModalActions } from "./ui";

const REFRESH = 15_000;

/** Why there is no host data, or why it can't be trusted to be current. */
function trouble(h: HostView): string | null {
  switch (h.state) {
    case "ok":
      return h.stopped ? "The collector has stopped, so this may be out of date and new logins aren't seen." : null;
    case "missing":
      return "The collector's state file isn't there.";
    case "invalid":
      return `The collector's state file can't be used: ${h.reason ?? "unknown reason"}.`;
    case "oldAgent":
      return "This agent is from before host alerts. Update its image.";
    case "failed":
      return "The agent didn't answer for the host's state.";
    case "notSetUp":
      return h.expected ? "Host data was set up here before, but no longer is." : null;
    default:
      return null;
  }
}

function Item({ label, bad, children }: { label: string; bad?: boolean; children: ReactNode }) {
  return (
    <div className="min-w-0">
      <dt className="text-xs text-fg-faint">{label}</dt>
      <dd className={`mt-0.5 break-words text-[13px] ${bad ? "text-warn" : "text-fg"}`}>{children}</dd>
    </div>
  );
}

/** What the machine's collector says, and the logins there. */
export function HostState({ m }: { m: Machine }) {
  const [host, setHost] = useState<HostView | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [forgetting, setForgetting] = useState(false);
  const load = useCallback(() => {
    api
      .host(m.id)
      .then((h) => {
        setHost(h);
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, [m.id]);
  useEffect(() => {
    load();
    const t = setInterval(() => document.visibilityState === "visible" && load(), REFRESH);
    return () => clearInterval(t);
  }, [load, m.online]);

  if (!host) return <ErrorNote error={error} />;
  if (host.state === "offline" && host.logins.length === 0) return null;
  if (host.state === "notSetUp" && !host.expected)
    return (
      <p className="px-1 text-xs text-fg-faint">
        Logins, updates and failed services aren't watched here: <Code>DRIFTWATCH_HOST_STATE</Code> isn't set.
      </p>
    );

  const why = trouble(host);
  const s = host.data?.status;
  const restart = s?.restartNeeded;
  const unknown = <span className="text-fg-faint">not known</span>;
  return (
    <>
      <Card className="divide-y divide-line">
        <div className="space-y-4 px-5 py-4">
          <h2 className="text-[13px] font-medium text-fg">Host</h2>
          {why && (
            <div className="flex flex-wrap items-center gap-3 text-[13px] text-warn">
              <span className="min-w-0 flex-1">{why}</span>
              {host.expected && host.state !== "ok" && host.state !== "failed" && (
                <Button size="sm" onClick={() => setForgetting(true)}>
                  Stop expecting it
                </Button>
              )}
            </div>
          )}
          <ErrorNote error={error} />
          {host.data && s && (
            <dl className="grid grid-cols-2 gap-x-6 gap-y-4 sm:grid-cols-4">
              <Item label="Restart" bad={!!restart}>
                {restart === null
                  ? unknown
                  : !restart
                    ? "Not needed"
                    : restart === true || !restart.packages?.length
                      ? "Needed"
                      : `Needed: ${restart.packages.join(", ")}`}
              </Item>
              <Item label="Updates waiting" bad={!!s.updates?.length}>
                {s.updates === null
                  ? unknown
                  : s.updates.length === 0
                    ? "None"
                    : s.updates.map((u) => (
                        <div key={`${u.group} ${u.package}`} title={`Installed: ${u.installed}`}>
                          {u.package} {u.available}
                        </div>
                      ))}
              </Item>
              <Item label="Failed services" bad={!!s.failedUnits?.length}>
                {s.failedUnits === null
                  ? unknown
                  : s.failedUnits.length === 0
                    ? "None"
                    : s.failedUnits.map((u) => <div key={u}>{u}</div>)}
              </Item>
              <Item label="Package lists">
                {s.listsUpdatedAt === null ? unknown : `Refreshed ${relativeTime(s.listsUpdatedAt)}`}
              </Item>
              <Item label="Failed logins">{host.data.failedLogins.total}</Item>
            </dl>
          )}
        </div>
        <Logins logins={host.logins} onChanged={load} />
      </Card>
      {forgetting && (
        <Modal
          open
          onClose={() => setForgetting(false)}
          title={`Stop expecting host data from ${m.name}?`}
          description="For when you removed its collector. You aren't warned that it is missing any more. The logins and approvals stay, and it starts again by itself if the data comes back."
        >
          <ModalActions>
            <Button variant="ghost" onClick={() => setForgetting(false)}>
              Cancel
            </Button>
            <Button
              variant="danger"
              onClick={async () => {
                setForgetting(false);
                try {
                  await api.forgetHost(m.id);
                  load();
                } catch (e) {
                  setError((e as Error).message);
                }
              }}
            >
              Stop expecting it
            </Button>
          </ModalActions>
        </Modal>
      )}
    </>
  );
}

/** Logins seen, each once per user, key and address, with a button to approve. */
export function Logins({
  logins,
  machines,
  onChanged,
}: {
  logins: SeenLogin[];
  /** Names to show, where the list covers several machines. */
  machines?: Map<string, string>;
  onChanged: () => void;
}) {
  const [approving, setApproving] = useState<SeenLogin | null>(null);
  if (logins.length === 0)
    return (
      <EmptyState icon={<ShieldCheck className="size-5" />} title="No logins seen yet">
        SSH and console logins show up here.
      </EmptyState>
    );
  return (
    <>
      <ul className="max-h-[32rem] divide-y divide-line overflow-y-auto">
        {logins.map((l) => {
          const { login } = l;
          const Icon = l.known ? ShieldCheck : ShieldAlert;
          return (
            <li key={login.id} className="flex items-center gap-4 px-5 py-3">
              <Icon className={`size-4 shrink-0 ${l.known ? "text-ok" : "text-warn"}`} />
              <div className="min-w-0 flex-1">
                <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-[13px] text-fg">
                  <span className="break-all font-medium">{login.user || "(no user)"}</span>
                  <span className="break-all text-fg-muted">
                    {login.kind === "console" ? `console ${login.source}` : login.source || "(no address)"}
                  </span>
                  {machines && <Badge>{machines.get(login.machine) ?? login.machine}</Badge>}
                </div>
                <div className="mt-0.5 break-all font-mono text-xs text-fg-faint">
                  {login.key || login.method || "no key"}
                </div>
                <div className="mt-0.5 text-xs text-fg-faint" title={`First ${formatDate(login.firstAt)}`}>
                  Last {relativeTime(login.lastAt)}, {login.count === 1 ? "once" : `${login.count} times`}
                </div>
              </div>
              {l.known ? (
                <Badge tone="ok">Approved</Badge>
              ) : l.approvable ? (
                <Button size="sm" icon={<Check className="size-3.5" />} onClick={() => setApproving(l)}>
                  Approve
                </Button>
              ) : (
                <span className="text-xs text-fg-faint" title="Only SSH logins with a key can be approved.">
                  Always alerts
                </span>
              )}
            </li>
          );
        })}
      </ul>
      {approving && (
        <ApproveDialog
          key={approving.login.id}
          seen={approving}
          machine={machines?.get(approving.login.machine)}
          onClose={() => setApproving(null)}
          onDone={() => {
            setApproving(null);
            onChanged();
          }}
        />
      )}
    </>
  );
}

function ApproveDialog({
  seen: { login },
  machine,
  onClose,
  onDone,
}: {
  seen: SeenLogin;
  machine?: string;
  onClose: () => void;
  onDone: () => void;
}) {
  const [source, setSource] = useState(login.source);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  return (
    <Modal
      open
      onClose={onClose}
      persistent={source !== login.source}
      title={`Approve ${login.user}${machine ? ` on ${machine}` : ""}?`}
      description="Logins with this user, this key and this address are silent from now on. All three must match."
    >
      <form
        className="space-y-5"
        onSubmit={async (e) => {
          e.preventDefault();
          setSaving(true);
          setError(null);
          try {
            await api.approveLogin(login.id, source.trim());
            onDone();
          } catch (err) {
            setError((err as Error).message);
            setSaving(false);
          }
        }}
      >
        <Field group label="Key">
          <div className="break-all font-mono text-xs text-fg">{login.key}</div>
        </Field>
        <Field
          label="From"
          hint="This address, or a range that holds it, such as 192.168.1.0/24. A wider range means that a stolen key raises no alert from anywhere in it."
        >
          <Input className="[&_input]:font-mono" value={source} spellCheck={false} onChange={(e) => setSource(e.target.value)} />
        </Field>
        <ErrorNote error={error} />
        <ModalActions>
          <Button variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" loading={saving} disabled={!source.trim()}>
            Approve
          </Button>
        </ModalActions>
      </form>
    </Modal>
  );
}

export function KnownLogins({
  known,
  machines,
  onChanged,
}: {
  known: KnownLogin[];
  machines: Map<string, string>;
  onChanged: () => void;
}) {
  const [error, setError] = useState<string | null>(null);
  if (known.length === 0)
    return (
      <EmptyState icon={<ShieldCheck className="size-5" />} title="No approved logins">
        Until you approve one, every login alerts.
      </EmptyState>
    );
  return (
    <>
      <ErrorNote error={error} />
      <ul className="divide-y divide-line">
        {known.map((k) => (
          <li key={k.id} className="flex items-center gap-4 px-5 py-3">
            <div className="min-w-0 flex-1">
              <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-[13px] text-fg">
                <span className="break-all font-medium">{k.user}</span>
                <span className="break-all text-fg-muted">{k.source.replace(/\/(32|128)$/, "")}</span>
                <Badge>{machines.get(k.machine) ?? k.machine}</Badge>
              </div>
              <div className="mt-0.5 break-all font-mono text-xs text-fg-faint">{k.key}</div>
              <div className="mt-0.5 text-xs text-fg-faint">Approved {formatDate(k.createdAt)}</div>
            </div>
            <IconButton
              label="Remove approval"
              className="hover:!text-bad"
              onClick={async () => {
                setError(null);
                try {
                  await api.removeKnownLogin(k.id);
                } catch (e) {
                  setError((e as Error).message);
                }
                onChanged();
              }}
            >
              <Trash2 className="size-3.5" />
            </IconButton>
          </li>
        ))}
      </ul>
    </>
  );
}
