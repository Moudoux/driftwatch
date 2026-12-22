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
  const m = machines === null ? "All machines" : all ? names(machines) : "…";
  const c = containers === null ? "all containers" : containers.join(", ");
  return { machines: m, containers: c };
}

/** What keeps a scope from being saved, if anything: a choice needs at least one. */
export function scopeProblem(machines: string[] | null, containers: string[] | null): string | null {
  if (machines?.length === 0) return "Select at least one machine, or choose all machines.";
  if (containers?.length === 0) return "Enter at least one container name, or choose all containers.";
  if (containers?.some((p) => !validPattern(p)))
    return "Container names can only have letters, digits, _ . - and the wildcards * and ?";
  return null;
}

export function MachineScope({
  value,
  onChange,
  machines,
}: {
  value: string[] | null;
  onChange: (v: string[] | null) => void;
  machines: Machine[] | null;
}) {
  // What "Selected" had, so switching to "All" and back keeps it.
  const last = useRef<string[]>(value ?? []);
  if (value !== null) last.current = value;
  const known = machines ?? [];
  // Machines a rule still names after they were removed, so they can be unticked.
  const removed = (value ?? []).filter((id) => machines && !machines.some((m) => m.id === id));
  const toggle = (id: string, on: boolean) =>
    onChange(on ? [...(value ?? []), id] : (value ?? []).filter((x) => x !== id));
  return (
    <Field group label="Machines" hint={value === null ? "Includes machines you add later." : undefined}>
      <Segmented
        className="flex w-full"
        value={value === null ? "all" : "some"}
        onChange={(v) => onChange(v === "all" ? null : last.current)}
        items={[
          { value: "all", label: "All machines" },
          { value: "some", label: "Selected" },
        ]}
      />
      {value !== null && (
        <div className="max-h-52 space-y-2.5 overflow-y-auto rounded-lg border border-line px-3.5 py-3">
          {machines === null && <span className="text-[13px] text-fg-muted">Loading…</span>}
          {machines !== null && known.length === 0 && removed.length === 0 && (
            <span className="text-[13px] text-fg-muted">There are no machines yet.</span>
          )}
          {known.map((m) => (
            <Checkbox key={m.id} checked={value.includes(m.id)} onChange={(on) => toggle(m.id, on)} label={m.name} />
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

  let hint: React.ReactNode = "Includes containers you add later.";
  if (value !== null) {
    if (invalid.length > 0)
      hint = (
        <span className="text-bad">
          {invalid.join(", ")} can't be a container name. Use letters, digits, _ . - and the wildcards * and ?
        </span>
      );
    else if (patterns.length === 0) hint = "Separate names with commas. Use * for any text and ? for one character.";
    else if (matched && matched.length > 0)
      hint = `Matches ${matched.slice(0, 12).join(", ")}${matched.length > 12 ? ` and ${matched.length - 12} more` : ""}.`;
    else if (matched)
      hint = <span className="text-warn">No container matches right now. Use * for any text, as in web-*.</span>;
    else hint = undefined;
  }

  return (
    <Field group label="Containers" hint={hint}>
      <Segmented
        className="flex w-full"
        value={value === null ? "all" : "some"}
        onChange={(v) => onChange(v === "all" ? null : patterns)}
        items={[
          { value: "all", label: "All containers" },
          { value: "some", label: "By name" },
        ]}
      />
      {value !== null && (
        <Input
          value={text}
          aria-label="Container names"
          autoFocus={patterns.length === 0}
          spellCheck={false}
          placeholder="caddy, immich-*, *-db"
          className="[&_input]:font-mono"
          onChange={(e) => {
            setText(e.target.value);
            onChange(parsePatterns(e.target.value));
          }}
        />
      )}
    </Field>
  );
}
