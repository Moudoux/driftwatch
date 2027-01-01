import { useEffect, useState } from "react";
import { api } from "../../lib/api";
import { bytes } from "../../lib/format";
import type { AgentRow, MachineJobs } from "../../lib/types";
import { Button, Card, ErrorNote, Footnote, Loading, Modal, ModalActions, Note, SettingRow, toast } from "../ui";

const sentence = (s: string) => `${s.charAt(0).toUpperCase()}${s.slice(1)}${/[.!?]$/.test(s) ? "" : "."}`;

/** Whether a machine accepts jobs, and what its agent says about that. The switch works at once. */
export function JobsDialog({ agent, onClose, onSaved }: { agent: AgentRow; onClose: () => void; onSaved: () => void }) {
  const [jobs, setJobs] = useState<MachineJobs | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const load = () => {
    setError(null);
    api
      .machineJobs(agent.id)
      .then(setJobs)
      .catch((e) => setError(e.message));
  };
  useEffect(load, [agent.id]);

  const accept = async (accepts: boolean) => {
    setBusy(true);
    setError(null);
    try {
      await api.acceptJobs(agent.id, accepts);
      setJobs((j) => j && { ...j, accepts });
      toast(accepts ? `${agent.name} accepts jobs` : `${agent.name} no longer accepts jobs`);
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
      onClose={onClose}
      title={`Jobs on ${agent.name}`}
      description="Programs with a job key can run containers on this machine, with their own files."
    >
      {!jobs ? (
        <Loading error={error} onRetry={load} />
      ) : (
        <div className="space-y-4">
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
              onChange={accept}
            />
          </Card>
          <ErrorNote error={error} />
          <Footnote>
            {jobs.worker && (
              <>
                It has {jobs.worker.cpus} CPUs ({jobs.worker.arch}) and {bytes(jobs.worker.memoryMb * 1024 * 1024)} of memory. A job
                can use all CPUs and 80% of the memory, unless it asks for less.{" "}
              </>
            )}
            Jobs come from any image and reach the internet, so only give keys to programs you trust.
          </Footnote>
          <ModalActions>
            <Button variant="primary" onClick={onClose}>
              Done
            </Button>
          </ModalActions>
        </div>
      )}
    </Modal>
  );
}
