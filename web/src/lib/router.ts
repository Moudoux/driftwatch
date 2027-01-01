import { useEffect, useState } from "react";

/**
 * Hash routes:
 *   #/                          overview
 *   #/m/<machine>               one machine: its usage and containers
 *   #/m/<machine>/c/<container> one container
 *   #/m/<machine>/p/<project>   every container in a compose project
 *   #/jobs                      the jobs of all machines
 *   #/jobs/<id>                 one job and its log
 *   #/admin/<tab>               admin
 *   #/invite/<token>            register a passkey from an invite link
 */
export type AdminTab = "agents" | "notifications" | "logins" | "mcp" | "jobs" | "passkeys" | "system";
const ADMIN_TABS: AdminTab[] = ["agents", "notifications", "logins", "mcp", "jobs", "passkeys", "system"];

export type Route =
  | { name: "overview" }
  | { name: "machine"; machine: string }
  | { name: "container"; machine: string; container: string }
  | { name: "project"; machine: string; project: string }
  | { name: "jobs" }
  | { name: "job"; job: string }
  | { name: "admin"; tab: AdminTab }
  | { name: "invite"; token: string };

export function parseRoute(hash: string): Route {
  const parts = hash.replace(/^#\/?/, "").split("/").map(decodeURIComponent);
  if (parts[0] === "m" && parts[1] && parts[2] === "c" && parts[3])
    return { name: "container", machine: parts[1], container: parts[3] };
  if (parts[0] === "m" && parts[1] && parts[2] === "p" && parts[3])
    return { name: "project", machine: parts[1], project: parts[3] };
  if (parts[0] === "m" && parts[1] && !parts[2]) return { name: "machine", machine: parts[1] };
  if (parts[0] === "jobs") return parts[1] ? { name: "job", job: parts[1] } : { name: "jobs" };
  if (parts[0] === "admin") {
    const tab = ADMIN_TABS.find((t) => t === parts[1]) ?? "agents";
    return { name: "admin", tab };
  }
  if (parts[0] === "invite" && parts[1]) return { name: "invite", token: parts[1] };
  return { name: "overview" };
}

export function href(route: Route): string {
  const e = encodeURIComponent;
  switch (route.name) {
    case "overview":
      return "#/";
    case "machine":
      return `#/m/${e(route.machine)}`;
    case "container":
      return `#/m/${e(route.machine)}/c/${e(route.container)}`;
    case "project":
      return `#/m/${e(route.machine)}/p/${e(route.project)}`;
    case "jobs":
      return "#/jobs";
    case "job":
      return `#/jobs/${e(route.job)}`;
    case "admin":
      return `#/admin/${route.tab}`;
    case "invite":
      return `#/invite/${e(route.token)}`;
  }
}

export function navigate(route: Route) {
  window.location.hash = href(route);
}

export function useRoute(): Route {
  const [route, setRoute] = useState(() => parseRoute(window.location.hash));
  useEffect(() => {
    const onChange = () => setRoute(parseRoute(window.location.hash));
    window.addEventListener("hashchange", onChange);
    return () => window.removeEventListener("hashchange", onChange);
  }, []);
  return route;
}
