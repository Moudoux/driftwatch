import { useEffect, useState } from "react";
import { api } from "../../lib/api";
import { milliseconds, rate, relativeTime, sentence } from "../../lib/format";
import { usePoll } from "../../lib/poll";
import type { MachineTestReport } from "../../lib/types";
import { Button, Card, ErrorNote, Note } from "../ui";

const WHAT_FAILED: Record<NonNullable<MachineTestReport["failed"]>["part"], string> = {
  driftwatch: "Driftwatch couldn't begin",
  machine: "The machine couldn't run it",
  lan: "The LAN address doesn't work",
  mount: "The machine couldn't mount the files",
  read: "Reading failed",
  write: "Writing failed",
  smallFiles: "Small files failed",
};

const files = (n: number) => `${Math.round(n).toLocaleString("en-US")}/s`;

/** Runs a small mount on the machine and shows how fast it is, or which part doesn't work. `unable`: why it can't be tested. */
export function MachineTest({ machine, unable }: { machine: string; unable: string | null }) {
  const [report, setReport] = useState<MachineTestReport | null>(null);
  const [starting, setStarting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const load = async () => {
    try {
      setReport(await api.machineTest(machine));
    } catch {
      // The next one may work. While a test runs there is a next one.
    }
  };
  useEffect(() => void load(), [machine]);
  const running = report?.running ?? false;
  usePoll(load, 1000, running);

  const start = async () => {
    setStarting(true);
    setError(null);
    try {
      await api.testMachine(machine);
    } catch (e) {
      setError(sentence((e as Error).message));
    }
    await load();
    setStarting(false);
  };

  const rows: [string, string][] = [];
  const row = (label: string, value: string | null) => value !== null && rows.push([label, value]);
  if (report) {
    const { lan, response, read, write, smallRead, smallWrite } = report;
    row("LAN address", lan);
    row("Response time", response === null ? null : milliseconds(response));
    row("Read", read === null ? null : rate(read));
    row("Write", write === null ? null : rate(write));
    row("Small files read", smallRead === null ? null : files(smallRead));
    row("Small files written", smallWrite === null ? null : files(smallWrite));
  }

  return (
    <Card>
      <div className="flex items-center gap-6 px-5 py-4">
        <div className="min-w-0 flex-1">
          <h3 className="text-[13px] font-medium text-fg">Test</h3>
          <p className="mt-0.5 text-xs leading-relaxed text-fg-muted">
            {unable ?? "Mounts a few files from Driftwatch on the machine and measures how fast they are. Jobs wait meanwhile."}
          </p>
        </div>
        <Button size="sm" loading={starting || running} disabled={!!unable} onClick={() => void start()}>
          {running ? "Testing" : report ? "Test again" : "Test"}
        </Button>
      </div>
      {(report || error) && (
        <div className="space-y-3 border-t border-line px-5 py-4" aria-live="polite">
          <ErrorNote error={error} />
          {report?.failed && (
            <Note tone="bad">
              <span className="block font-medium">{WHAT_FAILED[report.failed.part]}</span>
              {sentence(report.failed.message)}
            </Note>
          )}
          {rows.length > 0 && (
            <dl className="grid grid-cols-2 gap-x-6 gap-y-3">
              {rows.map(([label, value]) => (
                <div key={label} className="min-w-0">
                  <dt className="text-xs text-fg-muted">{label}</dt>
                  <dd className="mt-0.5 break-words text-[13px] font-medium tabular-nums text-fg">{value}</dd>
                </div>
              ))}
            </dl>
          )}
          {report && (
            <p className="text-xs leading-relaxed text-fg-faint">
              {!report.decided
                ? "It takes a few seconds."
                : report.running
                  ? "Removing what is left of it. If the machine is away, that happens when it is back."
                  : `Tested ${relativeTime(report.startedAt)}.${
                      report.failed ? "" : " A job's files come from the program that submitted it, so they can be slower."
                    }`}
            </p>
          )}
        </div>
      )}
    </Card>
  );
}
