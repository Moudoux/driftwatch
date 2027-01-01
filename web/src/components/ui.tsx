import { Check, ChevronDown, Copy, Ellipsis, Loader2, TriangleAlert, X } from "lucide-react";
import {
  type ButtonHTMLAttributes,
  type ComponentProps,
  createContext,
  type ReactNode,
  type SelectHTMLAttributes,
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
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
    primary: "bg-fg text-canvas enabled:hover:opacity-85",
    secondary: "border border-line-strong bg-raised text-fg enabled:hover:bg-hover",
    ghost: "text-fg-muted enabled:hover:bg-hover enabled:hover:text-fg",
    danger: "bg-bad text-white dark:text-canvas enabled:hover:opacity-85",
  };
  const sizes = {
    sm: "h-8 px-3 text-[13px] gap-1.5",
    md: "h-9 px-3.5 text-[13px] gap-2",
    lg: "h-11 px-4 text-sm gap-2",
  };
  return (
    <button
      {...rest}
      type={type}
      disabled={disabled || loading}
      className={cx(
        "inline-flex shrink-0 select-none items-center justify-center whitespace-nowrap rounded-lg font-medium transition-[background-color,opacity,color] duration-100",
        "disabled:opacity-50",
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
        "inline-flex size-8 shrink-0 items-center justify-center rounded-lg transition-colors duration-100",
        active ? "bg-active text-fg" : "text-fg-faint enabled:hover:bg-hover enabled:hover:text-fg",
        "disabled:opacity-40",
        className,
      )}
    >
      {children}
    </button>
  );
}

const fieldBase =
  "rounded-lg border border-line-strong bg-raised text-fg placeholder:text-fg-faint transition-[border-color,box-shadow] duration-100 focus:border-accent focus:outline-none focus:ring-3 focus:ring-accent-soft";

/** The id a Field's label points at, for the Input or Select inside it. */
const FieldControl = createContext<string | undefined>(undefined);

export function Input({
  className,
  icon,
  trailing,
  onClear,
  id,
  ...rest
}: ComponentProps<"input"> & {
  icon?: ReactNode;
  trailing?: ReactNode;
  /** Shows a button that empties the field, while it has text. */
  onClear?: () => void;
}) {
  const fieldId = useContext(FieldControl);
  return (
    <div className={cx("relative", className)}>
      {icon && (
        <span className="pointer-events-none absolute inset-y-0 left-2.5 flex items-center text-fg-faint">{icon}</span>
      )}
      <input
        {...rest}
        id={id ?? fieldId}
        className={cx(fieldBase, "h-9 w-full text-[13px]", icon ? "pl-8.5" : "pl-3", trailing || onClear ? "pr-10" : "pr-3")}
      />
      {onClear && rest.value ? (
        <button
          type="button"
          onClick={onClear}
          title="Clear"
          aria-label="Clear"
          className="absolute inset-y-0 right-0 flex w-8 items-center justify-center rounded-lg text-fg-faint hover:text-fg"
        >
          <X className="size-3.5" />
        </button>
      ) : (
        trailing && (
          <span className="pointer-events-none absolute inset-y-0 right-2 flex items-center">{trailing}</span>
        )
      )}
    </div>
  );
}

export function Select({ className, children, id, ...rest }: SelectHTMLAttributes<HTMLSelectElement>) {
  const fieldId = useContext(FieldControl);
  return (
    <span className={cx("relative inline-flex", className)}>
      <select
        {...rest}
        id={id ?? fieldId}
        className={cx(fieldBase, "h-full min-h-8 w-full appearance-none pl-3 pr-8 text-[13px]")}
      >
        {children}
      </select>
      <ChevronDown className="pointer-events-none absolute right-2.5 top-1/2 size-3.5 -translate-y-1/2 text-fg-faint" />
    </span>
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
  const hintEl = hint && <div className="text-xs leading-relaxed text-fg-muted">{hint}</div>;
  const labelClass = "block text-[13px] font-medium text-fg";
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

/** `off`: away on purpose, turned off or starting. */
export function StatusDot({ online, off, className }: { online: boolean; off?: boolean; className?: string }) {
  return (
    <span
      aria-label={online ? "online" : off ? "turned off" : "offline"}
      className={cx(
        "inline-block size-2 shrink-0 rounded-full",
        online ? "bg-ok" : off ? "bg-fg-faint" : "bg-bad",
        className,
      )}
      role="img"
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
    neutral: "bg-active text-fg-muted",
    ok: "bg-ok/10 text-ok",
    bad: "bg-bad/10 text-bad",
    warn: "bg-warn/10 text-warn",
    accent: "bg-accent-soft text-accent",
  };
  return (
    <span
      className={cx(
        "inline-flex h-5 items-center shrink-0 gap-1.5 whitespace-nowrap rounded-md px-1.5 text-[11px] font-medium",
        tones[tone],
        className,
      )}
    >
      {children}
    </span>
  );
}

export function Card({ className, children }: { className?: string; children: ReactNode }) {
  return <div className={cx("rounded-xl border border-line bg-raised", className)}>{children}</div>;
}

export function CardTitle({ children }: { children: ReactNode }) {
  return <h2 className="text-[13px] font-semibold text-fg">{children}</h2>;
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
    <div className="border-b border-line px-5 pt-6 sm:px-8 sm:pt-7">
      <div className="flex flex-wrap items-end justify-between gap-4 pb-5">
        <div className="min-w-0">
          <h1 className="text-xl font-semibold tracking-tight text-fg">{title}</h1>
          {description && <p className="mt-1 text-[13px] leading-relaxed text-fg-muted">{description}</p>}
        </div>
        {actions}
      </div>
      {children}
    </div>
  );
}

/** A titled part of a page. */
export function Section({
  title,
  description,
  actions,
  children,
}: {
  title: ReactNode;
  description?: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section>
      <div className="mb-4 flex flex-wrap items-end justify-between gap-x-6 gap-y-3">
        <div className="min-w-64 max-w-2xl flex-1">
          <h2 className="text-[15px] font-semibold text-fg">{title}</h2>
          {description && <p className="mt-1 text-[13px] leading-relaxed text-fg-muted">{description}</p>}
        </div>
        {actions && <div className="flex shrink-0 flex-wrap gap-2">{actions}</div>}
      </div>
      <div className="space-y-4">{children}</div>
    </section>
  );
}

/** Small print under a card. */
export function Footnote({ children }: { children: ReactNode }) {
  return <p className="max-w-2xl px-1 text-xs leading-relaxed text-fg-faint">{children}</p>;
}

/** What a page shows until its data is there: a spinner, or why it isn't coming. */
export function Loading({ error, onRetry }: { error?: string | null; onRetry?: () => void }) {
  if (!error)
    return (
      <div className="flex justify-center py-16">
        <Spinner />
      </div>
    );
  return (
    <div className="space-y-3">
      <ErrorNote error={error} />
      {onRetry && (
        <Button size="sm" onClick={onRetry}>
          Try again
        </Button>
      )}
    </div>
  );
}

export function List({ children }: { children: ReactNode }) {
  return <ul className="divide-y divide-line">{children}</ul>;
}

/** One entry of a List in a Card: icon, title with badges, details, and actions at the end. */
export function ListItem({
  icon,
  title,
  badges,
  children,
  actions,
  muted,
  onOpen,
  href,
}: {
  icon?: ReactNode;
  title: ReactNode;
  badges?: ReactNode;
  /** Lines of detail under the title. */
  children?: ReactNode;
  actions?: ReactNode;
  /** Shown paler: switched off, expired. */
  muted?: boolean;
  /** Makes the text of the row a button. */
  onOpen?: () => void;
  /** Makes the text of the row a link. */
  href?: string;
}) {
  const content = "flex min-w-0 flex-1 gap-3.5 py-4 pl-5 pr-3";
  const text = (
    <>
      <span className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
        <span className="min-w-0 truncate text-[13px] font-medium text-fg">{title}</span>
        {badges}
      </span>
      {children && <span className="mt-1 block space-y-0.5 text-xs leading-relaxed text-fg-muted">{children}</span>}
    </>
  );
  return (
    <li className={cx("flex items-stretch transition-colors duration-100", (onOpen || href) && "hover:bg-hover")}>
      {href ? (
        <a href={href} className={cx(content, "-outline-offset-2", muted && "opacity-55")}>
          {icon && <span className="mt-0.5 shrink-0 text-fg-faint">{icon}</span>}
          <span className="min-w-0 flex-1">{text}</span>
        </a>
      ) : onOpen ? (
        <button
          type="button"
          onClick={onOpen}
          className={cx(content, "text-left -outline-offset-2", muted && "opacity-55")}
        >
          {icon && <span className="mt-0.5 shrink-0 text-fg-faint">{icon}</span>}
          <span className="min-w-0 flex-1">{text}</span>
        </button>
      ) : (
        <div className={cx(content, muted && "opacity-55")}>
          {icon && <span className="mt-0.5 shrink-0 text-fg-faint">{icon}</span>}
          <span className="min-w-0 flex-1">{text}</span>
        </div>
      )}
      {actions && <div className="flex shrink-0 items-center gap-2 pr-4">{actions}</div>}
    </li>
  );
}

/** A setting with its switch at the end of the row. */
export function SettingRow({
  title,
  description,
  checked,
  onChange,
  disabled,
}: {
  title: string;
  description?: ReactNode;
  checked: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
}) {
  return (
    <label className={cx("flex items-center gap-6 px-5 py-4", disabled && "opacity-55")}>
      <span className="min-w-0 flex-1">
        <span className="block text-[13px] font-medium text-fg">{title}</span>
        {description && <span className="mt-0.5 block text-xs leading-relaxed text-fg-muted">{description}</span>}
      </span>
      <Switch checked={checked} onChange={onChange} disabled={disabled} className="disabled:opacity-100" />
    </label>
  );
}

export interface MenuItem {
  label: string;
  icon?: ReactNode;
  onSelect: () => void;
  danger?: boolean;
  disabled?: boolean;
  /** Under the label, such as why it is disabled. */
  hint?: string;
}

/** A "more actions" button with a menu. */
export function Menu({ items, label = "More actions" }: { items: MenuItem[]; label?: string }) {
  const [at, setAt] = useState<{ right: number; top?: number; bottom?: number } | null>(null);
  const button = useRef<HTMLButtonElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const open = at !== null;
  const options = () => [...(list.current?.querySelectorAll<HTMLButtonElement>("button:not(:disabled)") ?? [])];

  const show = () => {
    const r = button.current!.getBoundingClientRect();
    const right = Math.max(8, document.documentElement.clientWidth - r.right);
    // Upwards where there is no room below.
    const below = window.innerHeight - r.bottom > items.length * 44 + 24;
    setAt(below ? { right, top: r.bottom + 4 } : { right, bottom: window.innerHeight - r.top + 4 });
  };
  const close = (refocus: boolean) => {
    setAt(null);
    if (refocus) button.current?.focus();
  };

  useLayoutEffect(() => {
    if (open) options()[0]?.focus({ preventScroll: true });
  }, [open]);
  useEffect(() => {
    if (!open) return;
    const outside = (e: PointerEvent) => {
      const t = e.target as Node;
      if (!list.current?.contains(t) && !button.current?.contains(t)) setAt(null);
    };
    const gone = () => setAt(null);
    document.addEventListener("pointerdown", outside);
    window.addEventListener("scroll", gone, true);
    window.addEventListener("resize", gone);
    return () => {
      document.removeEventListener("pointerdown", outside);
      window.removeEventListener("scroll", gone, true);
      window.removeEventListener("resize", gone);
    };
  }, [open]);

  return (
    <>
      <button
        ref={button}
        type="button"
        title={label}
        aria-label={label}
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={() => (open ? close(false) : show())}
        className={cx(
          "inline-flex size-8 shrink-0 items-center justify-center rounded-lg transition-colors duration-100",
          open ? "bg-active text-fg" : "text-fg-faint hover:bg-active hover:text-fg",
        )}
      >
        <Ellipsis className="size-4" />
      </button>
      {at &&
        createPortal(
          <div
            ref={list}
            role="menu"
            aria-label={label}
            style={at}
            className="fixed z-50 min-w-48 max-w-72 animate-fade-in rounded-xl border border-line-strong bg-raised p-1 shadow-lg"
            onKeyDown={(e) => {
              if (e.key === "Escape" || e.key === "Tab") {
                e.preventDefault();
                close(true);
                return;
              }
              const step = e.key === "ArrowDown" ? 1 : e.key === "ArrowUp" ? -1 : 0;
              if (!step) return;
              e.preventDefault();
              const all = options();
              const i = all.indexOf(document.activeElement as HTMLButtonElement);
              all[(i + step + all.length) % all.length]?.focus();
            }}
          >
            {items.map((it) => (
              <button
                key={it.label}
                type="button"
                role="menuitem"
                disabled={it.disabled}
                onClick={() => {
                  close(true);
                  it.onSelect();
                }}
                className={cx(
                  "flex w-full items-start gap-2.5 rounded-lg px-2.5 py-2 text-left text-[13px] outline-none disabled:opacity-50",
                  it.danger
                    ? "text-bad enabled:hover:bg-bad-soft focus-visible:bg-bad-soft"
                    : "text-fg enabled:hover:bg-hover focus-visible:bg-hover",
                )}
              >
                {it.icon && <span className="mt-0.5 shrink-0 opacity-70">{it.icon}</span>}
                <span className="min-w-0">
                  {it.label}
                  {it.hint && <span className="mt-0.5 block text-xs text-fg-faint">{it.hint}</span>}
                </span>
              </button>
            ))}
          </div>,
          document.body,
        )}
    </>
  );
}

// ---- toasts: short confirmations in the corner ----

interface Toast {
  id: number;
  text: string;
  bad: boolean;
}
let toasts: Toast[] = [];
let nextToast = 0;
const toastListeners = new Set<() => void>();
const setToasts = (next: Toast[]) => {
  toasts = next;
  toastListeners.forEach((fn) => fn());
};

/** Says that something worked (or, with `bad`, that it didn't), for a few seconds. */
export function toast(text: string, bad = false) {
  const id = nextToast++;
  setToasts([...toasts.slice(-2), { id, text, bad }]);
  setTimeout(() => setToasts(toasts.filter((t) => t.id !== id)), bad ? 7000 : 3500);
}

export function Toaster() {
  const list = useSyncExternalStore(
    (fn) => {
      toastListeners.add(fn);
      return () => toastListeners.delete(fn);
    },
    () => toasts,
  );
  return (
    <div
      role="status"
      className="pointer-events-none fixed inset-x-4 bottom-4 z-60 flex flex-col items-center gap-2 sm:left-auto sm:items-end"
    >
      {list.map((t) => (
        <div
          key={t.id}
          className="flex max-w-sm animate-rise items-start gap-2.5 rounded-xl border border-line-strong bg-raised px-4 py-3 text-[13px] text-fg shadow-lg"
        >
          {t.bad ? (
            <TriangleAlert className="mt-0.5 size-4 shrink-0 text-bad" />
          ) : (
            <Check className="mt-0.5 size-4 shrink-0 text-ok" />
          )}
          <span className="min-w-0 break-words">{t.text}</span>
        </div>
      ))}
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
      // Tab stays inside the dialog.
      if (e.key === "Tab" && dialog) {
        const all = [
          ...dialog.querySelectorAll<HTMLElement>("a[href], button, input, select, textarea, [tabindex='0']"),
        ].filter((x) => !x.matches(":disabled") && x.offsetParent !== null);
        const first = all[0];
        const last = all[all.length - 1];
        const at = document.activeElement;
        if (e.shiftKey ? at === first || at === dialog : at === last) {
          e.preventDefault();
          (e.shiftKey ? last : first)?.focus();
        }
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
      className="fixed inset-0 z-40"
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
      <div className="relative flex h-full items-end justify-center sm:items-center sm:p-6">
        <div
          ref={dialogRef}
          role="dialog"
          aria-modal="true"
          aria-labelledby={titleId}
          tabIndex={-1}
          className={cx(
            "relative flex max-h-[94dvh] w-full animate-rise flex-col overflow-hidden rounded-t-2xl border border-line-strong bg-raised shadow-lg outline-none sm:max-h-full sm:rounded-2xl",
            wide ? "max-w-2xl" : "max-w-md",
          )}
        >
          <div className="flex shrink-0 items-start justify-between gap-4 px-6 pb-4 pt-5">
            <div className="min-w-0">
              <h2 id={titleId} className="break-words text-base font-semibold text-fg">
                {title}
              </h2>
              {description && <p className="mt-1 text-[13px] leading-relaxed text-fg-muted">{description}</p>}
            </div>
            <IconButton label="Close" onClick={onClose} className="-mr-2 -mt-1">
              <X className="size-4" />
            </IconButton>
          </div>
          {/* The body scrolls; ModalActions stays in view at its bottom. */}
          <div className="min-h-0 overflow-y-auto px-6 pb-6 pt-1 has-data-[actions]:pb-0">{children}</div>
        </div>
      </div>
    </div>,
    document.body,
  );
}

export function ModalActions({ children }: { children: ReactNode }) {
  return (
    <div data-actions className="sticky bottom-0 z-10 -mx-6 mt-6 flex first:mt-1 items-center justify-end gap-2 border-t border-line bg-panel px-6 py-3.5">
      {children}
    </div>
  );
}

/** Asks before something that can't be undone. Stays open, with the reason, if it fails. */
export function ConfirmDialog({
  title,
  description,
  action,
  keep = "Cancel",
  danger = true,
  onConfirm,
  onClose,
}: {
  title: string;
  description: ReactNode;
  /** What the button says. */
  action: string;
  /** What the other button says. */
  keep?: string;
  danger?: boolean;
  onConfirm: () => Promise<unknown>;
  onClose: () => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  return (
    <Modal open onClose={onClose} title={title} description={description}>
      <ErrorNote error={error} />
      <ModalActions>
        <Button variant="ghost" onClick={onClose}>
          {keep}
        </Button>
        <Button
          variant={danger ? "danger" : "primary"}
          loading={busy}
          onClick={async () => {
            setBusy(true);
            setError(null);
            try {
              await onConfirm();
              onClose();
            } catch (e) {
              setError((e as Error).message);
              setBusy(false);
            }
          }}
        >
          {action}
        </Button>
      </ModalActions>
    </Modal>
  );
}

export function useCopy(): [boolean, (text: string) => void] {
  const [copied, setCopied] = useState(false);
  const copy = (text: string) => {
    // There is no clipboard outside https and localhost.
    const done = navigator.clipboard?.writeText(text) ?? Promise.reject();
    done.then(
      () => {
        setCopied(true);
        setTimeout(() => setCopied(false), 1500);
      },
      () => toast("The browser didn't allow copying. Select the text and copy it yourself.", true),
    );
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
    <div className="overflow-hidden rounded-lg border border-line bg-sunken">
      <div className="flex h-10 items-center justify-between border-b border-line pl-3.5 pr-1">
        <span className="text-xs font-medium text-fg-muted">{filename}</span>
        <CopyButton text={code} />
      </div>
      <pre className="overflow-auto px-3.5 py-3 font-mono text-xs leading-relaxed text-fg" style={{ maxHeight }}>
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
    <div className={cx("inline-flex h-9 shrink-0 rounded-lg bg-active p-0.5", className)}>
      {items.map((it) => (
        <button
          key={it.value}
          type="button"
          onClick={() => onChange(it.value)}
          aria-pressed={value === it.value}
          className={cx(
            "flex-1 whitespace-nowrap rounded-md px-3 text-[13px] font-medium transition-colors duration-100",
            value === it.value ? "bg-raised text-fg shadow-sm dark:bg-line-strong" : "text-fg-muted hover:text-fg",
          )}
        >
          {it.label}
        </button>
      ))}
    </div>
  );
}

/** A boxed message: a warning, or something to know. */
export function Note({ tone = "neutral", children }: { tone?: "neutral" | "warn" | "bad"; children: ReactNode }) {
  const tones = {
    neutral: "border-line bg-panel text-fg-muted",
    warn: "border-warn/30 bg-warn/5 text-fg",
    bad: "border-bad/25 bg-bad-soft text-bad",
  };
  return (
    <div
      role={tone === "bad" ? "alert" : undefined}
      className={cx("flex items-start gap-2.5 rounded-lg border px-3.5 py-3 text-[13px] leading-relaxed", tones[tone])}
    >
      {tone !== "neutral" && (
        <TriangleAlert className={cx("mt-[3px] size-3.5 shrink-0", tone === "warn" ? "text-warn" : "text-bad")} />
      )}
      <div className="min-w-0 flex-1 break-words">{children}</div>
    </div>
  );
}

export function ErrorNote({ error }: { error: string | null | undefined }) {
  return error ? <Note tone="bad">{error}</Note> : null;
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
    <div className="flex flex-col items-center justify-center px-6 py-12 text-center">
      <div className="mb-3 flex size-10 items-center justify-center rounded-xl bg-active text-fg-muted">{icon}</div>
      <h3 className="text-sm font-medium text-fg">{title}</h3>
      {children && <div className="mt-1 max-w-sm text-[13px] leading-relaxed text-fg-muted">{children}</div>}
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
  return <code className="break-words rounded bg-active px-1 py-px font-mono text-[0.92em] text-fg">{children}</code>;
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
        "relative inline-flex h-5 w-9 shrink-0 rounded-full transition-colors duration-100",
        "disabled:opacity-50",
        checked ? "bg-accent" : "bg-fg-faint/50",
        className,
      )}
    >
      <span
        className={cx(
          "absolute top-0.5 size-4 rounded-full bg-white shadow-sm transition-transform duration-100",
          checked ? "translate-x-4.5" : "translate-x-0.5",
        )}
      />
    </button>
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
    <label className={cx("flex items-start gap-2.5", disabled && "opacity-50")}>
      <input
        type="checkbox"
        checked={checked}
        disabled={disabled}
        onChange={(e) => onChange(e.target.checked)}
        className="mt-[1.5px] size-4 shrink-0 accent-[var(--accent)]"
      />
      <span className="min-w-0">
        <span className="block text-[13px] text-fg">{label}</span>
        {hint && <span className="mt-0.5 block text-xs leading-relaxed text-fg-muted">{hint}</span>}
      </span>
    </label>
  );
}
