import { useCallback, useEffect, useMemo, useState } from "react";
import { api } from "../../lib/api";
import type { HostLogins as Data } from "../../lib/types";
import { KnownLogins, Logins } from "../HostState";
import { Card, ErrorNote, Loading, Section, Segmented } from "../ui";
import { useMachines } from "./Scope";

export function HostLogins() {
  const [data, setData] = useState<Data | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [show, setShow] = useState<"all" | "unknown">("all");
  const machines = useMachines();
  const names = useMemo(() => new Map((machines ?? []).map((m) => [m.id, m.name])), [machines]);
  const load = useCallback(() => {
    api
      .hostLogins()
      .then((d) => {
        setData(d);
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, []);
  useEffect(() => {
    load();
    const t = setInterval(() => document.visibilityState === "visible" && load(), 15_000);
    return () => clearInterval(t);
  }, [load]);

  if (!data) return <Loading error={error} onRetry={load} />;
  const unknown = data.logins.filter((l) => !l.known);
  return (
    <div className="space-y-12">
      <ErrorNote error={error} />
      <Section
        title="Recent logins"
        description="Approve the ones you recognize, and an “Unknown login” rule stays quiet about them. Password and console logins can't be approved."
        actions={
          data.logins.length > 0 && (
            <Segmented
              value={show}
              onChange={setShow}
              items={[
                { value: "all", label: `All (${data.logins.length})` },
                { value: "unknown", label: `Not approved (${unknown.length})` },
              ]}
            />
          )
        }
      >
        <Card className="overflow-hidden">
          <Logins
            key={show}
            logins={show === "all" ? data.logins : unknown}
            machines={names}
            onChanged={load}
            empty={
              data.logins.length > 0
                ? { title: "Nothing to review", text: "Every login seen so far is approved." }
                : undefined
            }
          />
        </Card>
      </Section>
      <Section
        title="Approved logins"
        description="A login is only recognized if its user, key and address all match, on that machine."
      >
        <Card className="overflow-hidden">
          <KnownLogins known={data.known} machines={names} onChanged={load} />
        </Card>
      </Section>
    </div>
  );
}
