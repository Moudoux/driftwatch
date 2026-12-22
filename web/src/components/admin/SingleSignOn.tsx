import { Plus, Unlink, UserRound } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { api } from "../../lib/api";
import { formatDate, relativeTime } from "../../lib/format";
import { ssoResult, startSso } from "../../lib/sso";
import type { Identity, SsoInfo } from "../../lib/types";
import {
  Badge,
  Button,
  Card,
  Code,
  ConfirmDialog,
  CopyButton,
  EmptyState,
  ErrorNote,
  Footnote,
  List,
  ListItem,
  Loading,
  Menu,
  Section,
  toast,
} from "../ui";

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
  // Back from the provider after linking: say so once.
  useEffect(() => {
    if (!ssoResult.linked) return;
    ssoResult.linked = false;
    toast("Account linked. You can now sign in with it.");
  }, []);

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

  if (!info) return <Loading error={error} onRetry={load} />;
  if (!info.enabled && info.identities.length === 0) return null;

  return (
    <Section
      title="Single sign-on"
      description={
        !info.enabled
          ? "Single sign-on isn't set up on this server (DRIFTWATCH_OIDC_ISSUER), so these accounts can't be used."
          : info.autoRegister
            ? "Anyone your provider lets through can sign in, and is added here the first time."
            : "Only accounts linked here can sign in. Others at your provider are refused."
      }
      actions={
        info.enabled && (
          <Button icon={<Plus className="size-4" />} onClick={link} loading={linking}>
            Link account
          </Button>
        )
      }
    >
      <ErrorNote error={error} />
      <Card className="overflow-hidden">
        {info.identities.length === 0 ? (
          <EmptyState icon={<UserRound className="size-5" />} title="No accounts linked">
            {info.autoRegister
              ? "Accounts show up here after they sign in."
              : "Link your account to sign in with it from now on."}
          </EmptyState>
        ) : (
          <List>
            {info.identities.map((i) => (
              <ListItem
                key={i.id}
                icon={<UserRound className="size-4" />}
                title={i.name}
                badges={
                  <>
                    {i.current && <Badge tone="accent">This session</Badge>}
                    {!i.active && <Badge>Other provider</Badge>}
                  </>
                }
                actions={
                  <Menu
                    items={[
                      {
                        label: "Unlink",
                        icon: <Unlink className="size-3.5" />,
                        danger: true,
                        onSelect: () => setUnlinking(i),
                      },
                    ]}
                  />
                }
              >
                <span className="block break-all" title={i.subject}>
                  {i.issuer}
                </span>
                <span className="block text-fg-faint">
                  Linked {formatDate(i.createdAt)} ·{" "}
                  {i.lastUsedAt ? `last used ${relativeTime(i.lastUsedAt)}` : "never used"}
                </span>
              </ListItem>
            ))}
          </List>
        )}
      </Card>
      {info.enabled && (
        <Card>
          <dl className="divide-y divide-line text-[13px]">
            {info.redirectUrl && (
              <div className="flex items-center gap-4 py-3 pl-5 pr-2">
                <div className="min-w-0 flex-1">
                  <dt className="font-medium text-fg">Redirect URL</dt>
                  <dd className="mt-0.5 break-all text-xs text-fg-muted">{info.redirectUrl}</dd>
                </div>
                <CopyButton text={info.redirectUrl} />
              </div>
            )}
            {info.allowedGroups.length > 0 && (
              <div className="px-5 py-3">
                <dt className="font-medium text-fg">Allowed groups</dt>
                <dd className="mt-0.5 text-xs text-fg-muted">{info.allowedGroups.join(", ")}</dd>
              </div>
            )}
            <div className="px-5 py-3">
              <dt className="font-medium text-fg">Passkeys on the sign-in page</dt>
              <dd className="mt-0.5 text-xs leading-relaxed text-fg-muted">
                {info.passkeyLogin ? (
                  <>
                    Offered next to single sign-on. To hide them, set <Code>DRIFTWATCH_PASSKEY_LOGIN=false</Code>
                    {info.autoRegister ? "." : " once an account is linked."}
                  </>
                ) : (
                  "Hidden. An invite link still works as a way back in."
                )}
              </dd>
            </div>
          </dl>
        </Card>
      )}
      {info.enabled && info.autoRegister && info.identities.length > 0 && (
        <Footnote>
          An unlinked account is added again the next time it signs in. To keep someone out, remove their access at your
          provider.
        </Footnote>
      )}

      {unlinking && (
        <ConfirmDialog
          title={`Unlink “${unlinking.name}”?`}
          description={
            info.autoRegister
              ? "This account is signed out everywhere. It is linked again if it signs in."
              : "This account is signed out everywhere, and can't sign in until it's linked again."
          }
          action="Unlink"
          onClose={() => setUnlinking(null)}
          onConfirm={async () => {
            await api.unlinkIdentity(unlinking.id);
            toast("Account unlinked");
            load();
          }}
        />
      )}
    </Section>
  );
}
