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
