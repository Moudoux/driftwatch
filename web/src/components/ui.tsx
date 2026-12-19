import { Check, Copy, Loader2, X } from "lucide-react";
import {
  type ButtonHTMLAttributes,
  type ComponentProps,
  createContext,
  type ReactNode,
  type SelectHTMLAttributes,
  useContext,
  useEffect,
  useId,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";

export function cx(...c: (string | false | null | undefined)[]) {
  return c.filter(Boolean).join(" ");
}

type Variant = "primary" | "secondary" | "ghost" | "danger";

export function Button({
  variant = "secondary",
  size = "md",
  loading,
  icon,
  className,
  children,
  disabled,
  type = "button",
  ...rest
}: ButtonHTMLAttributes<HTMLButtonElement> & {
  variant?: Variant;
  size?: "sm" | "md" | "lg";
  loading?: boolean;
  icon?: ReactNode;
}) {
  const variants: Record<Variant, string> = {
    primary: "bg-fg text-canvas hover:opacity-90",
    secondary: "border border-line-strong bg-raised text-fg hover:bg-hover",
    ghost: "text-fg-muted hover:bg-hover hover:text-fg",
    danger: "bg-bad text-white hover:opacity-90",
  };
  const sizes = {
    sm: "h-7 px-2.5 text-xs gap-1.5",
    md: "h-8 px-3 text-[13px] gap-1.5",
    lg: "h-10 px-4 text-sm gap-2",
  };
  return (
    <button
      {...rest}
      type={type}
      disabled={disabled || loading}
      className={cx(
        "inline-flex select-none items-center justify-center whitespace-nowrap rounded-md font-medium transition-[background-color,opacity,color] duration-100",
        "disabled:pointer-events-none disabled:opacity-50",
        variants[variant],
        sizes[size],
        className,
      )}
    >
      {loading ? <Loader2 className="size-3.5 animate-spin" /> : icon}
      {children}
    </button>
  );
}

export function IconButton({
  label,
  active,
  className,
  children,
  type = "button",
  ...rest
}: ButtonHTMLAttributes<HTMLButtonElement> & { label: string; active?: boolean }) {
  return (
    <button
      {...rest}
      type={type}
      title={label}
      aria-label={label}
      aria-pressed={active}
      className={cx(
        "inline-flex size-7 shrink-0 items-center justify-center rounded-md transition-colors duration-100",
        active ? "bg-active text-fg" : "text-fg-faint hover:bg-hover hover:text-fg",
        "disabled:pointer-events-none disabled:opacity-40",
        className,
      )}
    >
      {children}
    </button>
  );
}

const fieldBase =
  "rounded-md border border-line-strong bg-raised text-fg placeholder:text-fg-faint transition-colors duration-100 focus:border-accent focus:outline-none";

/** The id a Field's label points at, for the Input or Select inside it. */
const FieldControl = createContext<string | undefined>(undefined);

export function Input({
  className,
  icon,
  trailing,
  id,
  ...rest
}: ComponentProps<"input"> & { icon?: ReactNode; trailing?: ReactNode }) {
  const fieldId = useContext(FieldControl);
  return (
    <div className={cx("relative", className)}>
      {icon && (
        <span className="pointer-events-none absolute inset-y-0 left-2.5 flex items-center text-fg-faint">{icon}</span>
      )}
      <input
        {...rest}
        id={id ?? fieldId}
        className={cx(fieldBase, "h-8 w-full text-[13px]", icon ? "pl-8" : "pl-2.5", trailing ? "pr-10" : "pr-2.5")}
      />
      {trailing && (
        <span className="pointer-events-none absolute inset-y-0 right-2 flex items-center">{trailing}</span>
      )}
    </div>
  );
}

export function Select({ className, children, id, ...rest }: SelectHTMLAttributes<HTMLSelectElement>) {
  const fieldId = useContext(FieldControl);
  return (
    <select {...rest} id={id ?? fieldId} className={cx(fieldBase, "h-7 px-2 text-xs", className)}>
      {children}
    </select>
  );
}

/**
 * A labelled form control. The label points at the Input or Select inside.
 * With `group` (several controls: checkboxes, a Segmented, a mix) it labels
 * the group instead. A `<label>` must never wrap several controls: a click
 * anywhere in it would also click the first one.
 */
export function Field({
  label,
  hint,
  children,
  group,
  className,
}: {
  label: string;
  hint?: ReactNode;
  children: ReactNode;
  group?: boolean;
  className?: string;
}) {
  const id = useId();
  const hintEl = hint && <div className="text-xs leading-relaxed text-fg-faint">{hint}</div>;
  const labelClass = "block text-xs font-medium text-fg-muted";
  if (group)
    return (
      <div role="group" aria-labelledby={`${id}-label`} className={cx("space-y-1.5", className)}>
        <div id={`${id}-label`} className={labelClass}>
          {label}
        </div>
        <FieldControl.Provider value={undefined}>{children}</FieldControl.Provider>
        {hintEl}
      </div>
    );
  return (
    <div className={cx("space-y-1.5", className)}>
      <label htmlFor={id} className={labelClass}>
        {label}
      </label>
      <FieldControl.Provider value={id}>{children}</FieldControl.Provider>
      {hintEl}
    </div>
  );
}

export function Spinner({ className }: { className?: string }) {
  return <Loader2 className={cx("size-4 animate-spin text-fg-faint", className)} />;
}

export function StatusDot({ online, className }: { online: boolean; className?: string }) {
  return (
    <span
      aria-label={online ? "online" : "offline"}
      className={cx("inline-block size-1.5 shrink-0 rounded-full", online ? "bg-ok" : "bg-bad", className)}
    />
  );
}

export function Badge({
  children,
  tone = "neutral",
  className,
}: {
  children: ReactNode;
  tone?: "neutral" | "ok" | "bad" | "warn" | "accent";
  className?: string;
}) {
  const tones = {
    neutral: "text-fg-muted border-line-strong",
    ok: "text-ok border-ok/30",
    bad: "text-bad border-bad/30",
    warn: "text-warn border-warn/30",
    accent: "text-accent border-accent/30",
  };
  return (
    <span
      className={cx(
        "inline-flex h-5 items-center gap-1.5 whitespace-nowrap rounded border px-1.5 text-[11px] font-medium",
        tones[tone],
        className,
      )}
    >
      {children}
    </span>
  );
}

export function Card({ className, children }: { className?: string; children: ReactNode }) {
  return <div className={cx("rounded-lg border border-line bg-raised", className)}>{children}</div>;
}

export function PageHeader({
  title,
  description,
  actions,
  children,
}: {
  title: ReactNode;
  description?: ReactNode;
  actions?: ReactNode;
  children?: ReactNode;
}) {
  return (
    <div className="border-b border-line px-5 pt-6 sm:px-8 sm:pt-8">
      <div className="flex flex-wrap items-end justify-between gap-4 pb-5">
        <div className="min-w-0">
          <h1 className="text-xl font-semibold tracking-tight text-fg">{title}</h1>
          {description && <p className="mt-1 text-[13px] text-fg-muted">{description}</p>}
        </div>
        {actions}
      </div>
      {children}
    </div>
  );
}

export function SectionHeader({
  title,
  description,
  actions,
}: {
  title: ReactNode;
  description?: ReactNode;
  actions?: ReactNode;
}) {
  return (
    <div className="flex flex-wrap items-end justify-between gap-3">
      <div className="min-w-0">
        <h2 className="text-[15px] font-semibold text-fg">{title}</h2>
        {description && <p className="mt-0.5 max-w-2xl text-[13px] text-fg-muted">{description}</p>}
      </div>
      {actions && <div className="flex flex-wrap gap-2">{actions}</div>}
    </div>
  );
}

export function Modal({
  open,
  onClose,
  title,
  description,
  children,
  wide,
  persistent,
}: {
  open: boolean;
  onClose: () => void;
  title: ReactNode;
  description?: ReactNode;
  children: ReactNode;
  wide?: boolean;
  /** A form with edits to lose: a click beside it doesn't close it (Escape, × and Cancel still do). */
  persistent?: boolean;
}) {
  const closeRef = useRef(onClose);
  closeRef.current = onClose;
  const dialogRef = useRef<HTMLDivElement>(null);
  const pressedOutside = useRef(false);
  const titleId = useId();
  useEffect(() => {
    if (!open) return;
    const before = document.activeElement as HTMLElement | null;
    // Focus moves into the dialog, unless a field in it took it (autoFocus).
    const dialog = dialogRef.current;
    if (dialog && !dialog.contains(document.activeElement)) dialog.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !e.defaultPrevented) {
        e.preventDefault();
        closeRef.current();
      }
    };
    window.addEventListener("keydown", onKey);
    const overflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    return () => {
      window.removeEventListener("keydown", onKey);
      document.body.style.overflow = overflow;
      if (before?.isConnected) before.focus();
    };
  }, [open]);
  if (!open) return null;
  return createPortal(
    <div
      className="fixed inset-0 z-50 overflow-y-auto"
      // Only a click that starts and ends beside the dialog closes it: not a
      // text selection dragged out of a field.
      onMouseDown={(e) => {
        pressedOutside.current = !dialogRef.current?.contains(e.target as Node);
      }}
      onClick={(e) => {
        const outside = pressedOutside.current && !dialogRef.current?.contains(e.target as Node);
        pressedOutside.current = false;
        if (outside && !persistent) onClose();
      }}
    >
      <div className="fixed inset-0 animate-fade-in bg-overlay" />
      <div className="relative flex min-h-full items-start justify-center p-3 sm:p-8">
        <div
          ref={dialogRef}
          role="dialog"
          aria-modal="true"
          aria-labelledby={titleId}
          tabIndex={-1}
          className={cx(
            "relative mt-[4vh] w-full animate-rise rounded-lg border border-line-strong bg-raised shadow-lg outline-none sm:mt-[6vh]",
            wide ? "max-w-2xl" : "max-w-md",
          )}
        >
          <div className="flex items-start justify-between gap-4 px-6 pt-5">
            <div className="min-w-0">
              <h2 id={titleId} className="text-[15px] font-semibold text-fg">
                {title}
              </h2>
              {description && <p className="mt-1 text-[13px] leading-relaxed text-fg-muted">{description}</p>}
            </div>
            <IconButton label="Close" onClick={onClose} className="-mr-2 -mt-1">
              <X className="size-4" />
            </IconButton>
          </div>
          <div className="px-6 pb-6 pt-5">{children}</div>
        </div>
      </div>
    </div>,
    document.body,
  );
}

export function ModalActions({ children }: { children: ReactNode }) {
  return (
    <div className="-mx-6 -mb-6 mt-6 flex justify-end gap-2 rounded-b-lg border-t border-line bg-panel px-6 py-3.5 first:mt-0">
      {children}
    </div>
  );
}

export function useCopy(): [boolean, (text: string) => void] {
  const [copied, setCopied] = useState(false);
  const copy = (text: string) => {
    void navigator.clipboard.writeText(text).then(() => {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    });
  };
  return [copied, copy];
}

export function CopyButton({ text, label = "Copy" }: { text: string; label?: string }) {
  const [copied, copy] = useCopy();
  return (
    <Button
      size="sm"
      variant="ghost"
      onClick={() => copy(text)}
      icon={copied ? <Check className="size-3.5 text-ok" /> : <Copy className="size-3.5" />}
    >
      {copied ? "Copied" : label}
    </Button>
  );
}

export function CodeBlock({
  code,
  filename,
  maxHeight = "22rem",
}: {
  code: string;
  filename?: string;
  maxHeight?: string;
}) {
  return (
    <div className="overflow-hidden rounded-md border border-line bg-sunken">
      <div className="flex h-9 items-center justify-between border-b border-line pl-3 pr-1">
        <span className="font-mono text-xs text-fg-faint">{filename}</span>
        <CopyButton text={code} />
      </div>
      <pre className="overflow-auto px-3 py-2.5 font-mono text-xs leading-relaxed text-fg" style={{ maxHeight }}>
        {code}
      </pre>
    </div>
  );
}

export function Segmented<T extends string>({
  value,
  onChange,
  items,
  className,
}: {
  value: T;
  onChange: (v: T) => void;
  items: { value: T; label: ReactNode }[];
  className?: string;
}) {
  return (
    <div className={cx("inline-flex h-7 shrink-0 rounded-md border border-line-strong p-0.5", className)}>
      {items.map((it) => (
        <button
          key={it.value}
          type="button"
          onClick={() => onChange(it.value)}
          aria-pressed={value === it.value}
          className={cx(
            "whitespace-nowrap rounded-[4px] px-2.5 text-xs font-medium transition-colors duration-100",
            value === it.value ? "bg-active text-fg" : "text-fg-faint hover:text-fg",
          )}
        >
          {it.label}
        </button>
      ))}
    </div>
  );
}

export function ErrorNote({ error }: { error: string | null | undefined }) {
  if (!error) return null;
  return <div className="rounded-md border border-bad/25 bg-bad-soft px-3 py-2 text-[13px] text-bad">{error}</div>;
}

export function EmptyState({
  icon,
  title,
  children,
}: {
  icon: ReactNode;
  title: string;
  children?: ReactNode;
}) {
  return (
    <div className="flex flex-col items-center justify-center px-6 py-14 text-center">
      <div className="mb-3 text-fg-faint">{icon}</div>
      <h3 className="text-sm font-medium text-fg">{title}</h3>
      {children && <div className="mt-1 max-w-sm text-[13px] text-fg-muted">{children}</div>}
    </div>
  );
}

export function Kbd({ children }: { children: ReactNode }) {
  return (
    <kbd className="rounded border border-line-strong px-1 font-sans text-[10px] leading-4 text-fg-faint">
      {children}
    </kbd>
  );
}

export function Code({ children }: { children: ReactNode }) {
  return <code className="rounded bg-sunken px-1 py-px font-mono text-[0.92em] text-fg">{children}</code>;
}

/** A bare on/off switch; give it a `label` for screen readers when it stands alone. */
export function Switch({
  checked,
  onChange,
  disabled,
  label,
  className,
}: {
  checked: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
  label?: string;
  className?: string;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      title={label}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={cx(
        "relative inline-flex h-[18px] w-8 shrink-0 rounded-full border transition-colors duration-100",
        "disabled:cursor-default disabled:opacity-50",
        checked ? "border-accent bg-accent" : "border-line-strong bg-sunken",
        className,
      )}
    >
      <span
        className={cx(
          "absolute top-px size-3.5 rounded-full bg-white shadow-sm transition-transform duration-100",
          checked ? "translate-x-[15px]" : "translate-x-px",
        )}
      />
    </button>
  );
}

/** An on/off switch with its label. */
export function Toggle({
  checked,
  onChange,
  label,
  hint,
  disabled,
}: {
  checked: boolean;
  onChange: (v: boolean) => void;
  label: ReactNode;
  hint?: ReactNode;
  disabled?: boolean;
}) {
  return (
    <label className={cx("flex items-start gap-3", disabled ? "opacity-60" : "cursor-pointer")}>
      <Switch checked={checked} onChange={onChange} disabled={disabled} className="mt-px disabled:opacity-100" />
      <span className="min-w-0">
        <span className="block text-[13px] text-fg">{label}</span>
        {hint && <span className="mt-0.5 block text-xs leading-relaxed text-fg-faint">{hint}</span>}
      </span>
    </label>
  );
}

export function Checkbox({
  checked,
  onChange,
  label,
  hint,
  disabled,
}: {
  checked: boolean;
  onChange: (v: boolean) => void;
  label: ReactNode;
  hint?: ReactNode;
  disabled?: boolean;
}) {
  return (
    <label className={cx("flex items-start gap-2.5", disabled ? "opacity-50" : "cursor-pointer")}>
      <input
        type="checkbox"
        checked={checked}
        disabled={disabled}
        onChange={(e) => onChange(e.target.checked)}
        className="mt-0.5 size-3.5 shrink-0 accent-[var(--accent)]"
      />
      <span className="min-w-0">
        <span className="block text-[13px] text-fg">{label}</span>
        {hint && <span className="mt-0.5 block text-xs leading-relaxed text-fg-faint">{hint}</span>}
      </span>
    </label>
  );
}
