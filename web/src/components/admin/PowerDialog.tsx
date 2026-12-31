import { useEffect, useState } from "react";
import { api } from "../../lib/api";
import type { AgentRow, PowerSettings } from "../../lib/types";
import { Button, ErrorNote, Field, Input, Loading, Modal, ModalActions, Select, toast } from "../ui";

type Kind = PowerSettings["kind"] | "none";

/** How a machine is turned on and off. Each kind has its own fields. */
export function PowerDialog({ agent, onClose, onSaved }: { agent: AgentRow; onClose: () => void; onSaved: () => void }) {
  const [stored, setStored] = useState<PowerSettings | null | undefined>(undefined);
  const [kind, setKind] = useState<Kind>("none");
  const [address, setAddress] = useState("");
  const [username, setUsername] = useState("power");
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const load = () => {
    setError(null);
    api
      .powerSettings(agent.id)
      .then((s) => {
        setStored(s);
        setKind(s?.kind ?? "none");
        if (s) {
          setAddress(s.address);
          setUsername(s.username);
        }
      })
      .catch((e) => setError(e.message));
  };
  useEffect(load, [agent.id]);

  // The server keeps the password only for the address it was entered for.
  const keeps = !!stored && address.trim() === stored.address;
  const ready = kind === "none" ? !!stored : !!address.trim() && !!username.trim() && (keeps || !!password);

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      if (kind === "none") {
        await api.removePower(agent.id);
        toast(`Power control removed from ${agent.name}`);
      } else {
        await api.savePower(agent.id, { kind, address, username, password: password || undefined });
        toast(`Driftwatch can turn ${agent.name} on and off`);
      }
      onSaved();
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open
      persistent={!!password || (stored !== undefined && address !== (stored?.address ?? ""))}
      onClose={onClose}
      title={`Power control for ${agent.name}`}
      description="Turn this machine on and off from its page. Whether it is on is what its agent says."
    >
      {stored === undefined ? (
        <Loading error={error} onRetry={load} />
      ) : (
        <form onSubmit={submit} className="space-y-5">
          <Field label="Controlled by">
            <Select className="h-9 w-full" value={kind} onChange={(e) => setKind(e.target.value as Kind)}>
              <option value="none">Nothing</option>
              <option value="powerButton">Network power button (ESP8266)</option>
            </Select>
          </Field>
          {kind === "powerButton" && (
            <>
              <Field
                label="Host name or IP address"
                hint="Of the button, not the machine. Names in .local usually don't work from a container: use the IP address, and reserve it in your router."
              >
                <Input
                  value={address}
                  onChange={(e) => setAddress(e.target.value)}
                  placeholder="192.168.1.50"
                  autoComplete="off"
                  required
                />
              </Field>
              <Field label="User name">
                <Input value={username} onChange={(e) => setUsername(e.target.value)} autoComplete="off" required />
              </Field>
              <Field label="Password" hint={keeps ? "Leave empty to keep the current one." : undefined}>
                <Input
                  type="password"
                  value={password}
                  onChange={(e) => setPassword(e.target.value)}
                  autoComplete="new-password"
                  required={!keeps}
                />
              </Field>
            </>
          )}
          <ErrorNote error={error} />
          <ModalActions>
            <Button type="button" variant="ghost" onClick={onClose}>
              Cancel
            </Button>
            <Button type="submit" variant={kind === "none" ? "danger" : "primary"} loading={busy} disabled={!ready}>
              {kind === "none" ? "Remove" : "Check and save"}
            </Button>
          </ModalActions>
        </form>
      )}
    </Modal>
  );
}
