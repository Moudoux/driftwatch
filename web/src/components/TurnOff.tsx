import { useCallback, useState } from "react";
import { api } from "../lib/api";
import { usePoll } from "../lib/poll";
import type { TurnOffPlan } from "../lib/types";
import { Note } from "./ui";

function soon(at: number): string {
  const minutes = Math.ceil((at - Date.now() / 1000) / 60);
  return minutes < 1 ? "in a moment" : minutes === 1 ? "in a minute" : `in ${minutes} minutes`;
}

/**
 * Which machines are turned off after their jobs, and when, or why they stay on. `machine`: only this one. `all`: also if no job
 * turned it on, which isn't news anywhere but beside the switch. `hide`: it shuts down already, which the list of machines knows first.
 */
export function TurnOff({
  name,
  machine,
  all = false,
  hide = () => false,
}: {
  name: (id: string) => string;
  machine?: string;
  all?: boolean;
  hide?: (id: string) => boolean;
}) {
  const [plans, setPlans] = useState<TurnOffPlan[]>([]);
  const load = useCallback(async () => {
    try {
      setPlans(await api.turnOff());
    } catch {
      // Better nothing than an old time. The page says itself that Driftwatch doesn't answer.
      setPlans([]);
    }
  }, []);
  usePoll(load, 3000);
  const shown = plans.filter((p) => (all || p.ours) && (!machine || p.machine === machine) && !hide(p.machine));
  if (!shown.length) return null;
  return (
    <Note>
      {shown.map((p) => (
        <p key={p.machine}>
          {p.at !== null
            ? `${name(p.machine)} is turned off ${soon(p.at)}, since a job turned it on and no other one waits or runs.`
            : `${name(p.machine)} stays on: ${p.staysOn}.`}
        </p>
      ))}
    </Note>
  );
}
