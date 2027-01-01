export interface ContainerInfo {
  id: string;
  name: string;
  image: string;
  state: string;
  status: string;
  created: number;
  project: string | null;
  service: string | null;
}

export interface HostInfo {
  version: string;
  hostname: string;
  dockerVersion: string;
  os: string;
  arch: string;
  cpus: number;
  memTotal: number;
  /** Null for agents from before usage stats. */
  cpuModel: string | null;
  /** Physical cores, if known; `cpus` counts threads. */
  cores: number | null;
}

/** Bytes. */
export interface Amount {
  used: number;
  total: number;
}

export interface NetStats {
  /** Bytes since boot, or since the container started. */
  rx: number;
  tx: number;
  /** Bytes per second; null until there are two samples. */
  rxRate: number | null;
  txRate: number | null;
}

export interface ContainerStats {
  /** Percent of one core, like `docker stats`: 200 is two busy cores. */
  cpu: number | null;
  /** `total` is the container's limit, or the machine's memory without one. */
  mem: Amount | null;
  net: NetStats | null;
  /** Id of the container whose network this one uses. */
  netFrom: string | null;
  startedAt: number | null;
}

export interface MachineStats {
  /** 0 to 100, over all cores. */
  cpu: number | null;
  mem: Amount | null;
  disk: (Amount & { available: number }) | null;
  /** Null if the host's counters aren't mounted into the container. */
  net: NetStats | null;
  bootedAt: number | null;
  containers: Record<string, ContainerStats>;
  containersError: string | null;
}

/** A machine's usage over one stretch of time: averages, except cpuMax. */
export interface UsageBucket {
  /** Unix seconds: where the stretch starts. */
  at: number;
  cpu: number | null;
  cpuMax: number | null;
  memUsed: number | null;
  memTotal: number | null;
  /** Bytes per second. */
  rxRate: number | null;
  txRate: number | null;
}

export interface UsageHistory {
  /** 0: the history is off. */
  keepDays: number;
  /** Seconds per bucket. */
  step: number;
  since: number;
  points: UsageBucket[];
}

export interface ContainerSize {
  /** Bytes the container wrote to its own file system (not to volumes). */
  written: number;
  image: number;
}

export interface MachineStatus {
  online: boolean;
  checkedAt: number | null;
  lastSeen: number | null;
  error: string | null;
  latencyMs: number | null;
  info: HostInfo | null;
  containers: ContainerInfo[];
  /** Collected only while the UI is open, so null at first. */
  stats: MachineStats | null;
  statsError: string | null;
  sizes: Record<string, ContainerSize>;
}

export interface Machine extends MachineStatus {
  id: string;
  name: string;
  kind: "local" | "agent";
  address: string | null;
  /** Null without power control. */
  power: PowerState | null;
}

export type PowerAction = "on" | "off" | "forceOff";

export interface PowerState {
  kind: PowerSettings["kind"];
  /** Set while Driftwatch turned it on or off and it is away, or about to be. */
  phase: "starting" | "stopping" | "off" | null;
  /** Unix seconds: when the phase began. */
  since: number | null;
}

/** As the server gives them: without the password. */
export interface PowerSettings {
  kind: "powerButton";
  address: string;
  username: string;
}

export interface AgentRow {
  id: string;
  name: string;
  address: string;
  port: number;
  fingerprint: string;
  createdAt: number;
  certIssuedAt: number;
}

export interface AgentSnippet {
  compose: string;
  env: string;
  composeInline: string;
  tailscaleHostname: string;
}

export interface Passkey {
  id: string;
  name: string;
  createdAt: number;
  lastUsedAt: number | null;
  current: boolean;
}

export interface SystemInfo {
  version: string;
  publicUrl: string;
  rpId: string;
  caFingerprint: string;
  localCollection: boolean;
  image: string;
  controlSnippet: string;
}

export interface AuthStatus {
  authenticated: boolean;
  setupRequired: boolean;
  rpId: string;
  version: string;
  /** False once passkey sign-in is turned off and single sign-on is linked. */
  passkeyLogin: boolean;
  /** Present when single sign-on (OpenID Connect) is configured. */
  oidc: { label: string } | null;
}

export interface Identity {
  id: number;
  name: string;
  subject: string;
  issuer: string;
  /** Belongs to the currently configured issuer. */
  active: boolean;
  createdAt: number;
  lastUsedAt: number | null;
  current: boolean;
}

export interface SsoInfo {
  enabled: boolean;
  label: string;
  issuer: string | null;
  redirectUrl: string | null;
  passkeyLogin: boolean;
  /** Unknown identities are linked on their first sign-in. */
  autoRegister: boolean;
  /** Sign-in needs one of these groups (empty: no restriction). */
  allowedGroups: string[];
  identities: Identity[];
}

/** Events from /api/logs, mirroring `LogEvent` in the Rust code. */
export type LogEvent =
  | { k: "l"; c: string; s: "o" | "e"; t: number; m: string }
  | { k: "s"; c: string; state: string; msg?: string };

// ---- notifications (Switchboard) ----

export type Streams = "any" | "stdout" | "stderr";

export interface FilterSpec {
  pattern: string;
  regex: boolean;
  caseSensitive: boolean;
  /** Lines that also match any of these are skipped. */
  exclude: Exclude[];
  streams: Streams;
}

/** Contains `text`, or with `regex` has a match of it; ignores case unless `caseSensitive`. */
export interface Exclude {
  text: string;
  regex: boolean;
  caseSensitive: boolean;
}

export type RuleKind =
  | { type: "machineOffline"; afterSecs: number; recovery: boolean }
  | {
      type: "container";
      stopped: boolean;
      onlyFailures: boolean;
      unhealthy: boolean;
      restarting: boolean;
      recovery: boolean;
    }
  | { type: "containerUpdated" }
  | { type: "log"; filter: FilterSpec; cooldownSecs: number; includeLine: boolean; quietDuringUpgrades: boolean }
  | { type: "hostLogin"; cooldownSecs: number; includeDetails: boolean }
  | { type: "hostWatch" }
  | { type: "hostFailedLogins"; cooldownSecs: number; includeDetails: boolean }
  | { type: "hostAttention"; restart: boolean; updates: boolean; units: boolean; lists: boolean };

export interface RuleSpec {
  name: string;
  enabled: boolean;
  /** 1 (noise) to 5 (urgent). */
  priority: number;
  /** Machine ids; null for every machine. */
  machines: string[] | null;
  /** Container name patterns with * and ?; null for every container. */
  containers: string[] | null;
  kind: RuleKind;
}

export interface NotificationSettings {
  /** Whether DRIFTWATCH_SWITCHBOARD_URL is set. */
  available: boolean;
  url: string | null;
  token: { hint: string } | null;
  enabled: boolean;
  link: boolean;
  /** `spec` is null for a rule this release can't read. */
  rules: { id: number; spec: RuleSpec | null }[];
  maxRules: number;
}

export interface SentNotification {
  id: number;
  at: number;
  ruleId: number | null;
  title: string;
  body: string;
  priority: number;
  status: "pending" | "sent" | "failed";
  code: string | null;
}

// ---- the hosts themselves ----

/** null: the collector couldn't tell. */
export interface HostStatus {
  restartNeeded: boolean | { since: number | null; packages: string[] } | null;
  updates: { group: string; package: string; installed: string; available: string }[] | null;
  listsUpdatedAt: number | null;
  failedUnits: string[] | null;
}

export interface SeenLogin {
  known: boolean;
  /** Only SSH logins with a key can be approved. */
  approvable: boolean;
  login: {
    id: number;
    machine: string;
    kind: "ssh" | "console";
    user: string;
    key: string;
    /** An address, or the console's tty. */
    source: string;
    method: string;
    firstAt: number;
    lastAt: number;
    count: number;
  };
}

export interface KnownLogin {
  id: number;
  machine: string;
  user: string;
  key: string;
  /** CIDR. */
  source: string;
  createdAt: number;
}

export interface HostLogins {
  logins: SeenLogin[];
  known: KnownLogin[];
}

export interface HostView extends HostLogins {
  state: "ok" | "offline" | "notSetUp" | "missing" | "invalid" | "oldAgent" | "failed";
  reason: string | null;
  /** The collector's beat stands still. */
  stopped: boolean;
  readAt: number | null;
  /** It has had host data, so its absence is worth an alert. */
  expected: boolean;
  data: {
    writtenAt: number;
    failedLogins: { total: number; recent: { at: number; user: string | null; source: string | null }[] };
    status: HostStatus;
  } | null;
}

// ---- MCP ----

export interface McpPermissions {
  machines: string[] | null;
  containers: string[] | null;
  logs: boolean;
  /** How far back logs may be read; null for all. */
  logHours: number | null;
  usage: boolean;
  notifications: boolean;
}

export interface McpKey {
  id: number;
  name: string;
  hint: string;
  permissions: McpPermissions;
  createdAt: number;
  expiresAt: number;
  lastUsedAt: number | null;
  expired: boolean;
  calls7d: number;
}

export interface McpKeys {
  endpoint: string;
  keys: McpKey[];
  maxKeys: number;
  maxDays: number;
}

export interface McpActivity {
  entries: { id: number; at: number; tool: string; ok: boolean; summary: string }[];
  next: number | null;
}

// ---- jobs ----

/** For each job. What isn't there has no limit. */
export interface JobLimits {
  cpus?: number;
  memoryMb?: number;
  /** Seconds. */
  timeout?: number;
}

export interface JobPermissions {
  /** Ids; null for every machine. */
  machines: string[] | null;
  /** Not there if there are none. */
  limits?: JobLimits;
  /** How many of its jobs may wait or run. Not there if it is the default. */
  maxOpen?: number;
  /** Ids of the registry logins that its jobs may use. Not there if there are none. */
  logins?: number[];
}

/** A login for private images, without what is in it. */
export interface RegistryLogin {
  id: number;
  /** A registry and a path, such as ghcr.io/example. */
  scope: string;
  createdAt: number;
  changedAt: number;
  /** How many keys may use it. */
  keys: number;
}

export interface RegistryLogins {
  logins: RegistryLogin[];
  maxLogins: number;
}

export interface JobKey {
  id: number;
  name: string;
  /** How it starts. */
  hint: string;
  permissions: JobPermissions;
  createdAt: number;
  expiresAt: number;
  lastUsedAt: number | null;
  expired: boolean;
  /** How many of its jobs wait or run. Revoking it ends them. */
  jobs: number;
}

export interface JobKeys {
  keys: JobKey[];
  maxKeys: number;
  maxDays: number;
  /** Jobs of a key that may wait or run: unless it says otherwise, and at most. */
  defaultOpen: number;
  maxOpen: number;
}

export interface NewJobKey {
  id: number;
  /** Only now. */
  token: string;
  lan: string | null;
  /** Why it has no LAN address. */
  lanProblem: string | null;
}

export type JobState =
  | "queued"
  | "startingMachine"
  | "preparing"
  | "running"
  | "finishing"
  | "done"
  | "failed"
  | "cancelled"
  | "lost"
  | "unknown";

/** A job in the web UI. What it was told to run isn't in it: arguments can hold secrets. */
export interface JobInfo {
  id: string;
  keyName: string;
  /** The machine's id. It may be gone. */
  machine: string;
  image: string;
  imageId: string | null;
  /** Where it is. How it ended is in `outcome`. */
  state: JobState;
  detail: string | null;
  /** While it waits: how many jobs its machine runs before it. */
  ahead: number | null;
  submitterAway: boolean;
  /** `outcome` is decided, and the job is being removed. */
  ending: boolean;
  outcome: { state: JobState; code?: number; reason?: string; message?: string } | null;
  createdAt: number;
  startedAt: number | null;
  endedAt: number | null;
  /** Nothing of it is left on its machine. */
  removed: boolean;
  mounts: { target: string; readOnly: boolean }[];
  scratch: string[];
  network: "internet" | "none";
  /** What it got. Before its start: what it asked for, or null. */
  cpus: number | null;
  memoryMb: number | null;
  /** Seconds. */
  timeout: number | null;
  startWithin: number;
  /** Null: none is stored. */
  log: { bytes: number; startCut: boolean; endMissing: boolean; dropped: boolean } | null;
}

export interface JobPage {
  /** Null on the pages after the first. */
  open: JobInfo[] | null;
  ended: JobInfo[];
  /** For `before` of the next page. */
  next: string | null;
}

export interface MachineJobs {
  accepts: boolean;
  /** It has power control. Without it, `turnOn` and `turnOff` do nothing. */
  power: boolean;
  /** Jobs that wait turn it on. */
  turnOn: boolean;
  /** And it is turned off again after them. */
  turnOff: boolean;
  /** It says who logs in, which keeps it on. */
  hostData: boolean;
  limits: JobLimits;
  /** `tests`: it is new enough for the Test button. */
  worker: { arch: string; cpus: number; memoryMb: number; tests: boolean } | null;
  /** Why it can't run jobs. */
  problem: string | null;
}

/** The last test of a machine since Driftwatch started. What isn't known yet is null. */
export interface MachineTestReport {
  /** Unix seconds. */
  startedAt: number;
  /** Until nothing of it is left on the machine. */
  running: boolean;
  /** Its result is known. */
  decided: boolean;
  lan: string | null;
  /** Of the control link, in microseconds. */
  response: number | null;
  /** Bytes each second. */
  read: number | null;
  write: number | null;
  /** Files each second. */
  smallRead: number | null;
  smallWrite: number | null;
  failed: { part: "driftwatch" | "machine" | "lan" | "mount" | "read" | "write" | "smallFiles"; message: string } | null;
}

/** What happens to a machine that has no job, if it may be turned off. */
export interface TurnOffPlan {
  machine: string;
  /** Unix seconds: when it is turned off. Null if it stays on. */
  at: number | null;
  staysOn: string | null;
  /** A job turned it on. */
  ours: boolean;
}

export interface JobLan {
  /** Set by hand. */
  set: string | null;
  /** What is used; null if it doesn't work. */
  address: string | null;
  problem: string | null;
}
