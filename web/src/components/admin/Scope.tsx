import { useEffect, useMemo, useState } from "react";
import { api } from "../../lib/api";
import type { Machine } from "../../lib/types";
import { Checkbox, Field, Input, Segmented } from "../ui";

/** The machines, for the scope pickers. */
export function useMachines(): Machine[] | null {
  const [machines, setMachines] = useState<Machine[] | null>(null);
  useEffect(() => {
    api
      .machines()
      .then(setMachines)
      .catch(() => setMachines([]));
  }, []);
  return machines;
}

/** Container name patterns: `*` any run, `?` one character, whole name. */
export function globMatch(pattern: string, name: string): boolean {
  const re = pattern.replace(/[.+^${}()|[\]\\-]/g, "\\$&").replace(/\*/g, ".*").replace(/\?/g, ".");
  return new RegExp(`^${re}$`).test(name);
}

export function parsePatterns(text: string): string[] {
  return [...new Set(text.split(/[\s,]+/).filter(Boolean))];
}

export function scopeSummary(machines: string[] | null, containers: string[] | null, all: Machine[] | null) {
  const names = (ids: string[]) => ids.map((id) => all?.find((m) => m.id === id)?.name ?? id).join(", ");
  const m = machines === null ? "every machine" : names(machines);
  const c = containers === null ? "every container" : containers.join(", ");
  return { machines: m, containers: c };
}

export function MachineScope({
  value,
  onChange,
  machines,
  label = "Machines",
}: {
  value: string[] | null;
  onChange: (v: string[] | null) => void;
  machines: Machine[] | null;
  label?: string;
}) {
  return (
    <Field label={label}>
      <div className="space-y-2">
        <Segmented
          value={value === null ? "all" : "some"}
          onChange={(v) => onChange(v === "all" ? null : (machines ?? []).slice(0, 1).map((m) => m.id))}
          items={[
            { value: "all", label: "All, and new ones" },
            { value: "some", label: "Only these" },
          ]}
        />
        {value !== null && (
          <div className="grid gap-1.5 rounded-md border border-line p-2.5 sm:grid-cols-2">
            {(machines ?? []).map((m) => (
              <Checkbox
                key={m.id}
                checked={value.includes(m.id)}
                onChange={(on) => onChange(on ? [...value, m.id] : value.filter((x) => x !== m.id))}
                label={m.name}
              />
            ))}
          </div>
        )}
      </div>
    </Field>
  );
}

export function ContainerScope({
  value,
  onChange,
  machines,
  machineScope,
}: {
  value: string[] | null;
  onChange: (v: string[] | null) => void;
  machines: Machine[] | null;
  machineScope: string[] | null;
}) {
  const [text, setText] = useState(value?.join(", ") ?? "");
  const patterns = parsePatterns(text);
  const matched = useMemo(() => {
    if (value === null || !machines) return null;
    const names = new Set<string>();
    for (const m of machines) {
      if (machineScope !== null && !machineScope.includes(m.id)) continue;
      for (const c of m.containers) if (patterns.some((p) => globMatch(p, c.name))) names.add(c.name);
    }
    return [...names].sort();
  }, [value, machines, machineScope, patterns.join(",")]);
  return (
    <Field
      label="Containers"
      hint={
        value !== null &&
        (matched && matched.length > 0
          ? `Matches now: ${matched.slice(0, 12).join(", ")}${matched.length > 12 ? `, and ${matched.length - 12} more` : ""}.`
          : "Matches no container right now. Names are matched whole: use * for any run of characters, ? for one.")
      }
    >
      <div className="space-y-2">
        <Segmented
          value={value === null ? "all" : "some"}
          onChange={(v) => {
            if (v === "all") onChange(null);
            else onChange(patterns.length ? patterns : []);
          }}
          items={[
            { value: "all", label: "All, and new ones" },
            { value: "some", label: "Names matching" },
          ]}
        />
        {value !== null && (
          <Input
            value={text}
            placeholder="cashpulse, ferrofluid*, *-db"
            onChange={(e) => {
              setText(e.target.value);
              onChange(parsePatterns(e.target.value));
            }}
          />
        )}
      </div>
    </Field>
  );
}
