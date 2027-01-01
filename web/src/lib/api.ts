import type {
  AgentRow,
  AgentSnippet,
  AuthStatus,
  HostLogins,
  HostView,
  JobInfo,
  JobKeys,
  JobLan,
  JobLimits,
  JobPage,
  JobPermissions,
  Machine,
  MachineJobs,
  MachineTestReport,
  MachineStatus,
  McpActivity,
  McpKey,
  McpKeys,
  McpPermissions,
  NewJobKey,
  NotificationSettings,
  Passkey,
  PowerAction,
  PowerSettings,
  PowerState,
  RegistryLogins,
  RuleSpec,
  SentNotification,
  SsoInfo,
  SystemInfo,
  UsageHistory,
  TurnOffPlan,
} from "./types";

export class ApiError extends Error {
  status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

type Listener = () => void;
const unauthorizedListeners = new Set<Listener>();

/** Called whenever the server says the session is gone. */
export function onUnauthorized(fn: Listener): () => void {
  unauthorizedListeners.add(fn);
  return () => unauthorizedListeners.delete(fn);
}

async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  const res = await fetch(`/api${path}`, {
    method,
    credentials: "same-origin",
    headers: body === undefined ? {} : { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  if (!res.ok) {
    let message = res.statusText;
    try {
      const data = await res.json();
      if (data?.error) message = data.error;
    } catch {
      /* not JSON */
    }
    if (res.status === 401 && !path.startsWith("/auth/")) {
      unauthorizedListeners.forEach((fn) => fn());
    }
    throw new ApiError(res.status, message);
  }
  return res.json() as Promise<T>;
}

const get = <T>(path: string) => request<T>("GET", path);
const post = <T>(path: string, body: unknown = {}) => request<T>("POST", path, body);
const patch = <T>(path: string, body: unknown) => request<T>("PATCH", path, body);
const put = <T>(path: string, body: unknown) => request<T>("PUT", path, body);
const del = <T>(path: string) => request<T>("DELETE", path);

export const api = {
  authStatus: () => get<AuthStatus>("/auth/status"),
  loginBegin: () => post<{ challengeId: string; options: any }>("/auth/login/begin"),
  loginFinish: (challengeId: string, credential: unknown) =>
    post<{ ok: true }>("/auth/login/finish", { challengeId, credential }),
  registerBegin: (invite?: string) =>
    post<{ challengeId: string; options: any }>("/auth/register/begin", { invite }),
  registerFinish: (challengeId: string, name: string, credential: unknown) =>
    post<{ ok: true }>("/auth/register/finish", { challengeId, name, credential }),
  logout: () => post<{ ok: true }>("/auth/logout"),
  ssoBegin: (mode: "login" | "link" | "invite", invite?: string) =>
    post<{ url: string }>("/auth/oidc/begin", { mode, invite }),
  sso: () => get<SsoInfo>("/identities"),
  unlinkIdentity: (id: number) => del<{ ok: true }>(`/identities/${id}`),

  machines: () => get<Machine[]>("/machines"),
  refreshMachines: () => post<Machine[]>("/machines/refresh"),
  usageHistory: (id: string, range: number) =>
    get<UsageHistory>(`/machines/${encodeURIComponent(id)}/history?range=${range}`),

  host: (id: string) => get<HostView>(`/machines/${encodeURIComponent(id)}/host`),
  forgetHost: (id: string) => del<{ ok: true }>(`/machines/${encodeURIComponent(id)}/host`),
  hostLogins: () => get<HostLogins>("/host-logins"),
  approveLogin: (loginId: number, source: string) =>
    post<{ ok: true }>("/host-logins/known", { loginId, source }),
  removeKnownLogin: (id: number) => del<{ ok: true }>(`/host-logins/known/${id}`),

  agents: () => get<{ agent: AgentRow; status: MachineStatus; power: PowerState | null; acceptsJobs: boolean }[]>("/agents"),
  createAgent: (a: { name: string; address?: string; port?: number }) =>
    post<{ agent: AgentRow; snippet: AgentSnippet }>("/agents", a),
  updateAgent: (id: string, a: { name?: string; address?: string; port?: number }) =>
    patch<AgentRow>(`/agents/${encodeURIComponent(id)}`, a),
  reissueAgent: (id: string) =>
    post<{ agent: AgentRow; snippet: AgentSnippet }>(`/agents/${encodeURIComponent(id)}/reissue`),
  deleteAgent: (id: string) => del<{ ok: true }>(`/agents/${encodeURIComponent(id)}`),

  powerSettings: (id: string) => get<PowerSettings | null>(`/machines/${encodeURIComponent(id)}/power`),
  /** Checked with the device first. Without a password the stored one is kept. */
  savePower: (id: string, s: PowerSettings & { password?: string }) =>
    put<PowerSettings>(`/machines/${encodeURIComponent(id)}/power`, s),
  removePower: (id: string) => del<{ ok: true }>(`/machines/${encodeURIComponent(id)}/power`),
  power: (id: string, action: PowerAction) =>
    post<{ ok: true }>(`/machines/${encodeURIComponent(id)}/power/action`, { action }),

  passkeys: () => get<Passkey[]>("/passkeys"),
  renamePasskey: (id: string, name: string) => patch<{ ok: true }>(`/passkeys/${id}`, { name }),
  deletePasskey: (id: string) => del<{ ok: true }>(`/passkeys/${id}`),
  createInvite: () => post<{ url: string; expiresAt: number }>("/invites"),

  system: () => get<SystemInfo>("/system"),

  notifications: () => get<NotificationSettings>("/notifications"),
  setSwitchboardToken: (token: string) => put<{ ok: true }>("/notifications/token", { token }),
  removeSwitchboardToken: () => del<{ ok: true }>("/notifications/token"),
  updateNotificationSettings: (s: { enabled?: boolean; link?: boolean }) =>
    patch<{ ok: true }>("/notifications/settings", s),
  createRule: (spec: RuleSpec) => post<{ id: number }>("/notifications/rules", spec),
  updateRule: (id: number, spec: RuleSpec) => put<{ ok: true }>(`/notifications/rules/${id}`, spec),
  deleteRule: (id: number) => del<{ ok: true }>(`/notifications/rules/${id}`),
  testNotification: () => post<{ ok: true }>("/notifications/test"),
  notificationHistory: () => get<SentNotification[]>("/notifications/history"),

  mcpKeys: () => get<McpKeys>("/mcp/keys"),
  createMcpKey: (k: { name: string; expiresAt: number; permissions: McpPermissions }) =>
    post<{ key: McpKey; token: string }>("/mcp/keys", k),
  updateMcpKey: (id: number, k: { name: string; permissions: McpPermissions }) =>
    patch<{ ok: true }>(`/mcp/keys/${id}`, k),
  revokeMcpKey: (id: number) => del<{ ok: true }>(`/mcp/keys/${id}`),
  mcpActivity: (id: number, before?: number) =>
    get<McpActivity>(`/mcp/keys/${id}/activity${before ? `?before=${before}` : ""}`),

  jobKeys: () => get<JobKeys>("/jobs/keys"),
  createJobKey: (k: { name: string; expiresAt: number; permissions: JobPermissions }) =>
    post<NewJobKey>("/jobs/keys", k),
  updateJobKey: (id: number, k: { name: string; permissions: JobPermissions }) =>
    patch<{ ok: true }>(`/jobs/keys/${id}`, k),
  revokeJobKey: (id: number) => del<{ ok: true }>(`/jobs/keys/${id}`),
  registryLogins: () => get<RegistryLogins>("/jobs/logins"),
  addRegistryLogin: (l: { scope: string; username: string; password: string }) =>
    post<{ id: number; scope: string }>("/jobs/logins", l),
  replaceRegistryLogin: (id: number, l: { username: string; password: string }) => put<{ ok: true }>(`/jobs/logins/${id}`, l),
  deleteRegistryLogin: (id: number) => del<{ ok: true }>(`/jobs/logins/${id}`),
  /** Asks the agent now. */
  machineJobs: (id: string) => get<MachineJobs>(`/machines/${encodeURIComponent(id)}/jobs`),
  /** Changes only what is given. */
  setMachineJobs: (id: string, change: { accepts: boolean } | { turnOn: boolean } | { turnOff: boolean } | { limits: JobLimits }) =>
    put<{ accepts: boolean; turnOn: boolean; turnOff: boolean; limits: JobLimits }>(`/machines/${encodeURIComponent(id)}/jobs`, change),
  /** Checked now, which can take seconds. */
  machineTest: (id: string) => get<MachineTestReport | null>(`/machines/${encodeURIComponent(id)}/jobs/test`),
  testMachine: (id: string) => post<{ ok: true }>(`/machines/${encodeURIComponent(id)}/jobs/test`),
  jobLan: () => get<JobLan>("/jobs/lan"),
  jobs: (before?: string) => get<JobPage>(`/jobs${before ? `?before=${encodeURIComponent(before)}` : ""}`),
  turnOff: () => get<TurnOffPlan[]>("/jobs/turn-off"),
  job: (id: string) => get<JobInfo>(`/jobs/${encodeURIComponent(id)}`),
  cancelJob: (id: string) => post<{ ok: true }>(`/jobs/${encodeURIComponent(id)}/cancel`),
  setJobLan: (address: string | null) => put<{ ok: true }>("/jobs/lan", { address }),
};

export function logsUrl(machine: string, containers: string[], tail: number, since?: number) {
  const q = new URLSearchParams({ machine, containers: containers.join(","), tail: String(tail) });
  if (since !== undefined) q.set("since", String(since));
  return `/api/logs?${q}`;
}

/** Live while the job runs, and what is stored of it afterwards. */
export function jobLogUrl(id: string, tail: number, since?: number) {
  const q = new URLSearchParams({ tail: String(tail) });
  if (since !== undefined) q.set("since", String(since));
  return `/api/jobs/${encodeURIComponent(id)}/log?${q}`;
}

/** The machine list, sent again whenever it changes. */
export const MACHINE_EVENTS_URL = "/api/machines/events";
