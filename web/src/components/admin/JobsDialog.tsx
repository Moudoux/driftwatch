import { useEffect, useState } from "react";
import { api } from "../../lib/api";
import { bytes, sentence } from "../../lib/format";
import type { AgentRow, MachineJobs } from "../../lib/types";
import { Button, Card, ErrorNote, Footnote, Loading, Modal, ModalActions, Note, SettingRow, toast } from "../ui";
import { TurnOff } from "../TurnOff";
import { LimitFields, useLimits } from "./Limits";
import { MachineTest } from "./MachineTest";

/** Whether a machine accepts jobs, how much one may use, and what its agent says about that. The switches work at once. */
export function JobsDialog({ agent, onClose, onSaved }: { agent: AgentRow; onClose: () => void; onSaved: () => void }) {
  const [jobs, setJobs] = useState<MachineJobs | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const limits = useLimits({});
  const load = () => {
    setError(null);
    api
      .machineJobs(agent.id)
      .then((j) => {
        setJobs(j);
        limits.reset(j.limits);
      })
      .catch((e) => setError(e.message));
  };
  useEffect(load, [agent.id]);

  const save = async (change: Parameters<typeof api.setMachineJobs>[1], says: string) => {
    setBusy(true);
    setError(null);
    try {
      const saved = await api.setMachineJobs(agent.id, change);
      setJobs((j) => j && { ...j, ...saved });
      // A switch leaves alone what is being typed.
      if ("limits" in change) limits.reset(saved.limits);
      toast(says);
      onSaved();
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open
      persistent={limits.changed}
      onClose={onClose}
      title={`Jobs on ${agent.name}`}
      description="Programs with a job key can run containers on this machine, with their own files."
    >
      {!jobs ? (
        <Loading error={error} onRetry={load} />
      ) : (
        <form
          className="space-y-5"
          onChange={() => setError(null)}
          onSubmit={(e) => {
            e.preventDefault();
            if (limits.problem) setError(limits.problem);
            else if (limits.changed) void save({ limits: limits.limits }, "Limits saved");
          }}
        >
          {jobs.problem && (
            <Note tone="warn">
              <span className="block font-medium">Not ready for jobs</span>
              {sentence(jobs.problem)}
            </Note>
          )}
          <Card>
            <SettingRow
              title="Accept jobs"
              description={
                jobs.accepts ? "If you turn it off, jobs that it has accepted go on." : "It refuses every job while this is off."
              }
              checked={jobs.accepts}
              disabled={busy}
              onChange={(accepts) =>
                void save({ accepts }, accepts ? `${agent.name} accepts jobs` : `${agent.name} no longer accepts jobs`)
              }
            />
            {jobs.power && (
              <SettingRow
                title="Turn on for jobs"
                description="A job that waits turns the machine on. If it wasn't turned off here, only after 10 minutes without an answer: if it is on and just can't be reached, this shuts it down."
                checked={jobs.turnOn}
                disabled={busy}
                onChange={(turnOn) =>
                  void save({ turnOn }, turnOn ? `Jobs can turn on ${agent.name}` : `Jobs no longer turn on ${agent.name}`)
                }
              />
            )}
            {jobs.power && (
              <SettingRow
                title="Turn off afterwards"
                description={`Shuts the machine down 10 minutes after the last job, but only if a job turned it on. It stays on if somebody has logged in or used its power button here since.${
                  jobs.hostData ? "" : " This machine sends no host data, so Driftwatch can't see logins."
                }`}
                checked={jobs.turnOff}
                disabled={busy}
                onChange={(turnOff) =>
                  void save(
                    { turnOff },
                    turnOff ? `${agent.name} is turned off after its jobs` : `${agent.name} stays on after its jobs`,
                  )
                }
              />
            )}
          </Card>
          {jobs.power && jobs.turnOff && <TurnOff all machine={agent.id} name={() => agent.name} />}
          <MachineTest
            machine={agent.id}
            unable={
              jobs.problem
                ? "It can be tested once it is ready for jobs."
                : jobs.worker?.tests
                  ? null
                  : "Its agent or docker-jobs is too old for a test. Update both to this version."
            }
          />
          <LimitFields
            of={limits}
            hint="A job that asks for more is refused. One that doesn't ask gets all CPUs, 80% of the memory and 24 hours, or the limit if that is lower."
          />
          <ErrorNote error={error} />
          <Footnote>
            {jobs.worker && (
              <>
                It has {jobs.worker.cpus} CPUs ({jobs.worker.arch}) and {bytes(jobs.worker.memoryMb * 1024 * 1024)} of memory.{" "}
              </>
            )}
            Jobs come from any image and reach the internet, so only give keys to programs you trust.
          </Footnote>
          <ModalActions>
            {limits.changed ? (
              <>
                <Button
                  type="button"
                  variant="ghost"
                  onClick={() => {
                    limits.reset(jobs.limits);
                    setError(null);
                  }}
                >
                  Discard
                </Button>
                <Button key="save" type="submit" variant="primary" loading={busy}>
                  Save limits
                </Button>
              </>
            ) : (
              <Button key="done" type="button" variant="primary" onClick={onClose}>
                Done
              </Button>
            )}
          </ModalActions>
        </form>
      )}
    </Modal>
  );
}
