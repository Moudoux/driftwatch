import { Fingerprint, LogIn } from "lucide-react";
import { useState } from "react";
import { navigate } from "../lib/router";
import { ssoResult, startSso } from "../lib/sso";
import type { AuthStatus } from "../lib/types";
import { guessDeviceName, passkeysSupported, registerPasskey, signInWithPasskey } from "../lib/webauthn";
import { LogoMark } from "./Logo";
import { Button, Code, ErrorNote, Field, Input } from "./ui";

function Shell({
  title,
  subtitle,
  sso,
  children,
}: {
  title: string;
  subtitle: string;
  sso?: boolean;
  children: React.ReactNode;
}) {
  return (
    <div className="flex min-h-full items-center justify-center px-4 py-12">
      <div className="w-full max-w-[360px] animate-rise">
        <LogoMark className="mb-6 size-8" />
        <h1 className="text-xl font-semibold tracking-tight text-fg">{title}</h1>
        <p className="mt-1 text-[13px] text-fg-muted">{subtitle}</p>
        <div className="mt-6">{children}</div>
        <p className="mt-8 text-xs text-fg-faint">
          {sso
            ? "Sign in with a passkey or single sign-on. There are no passwords."
            : "Driftwatch uses passkeys only. There are no passwords."}
        </p>
      </div>
    </div>
  );
}

function Or() {
  return (
    <div className="flex items-center gap-3 text-xs text-fg-faint">
      <div className="h-px flex-1 bg-line" />
      or
      <div className="h-px flex-1 bg-line" />
    </div>
  );
}

/** Starts single sign-on; keeps the button busy while the browser leaves. */
function useSso() {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(ssoResult.error);
  const start = async (mode: "login" | "invite", invite?: string) => {
    setBusy(true);
    setError(null);
    try {
      await startSso(mode, invite);
    } catch (e) {
      setError((e as Error).message);
      setBusy(false);
    }
  };
  return { busy, error, setError, start };
}

function Unsupported() {
  return <ErrorNote error="This browser does not support passkeys, or the page is not served over HTTPS." />;
}

export function Login({ status, onSignedIn }: { status: AuthStatus; onSignedIn: () => void }) {
  const [busy, setBusy] = useState(false);
  const sso = useSso();
  const { error, setError } = sso;

  const signIn = async () => {
    setBusy(true);
    setError(null);
    try {
      await signInWithPasskey();
      onSignedIn();
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  };

  if (status.setupRequired) {
    return (
      <Shell title="Finish setting up" subtitle="No passkey is registered yet.">
        <div className="space-y-3 text-[13px] leading-relaxed text-fg-muted">
          <p>On the machine running the control server, create a one-time sign-up link:</p>
          <pre className="overflow-x-auto rounded-md border border-line bg-sunken px-3 py-2.5 font-mono text-xs text-fg">
            docker exec -it driftwatch driftwatch invite
          </pre>
          <p className="text-xs text-fg-faint">
            Replace <Code>driftwatch</Code> with your container name, then open the printed link in this browser.
          </p>
        </div>
      </Shell>
    );
  }

  return (
    <Shell title="Sign in to Driftwatch" subtitle="Live container logs from every machine." sso={!!status.oidc}>
      <div className="space-y-3">
        {status.oidc && (
          <Button
            variant="primary"
            size="lg"
            className="w-full"
            onClick={() => sso.start("login")}
            loading={sso.busy}
            icon={<LogIn className="size-4" />}
          >
            {status.oidc.label}
          </Button>
        )}
        {status.oidc && status.passkeyLogin && <Or />}
        {status.passkeyLogin && (
          <>
            {!passkeysSupported() && <Unsupported />}
            <Button
              variant={status.oidc ? "secondary" : "primary"}
              size="lg"
              className="w-full"
              onClick={signIn}
              loading={busy}
              icon={<Fingerprint className="size-4" />}
              disabled={!passkeysSupported()}
            >
              Sign in with passkey
            </Button>
          </>
        )}
        <ErrorNote error={error} />
      </div>
    </Shell>
  );
}

export function InviteRegister({
  token,
  status,
  onDone,
}: {
  token: string;
  status: AuthStatus;
  onDone: () => void;
}) {
  const [name, setName] = useState(guessDeviceName);
  const [busy, setBusy] = useState(false);
  const sso = useSso();
  const { error, setError } = sso;

  const register = async (e: React.FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await registerPasskey(name, token);
      navigate({ name: "overview" });
      onDone();
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Shell
      title={status.oidc ? "Set up sign-in" : "Register a passkey"}
      subtitle={
        status.oidc
          ? "This invite link works once. Link your single sign-on account, or create a passkey that stays on this device or in your password manager."
          : "This invite link works once. The passkey stays on this device or in your password manager."
      }
      sso={!!status.oidc}
    >
      {status.oidc && (
        <div className="mb-4 space-y-4">
          <Button
            variant="primary"
            size="lg"
            className="w-full"
            onClick={() => sso.start("invite", token)}
            loading={sso.busy}
            icon={<LogIn className="size-4" />}
          >
            {status.oidc.label}
          </Button>
          <Or />
        </div>
      )}
      <form onSubmit={register} className="space-y-4">
        {!passkeysSupported() && <Unsupported />}
        <Field label="Passkey name">
          <Input value={name} onChange={(e) => setName(e.target.value)} maxLength={64} autoFocus className="[&_input]:h-9" />
        </Field>
        <Button
          type="submit"
          variant={status.oidc ? "secondary" : "primary"}
          size="lg"
          className="w-full"
          loading={busy}
          icon={<Fingerprint className="size-4" />}
          disabled={!passkeysSupported()}
        >
          Create passkey
        </Button>
        <ErrorNote error={error} />
      </form>
    </Shell>
  );
}
