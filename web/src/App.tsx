import { Box, Layers, Menu, Server, Unplug } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api, MACHINE_EVENTS_URL, onUnauthorized } from "./lib/api";
import { href, useRoute } from "./lib/router";
import type { AuthStatus, ContainerInfo, Machine } from "./lib/types";
import { Admin } from "./components/admin/Admin";
import { InviteRegister, Login } from "./components/Login";
import { Logo } from "./components/Logo";
import { JobPage, Jobs } from "./components/Jobs";
import { LogViewer } from "./components/LogViewer";
import { MachinePage } from "./components/MachinePage";
import { Overview } from "./components/Overview";
import { Sidebar } from "./components/Sidebar";
import { Button, cx, EmptyState, IconButton, Spinner, Toaster } from "./components/ui";
import { ContainersUsage } from "./components/Usage";

export function App() {
  const route = useRoute();
  const [auth, setAuth] = useState<AuthStatus | null>(null);
  const [authError, setAuthError] = useState<string | null>(null);

  const checkAuth = useCallback(() => {
    api
      .authStatus()
      .then((s) => {
        setAuth(s);
        setAuthError(null);
      })
      .catch((e) => setAuthError(e.message));
  }, []);

  useEffect(checkAuth, [checkAuth]);
  useEffect(() => onUnauthorized(checkAuth), [checkAuth]);

  if (!auth) {
    return (
      <div className="flex h-full items-center justify-center p-6">
        {authError ? (
          <EmptyState icon={<Unplug className="size-5" />} title="Can't reach Driftwatch">
            {authError}
            <div className="mt-5">
              <Button onClick={checkAuth}>Try again</Button>
            </div>
          </EmptyState>
        ) : (
          <Spinner />
        )}
      </div>
    );
  }
  if (route.name === "invite" && !auth.authenticated) {
    return <InviteRegister token={route.token} status={auth} onDone={checkAuth} />;
  }
  if (!auth.authenticated) return <Login status={auth} onSignedIn={checkAuth} />;
  return (
    <Shell
      onLogout={async () => {
        await api.logout().catch(() => {});
        checkAuth();
      }}
    />
  );
}

/**
 * The machine list, live over server-sent events. Updates only replace state
 * when the payload actually changed. The stream closes while the tab is
 * hidden, so the server stops sampling usage nobody looks at.
 */
function useMachines() {
  const [machines, setMachines] = useState<Machine[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const lastJson = useRef("");

  const apply = useCallback((json: string) => {
    if (json !== lastJson.current) {
      lastJson.current = json;
      setMachines(JSON.parse(json) as Machine[]);
    }
    setLoaded(true);
  }, []);

  const refresh = useCallback(async () => {
    setRefreshing(true);
    try {
      apply(JSON.stringify(await api.refreshMachines()));
    } catch {
      /* handled globally */
    } finally {
      setRefreshing(false);
    }
  }, [apply]);

  useEffect(() => {
    let es: EventSource | null = null;
    let retry: ReturnType<typeof setTimeout> | undefined;
    const close = () => {
      es?.close();
      es = null;
      clearTimeout(retry);
    };
    const open = () => {
      close();
      if (document.hidden) return;
      const source = new EventSource(MACHINE_EVENTS_URL);
      es = source;
      source.addEventListener("machines", (e) => apply((e as MessageEvent<string>).data));
      source.onerror = () => {
        // EventSource retries a dropped stream by itself, but gives up on an
        // error status. A plain request then tells a lost session (handled
        // globally) from a server that is away for a moment.
        if (source.readyState !== EventSource.CLOSED) return;
        api
          .machines()
          .then((m) => apply(JSON.stringify(m)))
          .catch(() => {});
        retry = setTimeout(open, 5000);
      };
    };
    const onVis = () => (document.hidden ? close() : open());
    open();
    document.addEventListener("visibilitychange", onVis);
    return () => {
      close();
      document.removeEventListener("visibilitychange", onVis);
    };
  }, [apply]);

  return { machines, loaded, refreshing, refresh };
}

/** Keeps the same array identity while the containers' content is unchanged. */
function useStableContainers(containers: ContainerInfo[]): ContainerInfo[] {
  const key = JSON.stringify(containers);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  return useMemo(() => containers, [key]);
}

function Shell({ onLogout }: { onLogout: () => void }) {
  const route = useRoute();
  const { machines, loaded, refreshing, refresh } = useMachines();
  const [navOpen, setNavOpen] = useState(false);

  // An invite link opened while signed in: nothing to do.
  useEffect(() => {
    if (route.name === "invite") window.location.hash = "#/admin/passkeys";
  }, [route]);

  // Close the mobile drawer on navigation.
  useEffect(() => setNavOpen(false), [route]);

  const m =
    route.name === "machine" || route.name === "container" || route.name === "project"
      ? machines.find((x) => x.id === route.machine)
      : undefined;
  const containers = useStableContainers(
    !m
      ? []
      : route.name === "container"
        ? m.containers.filter((c) => c.name === route.container)
        : route.name === "project"
          ? m.containers.filter((c) => c.project === route.project)
          : [],
  );

  // Names the browser tab after what it shows.
  const place =
    route.name === "container"
      ? route.container
      : route.name === "project"
        ? route.project
        : route.name === "machine"
          ? m?.name
          : route.name === "admin"
            ? "Settings"
            : route.name === "jobs" || route.name === "job"
              ? "Jobs"
              : undefined;
  useEffect(() => {
    document.title = place ? `${place} · Driftwatch` : "Driftwatch";
    return () => {
      document.title = "Driftwatch";
    };
  }, [place]);

  let main: React.ReactNode;
  if (route.name === "container" || route.name === "project") {
    if (!m || containers.length === 0) {
      main = !loaded ? (
        <div className="flex h-full items-center justify-center">
          <Spinner />
        </div>
      ) : (
        <div className="flex h-full items-center justify-center">
          <EmptyState
            icon={route.name === "project" ? <Layers className="size-5" /> : <Box className="size-5" />}
            title={route.name === "project" ? "Project not found" : "Container not found"}
          >
            {m && !m.online
              ? `${m.name} is offline, so its containers can't be shown.`
              : `${route.name === "project" ? route.project : route.container} isn't on ${m?.name ?? "that machine"} anymore.`}
            <div className="mt-5">
              <a href={m ? href({ name: "machine", machine: m.id }) : "#/"} className="text-accent hover:underline">
                {m ? `Go to ${m.name}` : "Go to the overview"}
              </a>
            </div>
          </EmptyState>
        </div>
      );
    } else {
      const title =
        route.name === "project"
          ? route.project
          : (containers[0].project && containers[0].service) || containers[0].name;
      main = (
        <LogViewer
          key={`${m.id}:${route.name}:${route.name === "project" ? route.project : route.container}`}
          machineId={m.id}
          machineName={m.name}
          online={m.online}
          containers={containers}
          title={title}
          project={containers[0].project ?? undefined}
          isProject={route.name === "project"}
          usage={<ContainersUsage m={m} containers={containers} />}
        />
      );
    }
  } else if (route.name === "machine") {
    main = m ? (
      <MachinePage key={m.id} m={m} />
    ) : (
      <div className="flex h-full items-center justify-center">
        {loaded ? (
          <EmptyState icon={<Server className="size-5" />} title="Machine not found">
            It isn't in Driftwatch anymore.
            <div className="mt-5">
              <a href="#/" className="text-accent hover:underline">
                Go to the overview
              </a>
            </div>
          </EmptyState>
        ) : (
          <Spinner />
        )}
      </div>
    );
  } else if (route.name === "jobs") {
    main = <Jobs machines={machines} />;
  } else if (route.name === "job") {
    main = <JobPage key={route.job} id={route.job} machines={machines} />;
  } else if (route.name === "admin") {
    main = <Admin tab={route.tab} onChanged={() => void refresh()} />;
  } else {
    main = <Overview machines={machines} loaded={loaded} />;
  }

  return (
    <div className="flex h-full">
      {navOpen && <div className="fixed inset-0 z-30 animate-fade-in bg-overlay md:hidden" onClick={() => setNavOpen(false)} />}
      <div
        className={cx(
          "fixed inset-y-0 left-0 z-40 transition-transform duration-150 md:static md:translate-x-0",
          navOpen ? "translate-x-0" : "-translate-x-full",
        )}
      >
        <Sidebar
          machines={machines}
          route={route}
          loaded={loaded}
          refreshing={refreshing}
          onRefresh={refresh}
          onLogout={onLogout}
        />
      </div>
      <main className="flex min-w-0 flex-1 flex-col">
        <div className="flex h-12 shrink-0 items-center gap-2 border-b border-line px-3 md:hidden">
          <IconButton label="Open menu" onClick={() => setNavOpen(true)}>
            <Menu className="size-4" />
          </IconButton>
          <a href="#/">
            <Logo />
          </a>
        </div>
        <div className="min-h-0 flex-1">{main}</div>
      </main>
      <Toaster />
    </div>
  );
}
