import { Power, Zap } from "lucide-react";
import { useState } from "react";
import { api } from "../lib/api";
import { relativeTime } from "../lib/format";
import type { Machine, PowerAction, PowerState } from "../lib/types";
import { Button, ConfirmDialog, Menu, toast } from "./ui";

/** Away because Driftwatch turned it off or on, so nothing is wrong. */
export const expectedAway = (m: { online: boolean; power: PowerState | null }) => !m.online && !!m.power?.phase;

/** What a machine that is expected to be away is doing. */
export function powerText(p: PowerState | null): string | null {
  if (!p?.phase) return null;
  const ago = p.since ? ` ${relativeTime(p.since)}` : "";
  return {
    starting: `Starting, turned on${ago}`,
    stopping: `Shutting down, asked${ago}`,
    off: `Turned off${ago}`,
  }[p.phase];
}

/** The buttons in the header of a machine with power control. */
export function PowerActions({ m }: { m: Machine }) {
  const [asking, setAsking] = useState<PowerAction | null>(null);
  const [busy, setBusy] = useState(false);
  if (!m.power) return null;
  const phase = m.power.phase;

  const run = async (action: PowerAction) => {
    await api.power(m.id, action);
    toast(action === "on" ? `Turning on ${m.name}` : action === "off" ? `Shutting down ${m.name}` : `Cutting the power of ${m.name}`);
  };
  const turnOn = async () => {
    // Away for another reason: it may be on, so ask first.
    if (phase !== "off") return setAsking("on");
    setBusy(true);
    try {
      await run("on");
    } catch (e) {
      toast((e as Error).message, true);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex items-center gap-2">
      {phase === "starting" || phase === "stopping" ? (
        <Button loading>{phase === "starting" ? "Starting" : "Shutting down"}</Button>
      ) : m.online ? (
        <Button icon={<Power className="size-4" />} onClick={() => setAsking("off")}>
          Shut down
        </Button>
      ) : (
        <Button variant="primary" icon={<Power className="size-4" />} loading={busy} onClick={turnOn}>
          Turn on
        </Button>
      )}
      <Menu
        label="More power actions"
        items={[
          {
            label: "Force off",
            icon: <Zap className="size-3.5" />,
            danger: true,
            hint: "Cuts the power, for when it hangs",
            onSelect: () => setAsking("forceOff"),
          },
        ]}
      />
      {asking === "on" && (
        <ConfirmDialog
          title={`Turn on ${m.name}?`}
          description="Driftwatch can't reach it, but didn't turn it off. If it is running and only its network or agent is down, the power button shuts it down instead."
          action="Turn on"
          danger={false}
          onClose={() => setAsking(null)}
          onConfirm={() => run("on")}
        />
      )}
      {asking === "off" && (
        <ConfirmDialog
          title={`Shut down ${m.name}?`}
          description="Asks its operating system to shut down, as a short press of the power button does. Everything on it stops."
          action="Shut down"
          onClose={() => setAsking(null)}
          onConfirm={() => run("off")}
        />
      )}
      {asking === "forceOff" && (
        <ConfirmDialog
          title={`Cut the power of ${m.name}?`}
          description="Holds the power button until the machine is off, without shutting down. What isn't saved is lost, and file systems or databases can be damaged. If it is already off, this can turn it on."
          action="Cut the power"
          onClose={() => setAsking(null)}
          onConfirm={() => run("forceOff")}
        />
      )}
    </div>
  );
}
