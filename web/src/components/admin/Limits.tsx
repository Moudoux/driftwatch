import { useState } from "react";
import { bytes, span } from "../../lib/format";
import type { JobLimits } from "../../lib/types";
import { Field, Input, Select } from "../ui";

const MEMORY = { MB: 1, GB: 1024 };
const TIME = { minutes: 60, hours: 3600, days: 86400, seconds: 1 };

/** What is in the fields. An empty one is no limit. */
interface Draft {
  cpus: string;
  memory: string;
  memoryUnit: keyof typeof MEMORY;
  time: string;
  timeUnit: keyof typeof TIME;
}

function draft(l: JobLimits): Draft {
  // 1.5 GB stays what it was typed as.
  const gb = l.memoryMb === undefined || (l.memoryMb >= 1024 && l.memoryMb % 512 === 0);
  // The largest unit without a fraction.
  const unit = (["days", "hours", "minutes", "seconds"] as const).find((u) => (l.timeout ?? 3600) % TIME[u] === 0)!;
  return {
    cpus: l.cpus?.toString() ?? "",
    memory: l.memoryMb === undefined ? "" : String(l.memoryMb / (gb ? 1024 : 1)),
    memoryUnit: gb ? "GB" : "MB",
    time: l.timeout === undefined ? "" : String(l.timeout / TIME[unit]),
    timeUnit: unit,
  };
}

/** `undefined` if it is empty, NaN if it isn't a number above zero. */
function number(text: string): number | undefined {
  const t = text.trim().replace(",", ".");
  if (!t) return undefined;
  return /^\d*\.?\d+$/.test(t) && Number(t) > 0 ? Number(t) : NaN;
}

function parse(d: Draft): { limits: JobLimits; problem: string | null } {
  const [cpus, memory, time] = [number(d.cpus), number(d.memory), number(d.time)];
  const limits: JobLimits = {};
  if (cpus !== undefined) limits.cpus = cpus;
  if (memory !== undefined) limits.memoryMb = Math.round(memory * MEMORY[d.memoryUnit]);
  if (time !== undefined) limits.timeout = Math.round(time * TIME[d.timeUnit]);
  // The same bounds as on the server. NaN is below none of them, so it is asked the other way round.
  const problem =
    cpus !== undefined && !(cpus >= 0.01)
      ? "CPUs have to be a number of at least 0.01, or empty for no limit."
      : memory !== undefined && !(limits.memoryMb! >= 6)
        ? "Memory has to be a number, at least 6 MB, or empty for no limit."
        : time !== undefined && !(limits.timeout! >= 1)
          ? "The run time has to be a number, at least a second, or empty for no limit."
          : null;
  return { limits, problem };
}

const same = (a: JobLimits, b: JobLimits) => a.cpus === b.cpus && a.memoryMb === b.memoryMb && a.timeout === b.timeout;

/** The fields for limits, and what is in them. `reset` takes other limits as what was there before. */
export function useLimits(saved: JobLimits) {
  const [before, setBefore] = useState(saved);
  const [fields, setFields] = useState(() => draft(saved));
  const { limits, problem } = parse(fields);
  return {
    fields,
    setFields,
    limits,
    problem,
    changed: problem !== null || !same(limits, before),
    reset: (l: JobLimits) => {
      setBefore(l);
      setFields(draft(l));
    },
  };
}

export function LimitFields({ of, hint }: { of: ReturnType<typeof useLimits>; hint: React.ReactNode }) {
  const { fields: f, setFields } = of;
  const set = (change: Partial<Draft>) => setFields({ ...f, ...change });
  const row = (name: string, value: string, change: (text: string) => Partial<Draft>, unit?: React.ReactNode) => (
    <div className="flex items-center gap-2">
      <span className="w-18 shrink-0 text-[13px] text-fg-muted">{name}</span>
      <Input
        className="min-w-0 flex-1"
        aria-label={name}
        inputMode="decimal"
        autoComplete="off"
        placeholder="No limit"
        value={value}
        onChange={(e) => set(change(e.target.value))}
      />
      {unit}
    </div>
  );
  return (
    <Field group label="Limits for each job" hint={hint}>
      <div className="space-y-2">
        {row("CPUs", f.cpus, (cpus) => ({ cpus }))}
        {row(
          "Memory",
          f.memory,
          (memory) => ({ memory }),
          <Select
            className="h-9 w-28 shrink-0"
            aria-label="Unit of memory"
            value={f.memoryUnit}
            onChange={(e) => set({ memoryUnit: e.target.value as Draft["memoryUnit"] })}
          >
            <option>MB</option>
            <option>GB</option>
          </Select>,
        )}
        {row(
          "Run time",
          f.time,
          (time) => ({ time }),
          <Select
            className="h-9 w-28 shrink-0"
            aria-label="Unit of run time"
            value={f.timeUnit}
            onChange={(e) => set({ timeUnit: e.target.value as Draft["timeUnit"] })}
          >
            {/* Only if it was set like that, not in the web UI. */}
            {f.timeUnit === "seconds" && <option value="seconds">seconds</option>}
            <option value="minutes">minutes</option>
            <option value="hours">hours</option>
            <option value="days">days</option>
          </Select>,
        )}
      </div>
    </Field>
  );
}

/** "2 CPUs, 4.0 GB, 2h", or nothing without a limit. */
export function limitsText(l: JobLimits): string {
  return [
    l.cpus !== undefined && (l.cpus === 1 ? "1 CPU" : `${l.cpus} CPUs`),
    l.memoryMb !== undefined && bytes(l.memoryMb * 1024 * 1024),
    l.timeout !== undefined && span(l.timeout),
  ]
    .filter(Boolean)
    .join(", ");
}
