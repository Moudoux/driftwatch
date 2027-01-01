import { CaseSensitive, ChevronRight, Plus, Regex, X } from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";
import type { Exclude, Machine, RuleKind, RuleSpec } from "../../lib/types";
import {
  Button,
  Checkbox,
  Code,
  cx,
  Field,
  IconButton,
  Input,
  Modal,
  ModalActions,
  Segmented,
  Select,
} from "../ui";
import {
  applyTemplate,
  ERROR_PATTERN,
  isErrorFilter,
  PRIORITIES,
  problem,
  span,
  type Template,
  TEMPLATE_GROUPS,
  templateOf,
  usesContainers,
} from "./rules";
import { ContainerScope, MachineScope } from "./Scope";

const WAITS = [0, 30, 60, 120, 300, 900, 3600];
const COOLDOWNS = [10, 60, 300, 600, 900, 3600, 21600, 86400];

/** An exception left empty is one the user didn't fill in. */
const withoutBlanks = (k: RuleKind): RuleKind =>
  k.type === "log" ? { ...k, filter: { ...k.filter, exclude: k.filter.exclude.filter((e) => e.text.trim()) } } : k;

type KindOf<T extends RuleKind["type"]> = Extract<RuleKind, { type: T }>;

/** A choice of durations, with the current one even if it isn't in the list. */
function Duration({
  list,
  value,
  zero,
  onChange,
}: {
  list: number[];
  value: number;
  /** What 0 is called. */
  zero?: string;
  onChange: (v: number) => void;
}) {
  const all = [...new Set([...list, value])].sort((a, b) => a - b);
  return (
    <Select className="h-9 w-full" value={value} onChange={(e) => onChange(Number(e.target.value))}>
      {all.map((s) => (
        <option key={s} value={s}>
          {s === 0 && zero ? zero : span(s)}
        </option>
      ))}
    </Select>
  );
}

function FormSection({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="space-y-4 border-t border-line pt-5">
      <h3 className="text-xs font-medium text-fg-faint">{title}</h3>
      {children}
    </section>
  );
}

/** Creates a rule (`initial` null: first pick what it is about) or edits one. */
export function RuleDialog({
  initial,
  machines,
  onClose,
  onSave,
}: {
  initial: RuleSpec | null;
  machines: Machine[] | null;
  onClose: () => void;
  onSave: (spec: RuleSpec) => Promise<void>;
}) {
  const [spec, setSpec] = useState<RuleSpec | null>(initial);
  const [picking, setPicking] = useState(!initial);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const isNew = !initial;
  // The form starts at its top, however far down the picked template was.
  const top = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!picking) top.current?.scrollIntoView({ block: "nearest" });
  }, [picking]);
  const title = isNew ? "New rule" : `Edit “${initial.name}”`;
  const dirty = !!spec && JSON.stringify(spec) !== JSON.stringify(initial);

  if (picking || !spec)
    return (
      <Modal
        open
        wide
        persistent={dirty}
        onClose={onClose}
        title={title}
        description="What do you want to be notified about?"
      >
        <Templates
          current={spec && templateOf(spec.kind).id}
          onPick={(t) => {
            setSpec(applyTemplate(t, spec));
            setPicking(false);
            setError(null);
          }}
        />
        {spec && (
          <ModalActions>
            <Button variant="ghost" onClick={() => setPicking(false)}>
              Back
            </Button>
          </ModalActions>
        )}
      </Modal>
    );

  const k = spec.kind;
  const template = templateOf(k);
  const set = (p: Partial<RuleSpec>) => {
    setSpec((s) => s && { ...s, ...p });
    setError(null);
  };
  const setKind = (kind: RuleKind) => set({ kind });

  return (
    <Modal open wide persistent={dirty} onClose={onClose} title={title}>
      <form
        className="space-y-6"
        noValidate
        onSubmit={async (e) => {
          e.preventDefault();
          const p = problem(spec);
          if (p) {
            setError(p);
            return;
          }
          setSaving(true);
          setError(null);
          try {
            await onSave({ ...spec, name: spec.name.trim(), kind: withoutBlanks(k) });
          } catch (err) {
            setError((err as Error).message);
            setSaving(false);
          }
        }}
      >
        <div ref={top} className="flex items-center gap-3.5 rounded-xl bg-active px-4 py-3">
          <template.icon className="size-4 shrink-0 text-fg-muted" />
          <div className="min-w-0 flex-1">
            <div className="text-[13px] font-medium text-fg">{template.title}</div>
            <div className="text-xs text-fg-muted">{template.hint}</div>
          </div>
          <Button size="sm" onClick={() => setPicking(true)}>
            Change
          </Button>
        </div>

        {k.type === "machineOffline" && (
          <div className="space-y-4">
            <Field label="Notify after it has been offline for" hint="A short wait avoids alerts for brief network drops.">
              <Duration
                list={WAITS}
                value={k.afterSecs}
                zero="No wait"
                onChange={(afterSecs) => setKind({ ...k, afterSecs })}
              />
            </Field>
            <Checkbox
              checked={k.recovery}
              onChange={(recovery) => setKind({ ...k, recovery })}
              label="Also notify when it's back online"
            />
          </div>
        )}
        {k.type === "container" && <ContainerConditions k={k} onChange={setKind} />}
        {k.type === "containerUpdated" && (
          <p className="text-[13px] leading-relaxed text-fg-muted">
            Sends a notification when a container is recreated with a different image, such as after a deploy. Restarts,
            and recreating it from the same image, don't count.
          </p>
        )}
        {/* Picking another template mounts this anew, with that template's way to match. */}
        {k.type === "log" && <LogConditions k={k} onChange={setKind} />}
        {k.type === "hostLogin" && (
          <p className="text-[13px] leading-relaxed text-fg-muted">
            Sends a notification for SSH logins you haven't approved. Logins with a password or on the console always
            count as unknown. You approve logins under Settings → Server logins.
          </p>
        )}
        {k.type === "hostWatch" && (
          <p className="text-[13px] leading-relaxed text-fg-muted">
            Sends a notification when a server's collector stands still for 2 minutes while the machine is online, when
            its data is missing or unreadable, or when its login history was reset or has a gap. Machines that never had
            a collector are ignored.
          </p>
        )}
        {k.type === "hostAttention" && (
          <Field group label="Notify when">
            <div className="space-y-3 pt-1">
              <Checkbox checked={k.restart} onChange={(restart) => setKind({ ...k, restart })} label="A restart is needed" />
              <Checkbox
                checked={k.updates}
                onChange={(updates) => setKind({ ...k, updates })}
                label="Updates are waiting"
                hint="Once for each new version."
              />
              <Checkbox
                checked={k.units}
                onChange={(units) => setKind({ ...k, units })}
                label="A service failed"
                hint="Once, until it has been running well for 10 minutes."
              />
              <Checkbox
                checked={k.lists}
                onChange={(lists) => setKind({ ...k, lists })}
                label="Package lists are more than 3 days old"
              />
            </div>
          </Field>
        )}

        <FormSection title="Where">
          <div className={cx("grid gap-x-6 gap-y-5", usesContainers(k.type) && "sm:grid-cols-2")}>
            <MachineScope value={spec.machines} onChange={(machines) => set({ machines })} machines={machines} />
            {usesContainers(k.type) && (
              <ContainerScope
                value={spec.containers}
                onChange={(containers) => set({ containers })}
                machines={machines}
                machineScope={spec.machines}
              />
            )}
          </div>
        </FormSection>

        <FormSection title="Notification">
          <div className="grid gap-x-6 gap-y-5 sm:grid-cols-[1fr_11rem]">
            <Field label="Rule name" hint={k.type === "log" ? "Notification titles start with this." : undefined}>
              <Input
                value={spec.name}
                maxLength={64}
                placeholder="Payment errors"
                onChange={(e) => set({ name: e.target.value })}
              />
            </Field>
            <Field label="Priority">
              <Select
                className="h-9 w-full"
                value={spec.priority}
                onChange={(e) => set({ priority: Number(e.target.value) })}
              >
                {PRIORITIES.map((p) => (
                  <option key={p.value} value={p.value}>
                    {p.value} – {p.label}
                  </option>
                ))}
              </Select>
            </Field>
          </div>
          {"cooldownSecs" in k && (
            <Field
              label="Send at most one every"
              hint={
                k.type === "log"
                  ? "More matches in the same container are counted meanwhile, and sent together."
                  : k.type === "hostLogin"
                    ? "More logins with the same user, key and address are counted meanwhile, and sent together."
                    : "More failures on the same machine are counted meanwhile, and sent together."
              }
            >
              <Duration
                list={COOLDOWNS}
                value={k.cooldownSecs}
                onChange={(cooldownSecs) => setKind({ ...k, cooldownSecs })}
              />
            </Field>
          )}
          {k.type === "log" && (
            <Checkbox
              checked={k.quietDuringUpgrades}
              onChange={(quietDuringUpgrades) => setKind({ ...k, quietDuringUpgrades })}
              label="Quiet during upgrades"
              hint="Leaves out matches logged while another container on the machine is being replaced, such as a proxy that can't reach it. Notifications come about 90 seconds later."
            />
          )}
          {k.type === "log" && (
            <Checkbox
              checked={k.includeLine}
              onChange={(includeLine) => setKind({ ...k, includeLine })}
              label="Include the log line"
              hint="Turn this off if the logs may contain secrets. Switchboard keeps notifications and passes them on."
            />
          )}
          {(k.type === "hostLogin" || k.type === "hostFailedLogins") && (
            <Checkbox
              checked={k.includeDetails}
              onChange={(includeDetails) => setKind({ ...k, includeDetails })}
              label={k.type === "hostLogin" ? "Include the address and key" : "Include user names and addresses"}
              hint="Switchboard keeps notifications and passes them on."
            />
          )}
        </FormSection>

        <ModalActions>
          {/* Beside the buttons, so it is seen wherever the form is scrolled to. */}
          <div className="min-w-0 flex-1">
            {error && (
              <p role="alert" className="break-words text-[13px] text-bad">
                {error}
              </p>
            )}
          </div>
          <Button variant="ghost" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" loading={saving}>
            {isNew ? "Create rule" : "Save changes"}
          </Button>
        </ModalActions>
      </form>
    </Modal>
  );
}

function Templates({ current, onPick }: { current: string | null; onPick: (t: Template) => void }) {
  return (
    <div className="space-y-6">
      {TEMPLATE_GROUPS.map((g) => (
        <section key={g.title}>
          <h3 className="mb-2 text-xs font-medium text-fg-faint">{g.title}</h3>
          <div className="grid gap-2 sm:grid-cols-2">
            {g.templates.map((t) => (
              <button
                key={t.id}
                type="button"
                aria-current={t.id === current || undefined}
                onClick={() => onPick(t)}
                className={cx(
                  "group flex items-center gap-3 rounded-xl border px-4 py-3 text-left transition-colors duration-100 hover:bg-hover",
                  t.id === current ? "border-accent" : "border-line-strong",
                )}
              >
                <t.icon className="size-4 shrink-0 text-fg-muted" />
                <span className="min-w-0 flex-1">
                  <span className="block text-[13px] font-medium text-fg">{t.title}</span>
                  <span className="mt-0.5 block text-xs text-fg-muted">{t.hint}</span>
                </span>
                <ChevronRight className="size-4 shrink-0 text-fg-faint" />
              </button>
            ))}
          </div>
        </section>
      ))}
    </div>
  );
}

function ContainerConditions({ k, onChange }: { k: KindOf<"container">; onChange: (k: RuleKind) => void }) {
  return (
    <Field group label="Notify when">
      <div className="space-y-3 pt-1">
        <Checkbox checked={k.stopped} onChange={(stopped) => onChange({ ...k, stopped })} label="It stops" />
        {k.stopped && (
          <div className="pl-6.5">
            <Checkbox
              checked={k.onlyFailures}
              onChange={(onlyFailures) => onChange({ ...k, onlyFailures })}
              label="Only if it failed"
              hint="Ignores clean stops, such as docker stop or a redeploy (exit codes 0 and 143). Being killed, for example when out of memory (137), counts as a failure."
            />
          </div>
        )}
        <Checkbox
          checked={k.restarting}
          onChange={(restarting) => onChange({ ...k, restarting })}
          label="It restarts"
          hint="Docker is restarting it, or it restarted since the last check. If the whole machine rebooted, you get one notification for all its containers."
        />
        <Checkbox
          checked={k.unhealthy}
          onChange={(unhealthy) => onChange({ ...k, unhealthy })}
          label="Its health check fails"
        />
        <Checkbox
          checked={k.recovery}
          onChange={(recovery) => onChange({ ...k, recovery })}
          label="It recovers"
          hint="After it has run well for a minute. Until then, the rule doesn't repeat itself for that container."
        />
      </div>
    </Field>
  );
}

type Match = "errors" | "text" | "regex";

function LogConditions({ k, onChange }: { k: KindOf<"log">; onChange: (k: RuleKind) => void }) {
  const f = k.filter;
  const [match, setMatch] = useState<Match>(isErrorFilter(f) ? "errors" : f.regex ? "regex" : "text");
  const set = (p: Partial<typeof f>) => onChange({ ...k, filter: { ...f, ...p } });
  const change = (m: Match) => {
    setMatch(m);
    if (m === "errors") set({ pattern: ERROR_PATTERN, regex: true, caseSensitive: true });
    // The error pattern is a start for a regular expression, but no text to look for.
    else if (m === "text") set({ regex: false, ...(isErrorFilter(f) && { pattern: "", caseSensitive: false }) });
    else set({ regex: true });
  };
  return (
    <div className="space-y-5">
      <Field group label="Look for">
        <Segmented
          className="flex w-full"
          value={match}
          onChange={change}
          items={[
            { value: "errors", label: "Errors" },
            { value: "text", label: "Text" },
            { value: "regex", label: "Regular expression" },
          ]}
        />
        {match === "errors" ? (
          <p className="text-xs leading-relaxed text-fg-muted">
            Lines with an error level, such as <Code>ERROR</Code>, <Code>FATAL</Code> or <Code>level=error</Code>, and
            crashes in Rust, Go, Python, Java and Node. To adjust the pattern, switch to Regular expression.
          </p>
        ) : (
          <div className="space-y-3">
            <Input
              className="[&_input]:font-mono"
              value={f.pattern}
              aria-label={match === "regex" ? "Regular expression" : "Text"}
              spellCheck={false}
              autoFocus={!f.pattern}
              placeholder={match === "regex" ? String.raw`\b(timeout|refused)\b` : "connection refused"}
              onChange={(e) => set({ pattern: e.target.value })}
            />
            <Checkbox
              checked={f.caseSensitive}
              onChange={(caseSensitive) => set({ caseSensitive })}
              label="Match upper and lower case exactly"
            />
            {match === "regex" && (
              <p className="text-xs text-fg-muted">Uses Rust regex syntax and matches anywhere in the line.</p>
            )}
          </div>
        )}
      </Field>
      <Exceptions value={f.exclude} onChange={(exclude) => set({ exclude })} />
      <Field group label="In output">
        <Segmented
          value={f.streams}
          onChange={(streams) => set({ streams })}
          items={[
            { value: "any", label: "All" },
            { value: "stdout", label: "stdout" },
            { value: "stderr", label: "stderr" },
          ]}
        />
      </Field>
    </div>
  );
}

/** As the server allows (`filter::MAX_EXCLUDES`). */
const MAX_EXCLUDES = 20;

/** The lines a log rule skips although they match: a list, each with its own switches. */
function Exceptions({ value, onChange }: { value: Exclude[]; onChange: (v: Exclude[]) => void }) {
  // The row just added, to focus it.
  const [added, setAdded] = useState<number | null>(null);
  const update = (i: number, p: Partial<Exclude>) => onChange(value.map((e, j) => (j === i ? { ...e, ...p } : e)));
  return (
    <Field group label="Ignore lines containing" hint={value.length === 0 ? "Optional. Skips lines you don't care about." : undefined}>
      {value.map((e, i) => (
        <div key={i} className="flex items-center gap-1">
          <Input
            className="mr-1 min-w-0 flex-1 [&_input]:font-mono"
            value={e.text}
            spellCheck={false}
            autoFocus={added === i}
            aria-label={`Exception ${i + 1}`}
            placeholder={e.regex ? String.raw`retry \d+/\d+` : "unexpected EOF"}
            onChange={(ev) => update(i, { text: ev.target.value })}
          />
          <IconButton
            label="Match upper and lower case exactly"
            active={e.caseSensitive}
            className={e.caseSensitive ? "!bg-accent-soft !text-accent" : undefined}
            onClick={() => update(i, { caseSensitive: !e.caseSensitive })}
          >
            <CaseSensitive className="size-4" />
          </IconButton>
          <IconButton
            label="Regular expression"
            active={e.regex}
            className={e.regex ? "!bg-accent-soft !text-accent" : undefined}
            onClick={() => update(i, { regex: !e.regex })}
          >
            <Regex className="size-4" />
          </IconButton>
          <IconButton label="Remove" onClick={() => onChange(value.filter((_, j) => j !== i))}>
            <X className="size-4" />
          </IconButton>
        </div>
      ))}
      <Button
        size="sm"
        icon={<Plus className="size-3.5" />}
        disabled={value.length >= MAX_EXCLUDES}
        onClick={() => {
          setAdded(value.length);
          onChange([...value, { text: "", regex: false, caseSensitive: false }]);
        }}
      >
        {value.length === 0 ? "Add exception" : "Add another"}
      </Button>
    </Field>
  );
}
