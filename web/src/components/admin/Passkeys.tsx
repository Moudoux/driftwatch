import { Fingerprint, Link2, Pencil, Plus, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { api } from "../../lib/api";
import { formatDate, relativeTime } from "../../lib/format";
import type { Passkey } from "../../lib/types";
import { guessDeviceName, registerPasskey } from "../../lib/webauthn";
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
  Section,
  toast,
} from "../ui";

export function Passkeys() {
  const [keys, setKeys] = useState<Passkey[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const [renaming, setRenaming] = useState<Passkey | null>(null);
  const [deleting, setDeleting] = useState<Passkey | null>(null);
  const [invite, setInvite] = useState<{ url: string; expiresAt: number } | null>(null);

  const load = useCallback(() => {
    api
      .passkeys()
      .then((k) => {
        setKeys(k);
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, []);
  useEffect(load, [load]);

  if (!keys) return <Loading error={error} onRetry={load} />;

  return (
    <>
      <Section
        title="Passkeys"
        description="Everyone who signs in shares the same view and settings."
        actions={
          <>
            <Button
              icon={<Link2 className="size-4" />}
              onClick={async () => {
                try {
                  setInvite(await api.createInvite());
                } catch (e) {
                  toast((e as Error).message, true);
                }
              }}
            >
              Invite a device
            </Button>
            <Button variant="primary" icon={<Plus className="size-4" />} onClick={() => setAdding(true)}>
              Add passkey
            </Button>
          </>
        }
      >
        <ErrorNote error={error} />
        <Card className="overflow-hidden">
          {keys.length === 0 ? (
            <EmptyState icon={<Fingerprint className="size-5" />} title="No passkeys yet">
              Add one to sign in with your fingerprint, face or device PIN.
            </EmptyState>
          ) : (
            <List>
              {keys.map((p) => (
                <ListItem
                  key={p.id}
                  icon={<Fingerprint className="size-4" />}
                  title={p.name}
                  badges={p.current && <Badge tone="accent">This session</Badge>}
                  actions={
                    <Menu
                      items={[
                        { label: "Rename", icon: <Pencil className="size-3.5" />, onSelect: () => setRenaming(p) },
                        {
                          label: "Delete",
                          icon: <Trash2 className="size-3.5" />,
                          danger: true,
                          disabled: keys.length <= 1,
                          hint: keys.length <= 1 ? "You can't delete your last passkey." : undefined,
                          onSelect: () => setDeleting(p),
                        },
                      ]}
                    />
                  }
                >
                  Added {formatDate(p.createdAt)} ·{" "}
                  {p.lastUsedAt ? `last used ${relativeTime(p.lastUsedAt)}` : "never used"}
                </ListItem>
              ))}
            </List>
          )}
        </Card>
        <Footnote>
          Locked out? Run <Code>docker exec -it driftwatch driftwatch invite</Code> on the control server to get a
          one-time sign-up link.
        </Footnote>
      </Section>

      {adding && <AddPasskey onClose={() => setAdding(false)} onAdded={load} />}
      {renaming && <Rename passkey={renaming} onClose={() => setRenaming(null)} onDone={load} />}
      {deleting && (
        <ConfirmDialog
          title={`Delete “${deleting.name}”?`}
          description="Devices signed in with this passkey are signed out, and can't use it again."
          action="Delete passkey"
          onClose={() => setDeleting(null)}
          onConfirm={async () => {
            await api.deletePasskey(deleting.id);
            toast("Passkey deleted");
            load();
          }}
        />
      )}
      {invite && (
        <Modal
          open
          wide
          onClose={() => setInvite(null)}
          title="Invite a device"
          description={`Open this link on the other device to set up sign-in there. It works once, until ${new Date(invite.expiresAt * 1000).toLocaleTimeString(undefined, { timeStyle: "short" })}.`}
        >
          <CodeBlock filename="Invite link" code={invite.url} />
          <ModalActions>
            <Button variant="primary" onClick={() => setInvite(null)}>
              Done
            </Button>
          </ModalActions>
        </Modal>
      )}
    </>
  );
}

function AddPasskey({ onClose, onAdded }: { onClose: () => void; onAdded: () => void }) {
  const [name, setName] = useState(guessDeviceName);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  return (
    <Modal
      open
      onClose={onClose}
      title="Add a passkey"
      description="It is saved on this device or in your password manager. To add another device, invite it instead."
    >
      <form
        className="space-y-4"
        onSubmit={async (e) => {
          e.preventDefault();
          setBusy(true);
          setError(null);
          try {
            await registerPasskey(name);
            toast("Passkey added");
            onAdded();
            onClose();
          } catch (err) {
            setError((err as Error).message);
          } finally {
            setBusy(false);
          }
        }}
      >
        <Field label="Name" hint="So you can tell your passkeys apart.">
          <Input value={name} onChange={(e) => setName(e.target.value)} maxLength={64} autoFocus />
        </Field>
        <ErrorNote error={error} />
        <ModalActions>
          <Button type="button" variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" loading={busy} icon={<Fingerprint className="size-3.5" />}>
            Create passkey
          </Button>
        </ModalActions>
      </form>
    </Modal>
  );
}

function Rename({ passkey, onClose, onDone }: { passkey: Passkey; onClose: () => void; onDone: () => void }) {
  const [name, setName] = useState(passkey.name);
  const [error, setError] = useState<string | null>(null);
  return (
    <Modal open onClose={onClose} title="Rename passkey">
      <form
        className="space-y-4"
        onSubmit={async (e) => {
          e.preventDefault();
          try {
            await api.renamePasskey(passkey.id, name);
            toast("Passkey renamed");
            onDone();
            onClose();
          } catch (err) {
            setError((err as Error).message);
          }
        }}
      >
        <Field label="Name">
          <Input value={name} onChange={(e) => setName(e.target.value)} maxLength={64} autoFocus />
        </Field>
        <ErrorNote error={error} />
        <ModalActions>
          <Button type="button" variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" disabled={!name.trim()}>
            Save changes
          </Button>
        </ModalActions>
      </form>
    </Modal>
  );
}
