import { ShieldAlert, ShieldCheck } from "lucide-react";
import { type ReactNode, useCallback, useEffect, useState } from "react";
import { api } from "../lib/api";
import { formatDate, relativeTime } from "../lib/format";
import type { HostView, KnownLogin, Machine, SeenLogin } from "../lib/types";
import {
  Badge,
  Button,
  Card,
  CardTitle,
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
  Modal,
  ModalActions,
  Note,
  toast,
} from "./ui";

const REFRESH = 15_000;

/** Why there is no host data, or why it can't be trusted to be current. */
function trouble(h: HostView): string | null {
  switch (h.state) {
    case "ok":
      return h.stopped ? "The host collector has stopped. This may be out of date, and new logins aren't noticed." : null;
    case "missing":
      return "The host collector's state file is missing.";
    case "invalid":
      return `The host collector's state file can't be read: ${h.reason ?? "unknown reason"}.`;
    case "oldAgent":
      return "This agent is too old to report on its host. Update its image.";
    case "failed":
      return "The agent didn't report on its host.";
    case "notSetUp":
      return h.expected ? "The host collector was set up here before, but isn't anymore." : null;
    default:
      return null;
  }
}

function Item({ label, bad, children }: { label: string; bad?: boolean; children: ReactNode }) {
  return (
    <div className="min-w-0">
      <dt className="text-xs text-fg-faint">{label}</dt>
      <dd className={`mt-1 break-words text-[13px] ${bad ? "text-warn" : "text-fg"}`}>{children}</dd>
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
      <Footnote>
        Logins, updates and failed services aren't watched on this machine. To set that up, see “Host alerts” in the
        README (<Code>DRIFTWATCH_HOST_STATE</Code>).
      </Footnote>
    );

  const why = trouble(host);
  const s = host.data?.status;
  const restart = s?.restartNeeded;
  const unknown = <span className="text-fg-faint">Unknown</span>;
  return (
    <>
      <Card className="divide-y divide-line">
        <div className="space-y-4 px-5 py-4">
          <CardTitle>Host</CardTitle>
          {why && (
            <Note tone="warn">
              {why}
              {host.expected && host.state !== "ok" && host.state !== "failed" && (
                <div className="mt-2.5">
                  <Button size="sm" onClick={() => setForgetting(true)}>
                    I removed it on purpose
                  </Button>
                </div>
              )}
            </Note>
          )}
          <ErrorNote error={error} />
          {host.data && s && (
            <dl className="grid grid-cols-2 gap-x-6 gap-y-4 sm:grid-cols-3 xl:grid-cols-5">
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
        <div>
          <div className="px-5 pt-4">
            <CardTitle>Logins</CardTitle>
          </div>
          <Logins logins={host.logins} onChanged={load} />
        </div>
      </Card>
      {forgetting && (
        <ConfirmDialog
          title={`Stop watching for ${m.name}'s collector?`}
          description="Use this if you removed the host collector. You won't be warned that it's missing anymore. Logins and approvals are kept, and watching resumes if the collector comes back."
          action="Stop watching"
          danger={false}
          onClose={() => setForgetting(false)}
          onConfirm={async () => {
            await api.forgetHost(m.id);
            load();
          }}
        />
      )}
    </>
  );
}

const LOGINS_PAGE = 6;

/** Logins seen, each once per user, key and address, with a button to approve. */
export function Logins({
  logins,
  machines,
  onChanged,
  empty = { title: "No logins yet", text: "SSH and console logins show up here." },
}: {
  logins: SeenLogin[];
  /** Names to show, where the list covers several machines. */
  machines?: Map<string, string>;
  onChanged: () => void;
  /** What to say when there are none. */
  empty?: { title: string; text: string };
}) {
  const [approving, setApproving] = useState<SeenLogin | null>(null);
  const [shown, setShown] = useState(LOGINS_PAGE);
  if (logins.length === 0)
    return (
      <EmptyState icon={<ShieldCheck className="size-5" />} title={empty.title}>
        {empty.text}
      </EmptyState>
    );
  return (
    <>
      <div>
        <List>
          {logins.slice(0, shown).map((l) => {
            const { login } = l;
            const Icon = l.known ? ShieldCheck : ShieldAlert;
            return (
              <ListItem
                key={login.id}
                icon={<Icon className={cx("size-4", l.known ? "text-ok" : "text-warn")} />}
                title={login.user || "No user name"}
                badges={machines && <Badge>{machines.get(login.machine) ?? login.machine}</Badge>}
                actions={
                  l.known ? (
                    <Badge tone="ok">Approved</Badge>
                  ) : l.approvable ? (
                    <Button size="sm" onClick={() => setApproving(l)}>
                      Approve
                    </Button>
                  ) : (
                    <span className="text-xs text-fg-faint" title="Only SSH logins with a key can be approved.">
                      Can't be approved
                    </span>
                  )
                }
              >
                <span className="block break-words">
                  {login.kind === "console" ? `On the console (${login.source})` : `From ${login.source || "an unknown address"}`}
                  {" · "}
                  <span title={`First seen ${formatDate(login.firstAt)}, last ${formatDate(login.lastAt)}`}>
                    {relativeTime(login.lastAt)}
                    {login.count > 1 && `, ${login.count} times in total`}
                  </span>
                </span>
                <span className="block break-all text-fg-faint">
                  {login.key ? <span className="font-mono">{login.key}</span> : login.method ? `Signed in with ${login.method}` : "Without a key"}
                </span>
              </ListItem>
            );
          })}
        </List>
        {logins.length > shown && (
          <div className="border-t border-line p-2">
            <Button variant="ghost" size="sm" className="w-full" onClick={() => setShown(logins.length)}>
              Show all {logins.length}
            </Button>
          </div>
        )}
      </div>
      {approving && (
        <ApproveDialog
          key={approving.login.id}
          seen={approving}
          machine={machines?.get(approving.login.machine)}
          onClose={() => setApproving(null)}
          onDone={() => {
            setApproving(null);
            toast("Login approved");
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
      description="You won't be alerted about this login anymore. It only counts if the user, key and address all match."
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
          label="Address or range"
          hint="You can use a range that includes this address, such as 192.168.1.0/24. Keep it small: with a stolen key, anyone in the range could log in without an alert."
        >
          <Input className="[&_input]:font-mono" value={source} spellCheck={false} onChange={(e) => setSource(e.target.value)} />
        </Field>
        <ErrorNote error={error} />
        <ModalActions>
          <Button variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" loading={saving} disabled={!source.trim()}>
            Approve login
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
  const [removing, setRemoving] = useState<KnownLogin | null>(null);
  if (known.length === 0)
    return (
      <EmptyState icon={<ShieldCheck className="size-5" />} title="No approved logins">
        Logins you approve above are listed here.
      </EmptyState>
    );
  return (
    <>
      <List>
        {known.map((k) => (
          <ListItem
            key={k.id}
            icon={<ShieldCheck className="size-4 text-ok" />}
            title={k.user}
            badges={<Badge>{machines.get(k.machine) ?? k.machine}</Badge>}
            actions={
              <Button size="sm" variant="ghost" onClick={() => setRemoving(k)}>
                Remove
              </Button>
            }
          >
            <span className="block break-words">
              From {k.source.replace(/\/(32|128)$/, "")} · approved {formatDate(k.createdAt)}
            </span>
            <span className="block break-all font-mono text-fg-faint">{k.key}</span>
          </ListItem>
        ))}
      </List>
      {removing && (
        <ConfirmDialog
          title={`Remove the approval for ${removing.user}?`}
          description="This doesn't block the login. It only counts as unknown again."
          action="Remove approval"
          onClose={() => setRemoving(null)}
          onConfirm={async () => {
            await api.removeKnownLogin(removing.id);
            toast("Approval removed");
            onChanged();
          }}
        />
      )}
    </>
  );
}
