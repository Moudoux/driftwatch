import { Check } from "lucide-react";
import { type ReactNode, useState } from "react";
import type { AgentRow, AgentSnippet } from "../../lib/types";
import { Button, Code, CodeBlock, Modal, ModalActions, Note, Segmented, Spinner } from "../ui";

/** The files that start an agent, step by step. Shown once: they hold its private key. */
export function SnippetDialog({
  onClose,
  agent,
  snippet,
  reissued,
  online,
}: {
  onClose: () => void;
  agent: AgentRow;
  snippet: AgentSnippet;
  reissued?: boolean;
  /** Whether the control server reaches the agent by now. */
  online: boolean;
}) {
  const [mode, setMode] = useState<"env" | "inline">("env");
  return (
    <Modal
      open
      wide
      persistent
      onClose={onClose}
      title={reissued ? `New certificate for ${agent.name}` : `Set up ${agent.name}`}
    >
      <div className="space-y-6">
        <Note tone="warn">
          Save these files before you close this. They contain the agent's private key, which isn't stored and won't be
          shown again. If you lose it, reissue the certificate.
        </Note>
        <ol className="space-y-6">
          <Step n={1} title="Create a Tailscale auth key">
            Create one in the{" "}
            <a
              className="text-accent hover:underline"
              href="https://login.tailscale.com/admin/settings/keys"
              target="_blank"
              rel="noreferrer"
            >
              Tailscale admin console
            </a>
            . You'll set it as <Code>TS_AUTHKEY</Code> in the next step. The machine joins your tailnet as{" "}
            <Code>{snippet.tailscaleHostname}</Code>.
          </Step>
          <Step
            n={2}
            title={reissued ? `Replace the files on ${agent.name}` : `Save the files in a new folder on ${agent.name}`}
          >
            <div className="space-y-3 pt-2">
              <Segmented
                value={mode}
                onChange={setMode}
                items={[
                  { value: "env", label: "Two files" },
                  { value: "inline", label: "One file" },
                ]}
              />
              {mode === "env" ? (
                <>
                  <CodeBlock filename="compose.yaml" code={snippet.compose} maxHeight="14rem" />
                  <CodeBlock filename=".env" code={snippet.env} maxHeight="10rem" />
                </>
              ) : (
                <CodeBlock filename="compose.yaml" code={snippet.composeInline} maxHeight="22rem" />
              )}
            </div>
          </Step>
          <Step n={3} title="Start it">
            <div className="pt-2">
              <CodeBlock filename="In that folder" code="docker compose up -d" />
            </div>
          </Step>
        </ol>
        <ModalActions>
          {/* After a reissue the last known state is still the old certificate's. */}
          {!reissued && (
            <span role="status" className="flex min-w-0 flex-1 items-center gap-2 text-[13px] text-fg-muted">
              {online ? <Check className="size-4 text-ok" /> : <Spinner className="size-3.5" />}
              {online ? `${agent.name} is connected` : `Waiting for ${agent.name} to connect…`}
            </span>
          )}
          <Button variant="primary" onClick={onClose}>
            Done
          </Button>
        </ModalActions>
      </div>
    </Modal>
  );
}

function Step({ n, title, children }: { n: number; title: string; children: ReactNode }) {
  return (
    <li className="flex gap-3.5">
      <span className="flex size-6 shrink-0 items-center justify-center rounded-full bg-active text-xs font-medium tabular-nums text-fg">
        {n}
      </span>
      <div className="min-w-0 flex-1 text-[13px] leading-relaxed text-fg-muted">
        <h3 className="pt-0.5 font-medium text-fg">{title}</h3>
        {children}
      </div>
    </li>
  );
}
