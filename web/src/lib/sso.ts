// Single sign-on (OpenID Connect). The server runs the whole flow; the UI only
// starts it and shows the result the callback sends back in the query string.

import { api } from "./api";

/** Starts a sign-in, link or invite flow and leaves for the provider. */
export async function startSso(mode: "login" | "link" | "invite", invite?: string): Promise<void> {
  const { url } = await api.ssoBegin(mode, invite);
  window.location.assign(url);
}

const MESSAGES: Record<string, string> = {
  not_linked:
    "This single sign-on account isn't linked to Driftwatch. Sign in with a passkey and link it under Settings → Sign-in, or open an invite link.",
  expired: "The single sign-on attempt expired or was started in another browser. Please try again.",
  state: "The provider's response didn't match this browser's sign-in attempt. Please try again.",
  provider: "The provider didn't complete the sign-in (it was cancelled or denied).",
  failed: "Single sign-on failed. The control server's log has the details.",
  invite: "This invite link was already used or has expired.",
  groups: "Your single sign-on account isn't in a group that is allowed to use Driftwatch.",
};

function take(): { linked: boolean; error: string | null } {
  const q = new URLSearchParams(window.location.search);
  const linked = q.get("sso") === "linked";
  const code = q.get("sso_error");
  if (linked || code) {
    // Drop the parameters so a reload doesn't show the message again.
    window.history.replaceState(null, "", window.location.pathname + window.location.hash);
  }
  return { linked, error: code ? (MESSAGES[code] ?? MESSAGES.failed) : null };
}

/** The result of the last redirect back from the provider, read once on load. */
export const ssoResult = take();
