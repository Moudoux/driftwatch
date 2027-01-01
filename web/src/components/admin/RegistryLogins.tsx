import { LockKeyhole, Package, Plus, RefreshCw, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { api } from "../../lib/api";
import { formatDate } from "../../lib/format";
import type { RegistryLogin, RegistryLogins as Logins } from "../../lib/types";
import {
  Button,
  Card,
  Checkbox,
  Code,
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
  toast,
} from "../ui";

const keys = (n: number) => (n === 1 ? "1 key" : `${n} keys`);

/** The stored logins, for their own section and for the keys. */
export function useLogins() {
  const [data, setData] = useState<Logins | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(() => {
    api
      .registryLogins()
      .then((d) => {
        setData(d);
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, []);
  useEffect(load, [load]);
  return { data, error, load };
}

/** Which logins a key may use. Nothing if there are none to choose from. */
export function LoginScope({
  value,
  onChange,
  logins,
}: {
  value: number[];
  onChange: (v: number[]) => void;
  logins: RegistryLogin[];
}) {
  if (logins.length === 0) return null;
  return (
    <Field
      group
      label="Registry logins"
      hint="Without its login, a key can't use the images under a path. If two paths fit an image, the longer one counts."
    >
      <div className="max-h-52 space-y-2.5 overflow-y-auto rounded-lg border border-line px-3.5 py-3">
        {logins.map((l) => (
          <Checkbox
            key={l.id}
            checked={value.includes(l.id)}
            onChange={(on) => onChange(on ? [...value, l.id] : value.filter((id) => id !== l.id))}
            label={<span className="break-all">{l.scope}</span>}
          />
        ))}
      </div>
    </Field>
  );
}

/** Logins for private images. What is in them never comes back from the server. */
export function RegistryLogins({
  data,
  error,
  load,
  onChanged,
}: ReturnType<typeof useLogins> & {
  /** Also the keys, which lose a login that is deleted. */
  onChanged: () => void;
}) {
  const [editing, setEditing] = useState<RegistryLogin | "new" | null>(null);
  const [deleting, setDeleting] = useState<RegistryLogin | null>(null);
  const full = data !== null && data.logins.length >= data.maxLogins;
  const add = (
    <Button icon={<Plus className="size-4" />} onClick={() => setEditing("new")} disabled={full}>
      Add login
    </Button>
  );

  return (
    <Section
      title="Registry logins"
      description="For private images. Each login is for a registry and a path, and only keys that have it may use the images there."
      actions={data !== null && data.logins.length > 0 && add}
    >
      {!data ? (
        <Loading error={error} onRetry={load} />
      ) : (
        <>
          <ErrorNote error={error} />
          {full && <Note>You've reached the limit of {data.maxLogins} logins. Delete one to add another.</Note>}
          <Card className="overflow-hidden">
            {data.logins.length === 0 ? (
              <EmptyState icon={<LockKeyhole className="size-5" />} title="No logins yet">
                Jobs can use public images, and those that are on the machine already.
                <div className="mt-5">{add}</div>
              </EmptyState>
            ) : (
              <List>
                {data.logins.map((l) => (
                  <ListItem
                    key={l.id}
                    icon={<Package className="size-4" />}
                    title={l.scope}
                    actions={
                      <Menu
                        items={[
                          {
                            label: "Replace",
                            icon: <RefreshCw className="size-3.5" />,
                            onSelect: () => setEditing(l),
                          },
                          {
                            label: "Delete",
                            icon: <Trash2 className="size-3.5" />,
                            danger: true,
                            onSelect: () => setDeleting(l),
                          },
                        ]}
                      />
                    }
                  >
                    <span className="block">{l.keys === 0 ? "No key may use it" : `${keys(l.keys)} may use it`}</span>
                    <span className="block text-fg-faint">
                      {l.changedAt === l.createdAt ? "Added" : "Replaced"} {formatDate(l.changedAt)}
                    </span>
                  </ListItem>
                ))}
              </List>
            )}
          </Card>
        </>
      )}
      <Footnote>
        Logins are stored as plain text in Driftwatch's database, and a machine sees one while it pulls an image. Use a token that can
        only read packages.
      </Footnote>
      {editing && (
        <LoginDialog
          existing={editing === "new" ? null : editing}
          onClose={() => setEditing(null)}
          onSaved={() => {
            toast(editing === "new" ? "Login added" : "Login replaced");
            setEditing(null);
            onChanged();
          }}
        />
      )}
      {deleting && (
        <ConfirmDialog
          title={`Delete the login for ${deleting.scope}?`}
          description={
            <>
              {deleting.keys > 0 && <>{keys(deleting.keys)} will lose it. </>}
              Its images then need no login in Driftwatch:{" "}
              <strong className="font-medium text-bad">
                every key can run those that are still on its machines.
              </strong>{" "}
              To change the token, replace the login instead.
            </>
          }
          action="Delete login"
          onClose={() => setDeleting(null)}
          onConfirm={async () => {
            await api.deleteRegistryLogin(deleting.id);
            toast("Login deleted");
            onChanged();
          }}
        />
      )}
    </Section>
  );
}

function LoginDialog({
  existing,
  onClose,
  onSaved,
}: {
  existing: RegistryLogin | null;
  onClose: () => void;
  onSaved: () => void;
}) {
  const [scope, setScope] = useState("");
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  return (
    <Modal
      open
      persistent={scope !== "" || username !== "" || password !== ""}
      onClose={onClose}
      title={existing ? `Replace the login for ${existing.scope}` : "Add a registry login"}
      description={existing ? "Its keys keep it, and jobs that wait use the new one." : undefined}
    >
      <form
        className="space-y-5"
        autoComplete="off"
        onChange={() => setError(null)}
        onSubmit={async (e) => {
          e.preventDefault();
          setSaving(true);
          setError(null);
          try {
            if (existing) await api.replaceRegistryLogin(existing.id, { username: username.trim(), password });
            else await api.addRegistryLogin({ scope, username: username.trim(), password });
            onSaved();
          } catch (err) {
            setError((err as Error).message);
            setSaving(false);
          }
        }}
      >
        {!existing && (
          <Field
            label="Registry and path"
            hint={
              <>
                Such as <Code>ghcr.io/example</Code>, or <Code>docker.io/example</Code> for Docker Hub. From then on, a key needs this
                login for every image below that path, also for public ones.
              </>
            }
          >
            <Input
              value={scope}
              autoFocus
              required
              autoComplete="off"
              autoCapitalize="none"
              spellCheck={false}
              placeholder="ghcr.io/example"
              onChange={(e) => setScope(e.target.value)}
            />
          </Field>
        )}
        <Field label="User name">
          <Input
            value={username}
            autoFocus={existing !== null}
            required
            autoComplete="off"
            autoCapitalize="none"
            spellCheck={false}
            onChange={(e) => setUsername(e.target.value)}
          />
        </Field>
        <Field
          label="Token"
          hint="Use one that can only read packages. It isn't shown again, and isn't checked now: the first job that uses it shows whether it works."
        >
          <Input
            type="password"
            value={password}
            required
            autoComplete="new-password"
            onChange={(e) => setPassword(e.target.value)}
          />
        </Field>
        <ErrorNote error={error} />
        <ModalActions>
          <Button type="button" variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button
            type="submit"
            variant="primary"
            loading={saving}
            disabled={!username.trim() || !password || (!existing && !scope.trim())}
          >
            {existing ? "Replace login" : "Add login"}
          </Button>
        </ModalActions>
      </form>
    </Modal>
  );
}
