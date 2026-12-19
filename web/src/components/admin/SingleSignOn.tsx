import { LogIn, Trash2, UserRound } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { api } from "../../lib/api";
import { formatDate, relativeTime } from "../../lib/format";
import { ssoResult, startSso } from "../../lib/sso";
import type { Identity, SsoInfo } from "../../lib/types";
import { Badge, Button, Card, Code, ErrorNote, IconButton, Modal, ModalActions, SectionHeader, Spinner } from "../ui";

/** Linked OpenID Connect identities. Hidden unless single sign-on is configured or something is linked. */
export function SingleSignOn() {
  const [info, setInfo] = useState<SsoInfo | null>(null);
  const [error, setError] = useState<string | null>(ssoResult.error);
  const [linking, setLinking] = useState(false);
  const [unlinking, setUnlinking] = useState<Identity | null>(null);

  const load = useCallback(() => {
    api
      .sso()
      .then(setInfo)
      .catch((e) => setError(e.message));
  }, []);
  useEffect(load, [load]);

  const link = async () => {
    setLinking(true);
    setError(null);
    try {
      await startSso("link");
    } catch (e) {
      setError((e as Error).message);
      setLinking(false);
    }
  };

  const unlink = async (i: Identity) => {
    try {
      await api.unlinkIdentity(i.id);
      load();
    } catch (e) {
      setError((e as Error).message);
    }
    setUnlinking(null);
  };

  if (!info)
    return error ? (
      <ErrorNote error={error} />
    ) : (
      <div className="flex justify-center py-12">
        <Spinner />
      </div>
    );
  if (!info.enabled && info.identities.length === 0) return null;

  return (
    <div className="space-y-4">
      <SectionHeader
        title="Single sign-on"
        description={
          !info.enabled
            ? "Single sign-on is not configured (DRIFTWATCH_OIDC_ISSUER), so these links are unused."
            : info.autoRegister
              ? "Anyone the provider lets through can sign in and is linked here on first sign-in. Who that is is set in the provider."
              : "OpenID Connect accounts linked here can sign in. Other accounts at the provider are refused."
        }
        actions={
          info.enabled && (
            <Button variant="primary" icon={<LogIn className="size-3.5" />} onClick={link} loading={linking}>
              Link single sign-on
            </Button>
          )
        }
      />
      {ssoResult.linked && !error && (
        <p className="text-[13px] text-fg-muted">Single sign-on linked. You can now use “{info.label}”.</p>
      )}
      <ErrorNote error={error} />

      {info.identities.length > 0 ? (
        <Card className="overflow-hidden">
          <ul className="divide-y divide-line">
            {info.identities.map((i) => (
              <li key={i.id} className="flex items-center gap-3 px-5 py-3.5">
                <UserRound className="size-4 shrink-0 text-fg-faint" />
                <div className="min-w-0 flex-1">
                  <div className="flex items-center gap-2">
                    <span className="truncate text-[13px] font-medium text-fg">{i.name}</span>
                    {i.current && <Badge tone="accent">This session</Badge>}
                    {!i.active && <Badge>Other provider</Badge>}
                  </div>
                  <div className="mt-0.5 truncate text-xs text-fg-faint" title={`${i.issuer} · ${i.subject}`}>
                    {i.issuer} · linked {formatDate(i.createdAt)} · last used {relativeTime(i.lastUsedAt)}
                  </div>
                </div>
                <IconButton label="Unlink" onClick={() => setUnlinking(i)} className="hover:!text-bad">
                  <Trash2 className="size-3.5" />
                </IconButton>
              </li>
            ))}
          </ul>
        </Card>
      ) : (
        <p className="text-[13px] text-fg-muted">No account is linked yet.</p>
      )}

      {info.enabled && info.allowedGroups.length > 0 && (
        <p className="text-xs leading-relaxed text-fg-faint">
          Only members of {info.allowedGroups.map((g, n) => (
            <span key={g}>
              {n > 0 && ", "}
              <Code>{g}</Code>
            </span>
          ))}{" "}
          can sign in.
        </p>
      )}
      {info.enabled && info.autoRegister && info.identities.length > 0 && (
        <p className="text-xs leading-relaxed text-fg-faint">
          Unlinking signs that account out, but it is linked again the next time it signs in. To keep someone out,
          remove their access in the provider.
        </p>
      )}
      {info.enabled && (
        <p className="text-xs leading-relaxed text-fg-faint">
          {info.passkeyLogin ? (
            <>
              To only offer single sign-on on the login page, set <Code>DRIFTWATCH_PASSKEY_LOGIN=false</Code>
              {info.autoRegister ? "." : " once an account is linked."}
            </>
          ) : (
            <>Passkey sign-in is turned off. An invite link still works as a way back in.</>
          )}{" "}
          Redirect URL to register with the provider: <Code>{info.redirectUrl}</Code>
        </p>
      )}

      {unlinking && (
        <Modal
          open
          onClose={() => setUnlinking(null)}
          title={`Unlink "${unlinking.name}"?`}
          description="Sessions started with this account end, and it can't sign in until it is linked again."
        >
          <ModalActions>
            <Button variant="ghost" onClick={() => setUnlinking(null)}>
              Cancel
            </Button>
            <Button variant="danger" icon={<Trash2 className="size-3.5" />} onClick={() => unlink(unlinking)}>
              Unlink
            </Button>
          </ModalActions>
        </Modal>
      )}
    </div>
  );
}
