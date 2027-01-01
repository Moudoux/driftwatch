import { useEffect, useRef } from "react";

/** Calls `load` now and every `ms`, while the tab is visible and as long as `on`. One call at a time. */
export function usePoll(load: () => Promise<void>, ms: number, on = true) {
  const latest = useRef(load);
  latest.current = load;
  useEffect(() => {
    if (!on) return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let busy = false;
    let closed = false;
    const run = async () => {
      if (busy || document.hidden) return;
      busy = true;
      clearTimeout(timer);
      await latest.current();
      busy = false;
      if (!closed) timer = setTimeout(run, ms);
    };
    // At once when somebody looks again. While hidden, the timer runs out and nothing starts a new one.
    const seen = () => void run();
    seen();
    document.addEventListener("visibilitychange", seen);
    return () => {
      closed = true;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", seen);
    };
  }, [ms, on]);
}
