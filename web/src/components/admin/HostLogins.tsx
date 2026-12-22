import { useCallback, useEffect, useMemo, useState } from "react";
import { api } from "../../lib/api";
import type { HostLogins as Data } from "../../lib/types";
import { KnownLogins, Logins } from "../HostState";
import { Card, ErrorNote, SectionHeader, Spinner } from "../ui";
import { useMachines } from "./Scope";

export function HostLogins() {
  const [data, setData] = useState<Data | null>(null);
  const [error, setError] = useState<string | null>(null);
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

  if (!data)
    return error ? (
      <ErrorNote error={error} />
    ) : (
      <div className="flex justify-center py-12">
        <Spinner />
      </div>
    );
  return (
    <div className="space-y-10">
      <ErrorNote error={error} />
      <section className="space-y-4">
        <SectionHeader
          title="Approved logins"
          description="These raise no alert. User, key and address must all match, on that machine."
        />
        <Card className="overflow-hidden">
          <KnownLogins known={data.known} machines={names} onChanged={load} />
        </Card>
      </section>
      <section className="space-y-4">
        <SectionHeader
          title="Logins seen"
          description="SSH and console logins on the machines that have a collector. Nothing is approved by itself, and console and password logins always alert."
        />
        <Card className="overflow-hidden">
          <Logins logins={data.logins} machines={names} onChanged={load} />
        </Card>
      </section>
    </div>
  );
}
