import { Bell, Bot, Container, Fingerprint, Info, LogIn, Server } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { api } from "../../lib/api";
import { type AdminTab, href } from "../../lib/router";
import type { SystemInfo } from "../../lib/types";
import { Card, CodeBlock, CopyButton, cx, Loading, Section } from "../ui";
import { Agents } from "./Agents";
import { HostLogins } from "./HostLogins";
import { JobKeys } from "./JobKeys";
import { Mcp } from "./Mcp";
import { Notifications } from "./Notifications";
import { Passkeys } from "./Passkeys";
import { SingleSignOn } from "./SingleSignOn";

const TABS: { id: AdminTab; label: string; icon: typeof Server; description: string }[] = [
  {
    id: "agents",
    label: "Agents",
    icon: Server,
    description: "The machines Driftwatch collects logs from. Each one runs a small agent next to Docker.",
  },
  {
    id: "notifications",
    label: "Notifications",
    icon: Bell,
    description: "Choose what you want to hear about, and where from.",
  },
  {
    id: "logins",
    label: "Server logins",
    icon: LogIn,
    description: "Who logged in to your machines over SSH or on the console, and which of those logins you trust.",
  },
  {
    id: "mcp",
    label: "MCP access",
    icon: Bot,
    description: "Let an AI assistant such as Claude read logs and container state to help you debug. It can't change anything.",
  },
  {
    id: "jobs",
    label: "Job keys",
    icon: Container,
    description: "Let a program, or you with dw, run a container on another machine. It works on the files of whoever submits it.",
  },
  {
    id: "passkeys",
    label: "Sign-in",
    icon: Fingerprint,
    description: "Who can sign in to Driftwatch, and how. There are no passwords.",
  },
  { id: "system", label: "System", icon: Info, description: "Details about this control server." },
];

export function Admin({ tab, onChanged }: { tab: AdminTab; onChanged: () => void }) {
  const current = TABS.find((t) => t.id === tab)!;
  const nav = useRef<HTMLElement>(null);
  // On a narrow screen the tabs scroll sideways: keep the current one in view.
  useEffect(() => {
    const el = nav.current;
    const link = el?.querySelector<HTMLElement>("[aria-current]");
    if (el && link) el.scrollLeft = link.offsetLeft - (el.clientWidth - link.offsetWidth) / 2;
  }, [tab]);
  return (
    <div className="flex h-full flex-col lg:flex-row">
      <nav
        ref={nav}
        aria-label="Settings"
        className="relative flex shrink-0 gap-1 overflow-x-auto [scrollbar-width:none] border-b border-line px-3 py-2 lg:w-52 lg:flex-col lg:overflow-y-auto lg:border-b-0 lg:border-r lg:px-3 lg:py-7"
      >
        <div className="hidden px-2.5 pb-3 text-base font-semibold tracking-tight text-fg lg:block">Settings</div>
        {TABS.map((t) => (
          <a
            key={t.id}
            href={href({ name: "admin", tab: t.id })}
            aria-current={tab === t.id ? "page" : undefined}
            className={cx(
              "flex h-9 shrink-0 items-center gap-2.5 whitespace-nowrap rounded-lg px-2.5 text-[13px] font-medium transition-colors duration-75",
              tab === t.id ? "bg-active text-fg" : "text-fg-muted hover:bg-hover hover:text-fg",
            )}
          >
            <t.icon className={cx("size-4 shrink-0", tab === t.id ? "text-fg" : "text-fg-faint")} />
            {t.label}
          </a>
        ))}
      </nav>
      {/* Keyed, so each tab starts at its top. */}
      <div key={tab} className="min-h-0 min-w-0 flex-1 overflow-y-auto">
        <div className="max-w-4xl px-5 pb-16 pt-6 sm:px-8 lg:px-10 lg:pt-7">
          <header className="mb-8">
            <h1 className="text-xl font-semibold tracking-tight text-fg">{current.label}</h1>
            <p className="mt-1 max-w-2xl text-[13px] leading-relaxed text-fg-muted">{current.description}</p>
          </header>
          {tab === "agents" && <Agents onChanged={onChanged} />}
          {tab === "notifications" && <Notifications />}
          {tab === "logins" && <HostLogins />}
          {tab === "mcp" && <Mcp />}
          {tab === "jobs" && <JobKeys />}
          {tab === "passkeys" && (
            <div className="space-y-12">
              <Passkeys />
              <SingleSignOn />
            </div>
          )}
          {tab === "system" && <System />}
        </div>
      </div>
    </div>
  );
}

function Row({ label, hint, copy, children }: { label: string; hint?: string; copy?: string; children: React.ReactNode }) {
  return (
    <div className="flex items-center gap-4 px-5 py-3.5">
      <div className="grid min-w-0 flex-1 gap-1 text-[13px] sm:grid-cols-[13rem_1fr] sm:gap-6">
        <dt>
          <span className="font-medium text-fg">{label}</span>
          {hint && <span className="mt-0.5 block text-xs leading-relaxed text-fg-muted">{hint}</span>}
        </dt>
        <dd className="min-w-0 break-all text-fg-muted">{children}</dd>
      </div>
      {copy && (
        <div className="-my-1.5 -mr-3">
          <CopyButton text={copy} />
        </div>
      )}
    </div>
  );
}

function System() {
  const [info, setInfo] = useState<SystemInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(() => {
    setError(null);
    api
      .system()
      .then(setInfo)
      .catch((e) => setError(e.message));
  }, []);
  useEffect(load, [load]);
  if (!info) return <Loading error={error} onRetry={load} />;
  const fingerprint = info.caFingerprint.match(/.{1,2}/g)?.join(":") ?? "";
  return (
    <div className="space-y-12">
      <Section title="Control server">
        <Card>
          <dl className="divide-y divide-line">
            <Row label="Version">{info.version}</Row>
            <Row label="Public URL" copy={info.publicUrl}>
              {info.publicUrl}
            </Row>
            <Row label="Passkey domain" hint="Passkeys only work on this domain.">
              {info.rpId}
            </Row>
            <Row label="Local containers" hint="Logs from the machine the control server runs on.">
              {info.localCollection ? "Collected" : "Not collected"}
            </Row>
            <Row label="Agent image" copy={info.image}>
              <span className="font-mono text-xs">{info.image}</span>
            </Row>
            <Row label="CA fingerprint" hint="SHA-256 of the authority that signs agent certificates." copy={fingerprint}>
              <span className="font-mono text-xs leading-relaxed">{fingerprint}</span>
            </Row>
          </dl>
        </Card>
      </Section>
      <Section
        title="Compose file"
        description="How to run this control server, for reference or a reinstall. Tailscale Serve provides HTTPS for your tailnet name and passes requests on to Driftwatch."
      >
        <CodeBlock filename="compose.yaml" code={info.controlSnippet} maxHeight="28rem" />
      </Section>
    </div>
  );
}
