import { Ban, ChevronDown, Container } from "lucide-react";
import { useCallback, useMemo, useRef, useState } from "react";
import { api, ApiError, jobLogUrl } from "../lib/api";
import { bytes, duration, formatDate, relativeTime, span, uptime } from "../lib/format";
import { usePoll } from "../lib/poll";
import { href } from "../lib/router";
import type { JobInfo, Machine } from "../lib/types";
import { Crumb, describeState, type LogPart, type LogSource, LogView } from "./LogViewer";
import { useExpanded } from "./Sidebar";
import { TurnOff } from "./TurnOff";
import {
  Badge,
  Button,
  Card,
  Code,
  ConfirmDialog,
  cx,
  EmptyState,
  ErrorNote,
  List,
  ListItem,
  Loading,
  Note,
  PageHeader,
  Section,
  toast,
} from "./ui";

const POLL_MS = 3000;

type Tone = "neutral" | "ok" | "bad" | "warn" | "accent";

/** Without the digest, which says nothing to people. */
const imageName = (image: string) => image.replace(/@sha256:[0-9a-f]+$/, "");
const machineName = (machines: Machine[], id: string) => machines.find((m) => m.id === id)?.name ?? id;
const jobs = (n: number) => (n === 1 ? "1 job" : `${n} jobs`);

/** Where a job is, or how it ended. */
function status(j: JobInfo): { text: string; tone: Tone } {
  if (j.ending) return { text: j.outcome?.state === "cancelled" ? "Cancelling" : "Ending", tone: "neutral" };
  if (j.endedAt === null)
    switch (j.state) {
      case "queued":
        return { text: "Waiting", tone: "neutral" };
      case "startingMachine":
        return { text: "Starting the machine", tone: "accent" };
      case "preparing":
        return { text: "Preparing", tone: "accent" };
      case "finishing":
        return { text: "Finishing", tone: "accent" };
      default:
        return { text: "Running", tone: "ok" };
    }
  switch (j.outcome?.state ?? j.state) {
    case "done":
      return j.outcome?.code ? { text: `Exit code ${j.outcome.code}`, tone: "warn" } : { text: "Done", tone: "ok" };
    case "cancelled":
      return { text: "Cancelled", tone: "neutral" };
    case "lost":
      return { text: "Lost", tone: "bad" };
    default:
      return { text: "Failed", tone: "bad" };
  }
}

/** One sentence on why it waits, what it is doing, or why it ended like this. */
function explain(j: JobInfo, machine: string): string | null {
  const sentence = (t: string) => t.charAt(0).toUpperCase() + t.slice(1);
  if (j.outcome) {
    const { state, message, reason } = j.outcome;
    if (state === "cancelled") return `Cancelled ${message ?? "by its submitter"}`;
    // `machineLost` → "machine lost"
    const why = message ?? reason?.replace(/[A-Z]/g, (c) => ` ${c.toLowerCase()}`);
    return why ? sentence(why) : null;
  }
  if (j.submitterAway) return "Its submitter is away. Without it, the job is lost after 2 minutes";
  if (j.state !== "queued") return j.detail && sentence(j.detail);
  if (j.ahead) return `Waits for ${jobs(j.ahead)} before it on ${machine}`;
  return j.detail ? sentence(j.detail) : "Starts in a moment";
}

function when(j: JobInfo): string {
  if (j.endedAt !== null) {
    const ran = j.startedAt === null ? "never started" : `ran for ${duration(Math.max(1, j.endedAt - j.startedAt))}`;
    return `ended ${relativeTime(j.endedAt)}, ${ran}`;
  }
  return j.startedAt ? `running for ${uptime(j.startedAt)}` : `submitted ${relativeTime(j.createdAt)}`;
}

const canCancel = (j: JobInfo) => j.endedAt === null && !j.ending;

function CancelDialog({ job, machine, onClose, onDone }: { job: JobInfo; machine: string; onClose: () => void; onDone: () => void }) {
  return (
    <ConfirmDialog
      title="Cancel this job?"
      description={
        <>
          <span className="break-all font-medium text-fg">{imageName(job.image)}</span> on {machine}.{" "}
          {job.startedAt ? "It is stopped at once. What it has written to its folders so far stays there." : "It hasn't started yet."}
        </>
      }
      action="Cancel job"
      keep="Keep it"
      onClose={onClose}
      onConfirm={async () => {
        try {
          await api.cancelJob(job.id);
        } finally {
          // It may have ended in the meantime.
          onDone();
        }
        toast("Job cancelled");
      }}
    />
  );
}

interface Loaded {
  open: JobInfo[];
  ended: JobInfo[];
  next: string | null;
}

/** The newest page in front of what was loaded before. Starts over if there may be jobs in between that nobody loaded. */
function merge(before: Loaded | null, page: Loaded): Loaded {
  const fresh = new Set(page.ended.map((j) => j.id));
  if (!before || (page.next !== null && !before.ended.some((j) => fresh.has(j.id)))) return page;
  return { ...page, ended: [...page.ended, ...before.ended.filter((j) => !fresh.has(j.id))], next: before.next };
}

export function Jobs({ machines }: { machines: Machine[] }) {
  const [data, setData] = useState<Loaded | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loadingMore, setLoadingMore] = useState(false);
  const [cancelling, setCancelling] = useState<JobInfo | null>(null);

  const load = useCallback(async () => {
    try {
      const page = await api.jobs();
      setData((d) => merge(d, { ...page, open: page.open ?? [] }));
      setError(null);
    } catch (e) {
      setError((e as Error).message);
    }
  }, []);
  usePoll(load, POLL_MS);

  const more = async (next: string) => {
    setLoadingMore(true);
    try {
      const page = await api.jobs(next);
      setData((d) => {
        // Not if the list has started over.
        if (!d || d.next !== next) return d;
        const known = new Set(d.ended.map((j) => j.id));
        return { ...d, ended: [...d.ended, ...page.ended.filter((j) => !known.has(j.id))], next: page.next };
      });
    } catch (e) {
      toast((e as Error).message, true);
    } finally {
      setLoadingMore(false);
    }
  };

  const row = (j: JobInfo) => {
    const { text, tone } = status(j);
    const machine = machineName(machines, j.machine);
    const why = explain(j, machine);
    return (
      <ListItem
        key={j.id}
        href={href({ name: "job", job: j.id })}
        title={<span title={j.image}>{imageName(j.image)}</span>}
        badges={<Badge tone={tone}>{text}</Badge>}
        actions={
          canCancel(j) && (
            <Button size="sm" onClick={() => setCancelling(j)} aria-label={`Cancel ${imageName(j.image)}`}>
              Cancel
            </Button>
          )
        }
      >
        <span className="block break-words">
          {machine} · {j.keyName} · {when(j)}
        </span>
        {why && <span className={cx("line-clamp-2 break-words", tone === "bad" ? "text-bad" : "text-fg-faint")}>{why}</span>}
      </ListItem>
    );
  };

  return (
    <div className="h-full overflow-y-auto">
      <PageHeader title="Jobs" description="Containers that run on another machine, with the files of whoever submitted them." />
      <div className="space-y-10 px-5 pb-16 pt-6 sm:px-8">
        {!data ? (
          <Loading error={error} onRetry={() => void load()} />
        ) : (
          <>
            <ErrorNote error={error} />
            <TurnOff name={(id) => machineName(machines, id)} hide={(id) => !!machines.find((m) => m.id === id)?.power?.phase} />
            {data.open.length === 0 && data.ended.length === 0 ? (
              <Card>
                <EmptyState icon={<Container className="size-5" />} title="No jobs yet">
                  Submit one with <Code>dw run</Code> on your computer. It needs a{" "}
                  <a href={href({ name: "admin", tab: "jobs" })} className="text-accent hover:underline">
                    job key
                  </a>
                  , and a machine that accepts jobs.
                </EmptyState>
              </Card>
            ) : (
              <>
                <Section title="Now">
                  <Card className="overflow-hidden">
                    {data.open.length > 0 ? (
                      <List>{data.open.map(row)}</List>
                    ) : (
                      <p className="px-5 py-4 text-[13px] text-fg-muted">No job waits or runs.</p>
                    )}
                  </Card>
                </Section>
                <Section title="Ended in the last 30 days">
                  <Card className="overflow-hidden">
                    {data.ended.length > 0 ? (
                      <List>{data.ended.map(row)}</List>
                    ) : (
                      <p className="px-5 py-4 text-[13px] text-fg-muted">None yet.</p>
                    )}
                  </Card>
                  {data.next !== null && (
                    <div className="flex justify-center">
                      <Button loading={loadingMore} onClick={() => void more(data.next!)}>
                        Show more
                      </Button>
                    </div>
                  )}
                </Section>
              </>
            )}
          </>
        )}
      </div>
      {cancelling && (
        <CancelDialog
          job={cancelling}
          machine={machineName(machines, cancelling.machine)}
          onClose={() => setCancelling(null)}
          onDone={() => void load()}
        />
      )}
    </div>
  );
}

/** Short, or a phone cuts them off. */
const jobNotice: LogSource["notice"] = (state, msg, first) => {
  switch (state) {
    case "startCut":
      return { text: "The start is cut off, over 1 MiB", tone: "info", first: true };
    case "endMissing":
      return { text: "The end of the log is missing", tone: "bad" };
    case "noLog":
      return { text: `No log is stored: ${msg ?? "nobody knows why"}.`, tone: "info", instead: true };
    case "exited":
      return first ? null : { text: "The container has ended", tone: "info" };
    // The job is over in a moment, which says it better.
    case "removed":
      return null;
    default:
      return first ? null : describeState(state, msg);
  }
};

/** What is stored of its log, in words. */
function logInfo(j: JobInfo): string {
  if (j.endedAt === null) return "Stored when the job ends, the last 1 MiB of it";
  if (!j.log) return !j.removed && j.startedAt ? "Not stored. It follows if the machine comes back" : "None";
  if (j.log.dropped) return "Deleted, to make room for newer ones";
  const gaps = [j.log.startCut && "the start is cut off", j.log.endMissing && "the end is missing"].filter(Boolean);
  return [bytes(j.log.bytes), ...gaps].join(", ");
}

export function JobPage({ id, machines }: { id: string; machines: Machine[] }) {
  const [job, setJob] = useState<JobInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [gone, setGone] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [details, toggleDetails] = useExpanded("job-details", false);
  /** Answers can overtake each other, since the end of the log asks too. */
  const asked = useRef(0);

  const load = useCallback(async () => {
    const n = ++asked.current;
    try {
      const j = await api.job(id);
      if (n !== asked.current) return;
      setJob(j);
      setError(null);
    } catch (e) {
      if (n !== asked.current) return;
      if (e instanceof ApiError && e.status === 404) setGone(true);
      else setError((e as Error).message);
    }
  }, [id]);
  // Something can still change as long as its machine hasn't removed it.
  usePoll(load, POLL_MS, !gone && !(job && job.endedAt !== null && job.removed));

  const source = useMemo<LogSource>(
    () => ({
      url: (tail, since) => jobLogUrl(id, tail, since),
      notice: jobNotice,
      ended: "The job is over",
      storedAfterwards: true,
    }),
    [id],
  );
  const image = job ? imageName(job.image) : "";
  const parts = useMemo<LogPart[]>(() => [{ id, name: image, state: "" }], [id, image]);

  if (gone)
    return (
      <div className="flex h-full items-center justify-center">
        <EmptyState icon={<Container className="size-5" />} title="Job not found">
          Jobs are kept for 30 days after their end.
          <div className="mt-5">
            <a href={href({ name: "jobs" })} className="text-accent hover:underline">
              Go to the jobs
            </a>
          </div>
        </EmptyState>
      </div>
    );
  if (!job)
    return (
      <div className="p-5 sm:p-8">
        <Loading error={error} onRetry={() => void load()} />
      </div>
    );

  const over = job.endedAt !== null;
  const machine = machineName(machines, job.machine);
  const { text, tone } = status(job);
  const why = explain(job, machine);
  return (
    <>
      <LogView
        source={source}
        parts={parts}
        title={image}
        stored={over}
        waiting={!over && job.startedAt === null}
        empty={over ? "It printed nothing." : job.startedAt === null ? "There is no log until the job starts." : undefined}
        onEnd={() => void load()}
        above={
          <>
            <Crumb to={{ name: "jobs" }}>Jobs</Crumb>
            <span>/</span>
            {machines.some((m) => m.id === job.machine) ? (
              <Crumb to={{ name: "machine", machine: job.machine }}>{machine}</Crumb>
            ) : (
              <span className="truncate">{machine}</span>
            )}
          </>
        }
        // On a phone there is only room for the image.
        beside={
          <Badge tone={tone} className="max-sm:hidden">
            {text}
          </Badge>
        }
        actions={
          canCancel(job) && (
            <Button size="sm" icon={<Ban className="size-3.5" />} onClick={() => setCancelling(true)}>
              Cancel
            </Button>
          )
        }
        below={
          <div className="px-5 pb-3 text-xs leading-relaxed text-fg-muted">
            {error && (
              <div className="pb-2">
                <Note tone="warn">This may be out of date: {error}</Note>
              </div>
            )}
            <div className="flex items-start justify-between gap-4">
              <div className="min-w-0">
                <span className="block break-words">
                  <Badge tone={tone} className="mr-2 sm:hidden">
                    {text}
                  </Badge>
                  {job.keyName} · {when(job)}
                </span>
                {why && <span className={cx("block break-words", tone === "bad" && "text-bad")}>{why}</span>}
              </div>
              <button
                type="button"
                onClick={toggleDetails}
                aria-expanded={details}
                className="-my-1 inline-flex h-7 shrink-0 items-center gap-1 rounded-lg px-2 font-medium text-fg-muted hover:bg-hover hover:text-fg"
              >
                Details
                <ChevronDown className={cx("size-3.5 transition-transform duration-100", details && "rotate-180")} />
              </button>
            </div>
            {details && <Details job={job} machine={machine} />}
          </div>
        }
      />
      {cancelling && (
        <CancelDialog job={job} machine={machine} onClose={() => setCancelling(false)} onDone={() => void load()} />
      )}
    </>
  );
}

function Details({ job: j, machine }: { job: JobInfo; machine: string }) {
  const paths = (all: string[]) =>
    all.length === 0 ? "None" : all.map((p) => <span key={p} className="block break-all font-mono text-[11px] leading-5">{p}</span>);
  // Without a wish, the limits at its start decide. Jobs from before limits had what the machine gives by itself.
  const unasked = (before: string) => (j.startedAt ? before : j.endedAt === null ? "Decided when it starts" : "It didn't ask for any");
  const rows: [string, React.ReactNode][] = [
    ["Image", <span key="i" className="break-all">{j.image}</span>],
    ["Image ID", j.imageId ? <span key="d" className="break-all font-mono text-[11px]">{j.imageId.replace(/^sha256:/, "").slice(0, 12)}</span> : "Not known yet"],
    ["Machine", machine],
    ["Key", j.keyName],
    ["Job", <span key="j" className="break-all font-mono text-[11px]">{j.id}</span>],
    ["Submitted", formatDate(j.createdAt)],
    ["Started", j.startedAt ? formatDate(j.startedAt) : j.endedAt === null ? `Not yet, ${formatDate(j.createdAt + j.startWithin)} at the latest` : "Never"],
    ["Ended", j.endedAt ? formatDate(j.endedAt) : "Not yet"],
    ["Exit code", j.outcome?.code ?? "None"],
    ["Folders", paths(j.mounts.map((m) => (m.readOnly ? `${m.target} (read-only)` : m.target)))],
    ["Scratch folders", paths(j.scratch)],
    ["Network", j.network === "none" ? "None" : "Internet, no private addresses"],
    ["CPUs", j.cpus ?? unasked("All")],
    ["Memory", j.memoryMb ? bytes(j.memoryMb * 1024 * 1024) : unasked("80% of the machine's")],
    ["May run for", j.timeout ? span(j.timeout) : unasked("1d")],
    ["May wait for", span(j.startWithin)],
    ["Log", logInfo(j)],
  ];
  if (j.endedAt !== null && !j.removed) rows.push(["Left on the machine", "Something may be. It is removed when the machine is back"]);
  return (
    <dl className="mt-2 grid max-h-[38dvh] grid-cols-2 gap-x-6 gap-y-2.5 overflow-y-auto rounded-lg border border-line bg-panel px-4 py-3 lg:grid-cols-3">
      {rows.map(([name, value]) => (
        <div key={name} className="min-w-0">
          <dt className="text-fg-faint">{name}</dt>
          <dd className="break-words text-fg">{value}</dd>
        </div>
      ))}
    </dl>
  );
}
