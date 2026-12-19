import { useEffect, useMemo, useRef, useState } from "react";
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

/** As the server checks them (`filter::valid_glob`). */
export function validPattern(p: string): boolean {
  return /^[A-Za-z0-9_.*?-]+$/.test(p);
}

export function scopeSummary(machines: string[] | null, containers: string[] | null, all: Machine[] | null) {
  const names = (ids: string[]) => ids.map((id) => all?.find((m) => m.id === id)?.name ?? `${id} (removed)`).join(", ");
  const m = machines === null ? "Every machine" : names(machines);
  const c = containers === null ? "every container" : containers.join(", ");
  return { machines: m, containers: c };
}

/** Whether a scope can be saved: "only these" needs at least one. */
export function scopeOk(v: string[] | null): boolean {
  return v === null || v.length > 0;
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
  // What "Only these" had, so switching to "All" and back keeps it.
  const last = useRef<string[]>(value ?? []);
  if (value !== null) last.current = value;
  const known = machines ?? [];
  // Machines a rule still names after they were removed, so they can be unticked.
  const removed = (value ?? []).filter((id) => machines && !machines.some((m) => m.id === id));
  const toggle = (id: string, on: boolean) =>
    onChange(on ? [...(value ?? []), id] : (value ?? []).filter((x) => x !== id));
  return (
    <Field
      group
      label={label}
      hint={value !== null && value.length === 0 ? <span className="text-warn">Choose at least one.</span> : undefined}
    >
      <div className="space-y-2">
        <Segmented
          value={value === null ? "all" : "some"}
          onChange={(v) => onChange(v === "all" ? null : last.current)}
          items={[
            { value: "all", label: "All, and new ones" },
            { value: "some", label: "Only these" },
          ]}
        />
        {value !== null && (
          <div className="grid gap-x-4 gap-y-2 rounded-md border border-line bg-panel px-3 py-2.5 sm:grid-cols-2">
            {machines === null && <span className="text-[13px] text-fg-faint">Loading…</span>}
            {machines !== null && known.length === 0 && removed.length === 0 && (
              <span className="text-[13px] text-fg-faint">No machines yet.</span>
            )}
            {known.map((m) => (
              <Checkbox
                key={m.id}
                checked={value.includes(m.id)}
                onChange={(on) => toggle(m.id, on)}
                label={m.name}
              />
            ))}
            {removed.map((id) => (
              <Checkbox
                key={id}
                checked
                onChange={(on) => toggle(id, on)}
                label={
                  <>
                    {id} <span className="text-fg-faint">(removed)</span>
                  </>
                }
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
  const patterns = useMemo(() => parsePatterns(text), [text]);
  const invalid = patterns.filter((p) => !validPattern(p));
  const matched = useMemo(() => {
    if (!machines) return null;
    const names = new Set<string>();
    for (const m of machines) {
      if (machineScope !== null && !machineScope.includes(m.id)) continue;
      for (const c of m.containers) if (patterns.some((p) => globMatch(p, c.name))) names.add(c.name);
    }
    return [...names].sort();
  }, [machines, machineScope, patterns]);

  let hint: React.ReactNode;
  if (value !== null) {
    if (invalid.length > 0)
      hint = (
        <span className="text-bad">
          Not a name pattern: {invalid.join(", ")}. Use letters, digits, _ . - and the wildcards * ?
        </span>
      );
    else if (patterns.length === 0)
      hint = (
        <span className="text-warn">Give one or more names, separated by commas. * matches any run, ? one character.</span>
      );
    else if (matched && matched.length > 0)
      hint = `Matches now: ${matched.slice(0, 12).join(", ")}${matched.length > 12 ? `, and ${matched.length - 12} more` : ""}.`;
    else hint = "Matches no container right now. Names match whole: * for any run of characters, ? for one.";
  }

  return (
    <Field label="Containers" hint={hint}>
      <div className="space-y-2">
        <Segmented
          value={value === null ? "all" : "some"}
          onChange={(v) => onChange(v === "all" ? null : patterns)}
          items={[
            { value: "all", label: "All, and new ones" },
            { value: "some", label: "Names matching" },
          ]}
        />
        {value !== null && (
          <Input
            value={text}
            autoFocus={patterns.length === 0}
            spellCheck={false}
            placeholder="cashpulse, ferrofluid*, *-db"
            className="[&_input]:font-mono"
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
