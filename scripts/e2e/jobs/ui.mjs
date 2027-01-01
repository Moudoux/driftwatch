// Clicks through the web UI of jobs with real mouse and keyboard events, and checks what each click did.
// Usage: node ui.mjs <outDir> <sessionFile> <state> [port]
//   state `ready`: after `ui.sh` in the VM.
//   state `old`: after `ui.sh old`, with an agent from before jobs. Only the dialog of the machine is looked at.
//   states `empty` and `jobs`: the Jobs page, after `ui.sh empty` and then `ui.sh jobs`.
//   state `starts`: the Jobs page while a job turns its machine on, together with `power.sh off`.
//   state `stops`: what the web UI says while the machine is turned off after its jobs, together with `power.sh after`.
//   state `takeover`: somebody shuts the machine down before Driftwatch does. Within 10 minutes after `power.sh off`, when nothing switches the VM.
//   states `test`, `broken` and `untested`: the Test button, after `ui.sh empty`, `ui.sh broken` and `ui.sh untested`.
//   state `logins`: logins for private registries and the keys that have them, after `ui.sh empty`.
//   state `containers`: the log viewer with containers, right after `ui.sh containers`.
// Chrome has to run already, with this debugging port, 9377 or CHROME_PORT without it (see README.md). A sandboxed node may not get the variable. It never prints a key.
import fs from "node:fs";

const [outDir, sessionFile, state = "ready", port = process.env.CHROME_PORT ?? 9377] = process.argv.slice(2);
const URL_ = "https://logs.lab:9443";
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// A tab of its own: others may use the same Chrome.
const chrome = `http://127.0.0.1:${port}/json`;
const tab = await (await fetch(`${chrome}/new?about:blank`, { method: "PUT" })).json();
const ws = new WebSocket(tab.webSocketDebuggerUrl);
await new Promise((r) => ws.addEventListener("open", r));
let last = 0;
const pending = new Map();
const problems = [];
ws.addEventListener("message", (m) => {
  const msg = JSON.parse(m.data);
  if (msg.id) return pending.get(msg.id)?.(msg);
  if (msg.method === "Runtime.exceptionThrown") problems.push(msg.params.exceptionDetails.text);
  if (msg.method === "Runtime.consoleAPICalled" && msg.params.type === "error") problems.push("console.error");
});
const send = (method, params = {}) =>
  new Promise((resolve, reject) => {
    const id = ++last;
    pending.set(id, (m) => (m.error ? reject(new Error(`${method}: ${m.error.message}`)) : resolve(m.result)));
    ws.send(JSON.stringify({ id, method, params }));
  });
const js = async (expression) => {
  const r = await send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
  if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
  return r.result.value;
};

let failed = 0;
const check = (what, ok) => {
  console.log(`${ok ? "ok    " : "FAILED"} ${what}`);
  if (!ok) failed++;
};
const until = async (what, expression, ms = 10_000) => {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    if (await js(expression)) return true;
    await sleep(50);
  }
  check(`${what} (waited ${ms / 1000} s)`, false);
  return false;
};

// The innermost element with this text, in the dialog if there is one. `n`: which of several.
await send("Page.enable");
await send("Runtime.enable");
const HELPERS = `
  window.top_ = () => [...document.querySelectorAll('[role=dialog]')].at(-1) ?? document.body;
  window.find = (text, sel = '*', n = 0) => {
    const has = (e) => e.textContent.trim() === text || e.getAttribute('aria-label') === text;
    const all = [...top_().querySelectorAll(sel), ...document.querySelectorAll('[role=menu] ' + sel)]
      .filter((e) => has(e) && e.offsetParent !== null);
    return all.filter((e) => !all.some((x) => x !== e && e.contains(x)))[n];
  };
  window.text = () => top_().innerText;
`;
const at = async (find) => {
  const box = await js(`(() => { const e = ${find}; if (!e) return null; e.scrollIntoView({block: 'nearest'});
    // Of a link over two lines, the first: the middle of both may be beside it.
    const r = e.getClientRects()[0]; return {x: r.x + Math.min(r.width / 2, 200), y: r.y + r.height / 2}; })()`);
  if (!box) throw new Error(`nothing to click: ${find}`);
  return box;
};
const mouse = async (x, y) => {
  for (const type of ["mouseMoved", "mousePressed", "mouseReleased"])
    await send("Input.dispatchMouseEvent", { type, x, y, button: type === "mouseMoved" ? "none" : "left", clickCount: 1 });
  await sleep(150);
};
const clickAt = async (find) => {
  const { x, y } = await at(find);
  await mouse(x, y);
};
const click = (text, sel = "*", n = 0) => clickAt(`find(${JSON.stringify(text)}, ${JSON.stringify(sel)}, ${n})`);
const type = async (text) => {
  await send("Input.insertText", { text });
  await sleep(50);
};
const key = async (k, code, modifiers = 0) => {
  // Without its character, Enter doesn't submit a form.
  const text = k === "Enter" ? { text: "\r" } : {};
  await send("Input.dispatchKeyEvent", { type: "keyDown", key: k, code: k, windowsVirtualKeyCode: code, modifiers, ...text });
  await send("Input.dispatchKeyEvent", { type: "keyUp", key: k, code: k, windowsVirtualKeyCode: code, modifiers });
  await sleep(150);
};
const clear = async () => {
  await send("Input.dispatchKeyEvent", { type: "keyDown", key: "a", code: "KeyA", modifiers: 2, commands: ["selectAll"] });
  await send("Input.dispatchKeyEvent", { type: "keyUp", key: "a", code: "KeyA", modifiers: 2 });
  await key("Backspace", 8);
};
async function done() {
  check(`no errors on the page: ${problems.join("; ") || "none"}`, problems.length === 0);
  ws.close();
  await fetch(`${chrome}/close/${tab.id}`);
  process.exit(failed ? 1 : 0);
}
/** Types into a field of a dialog, in place of what is in it. */
const fill = async (label, text) => {
  await js(`(() => { const all = [...top_().querySelectorAll('input')];
    all.find((i) => i.getAttribute('aria-label') === ${JSON.stringify(label)} || i.labels[0]?.innerText === ${JSON.stringify(label)}).focus(); })()`);
  await clear();
  if (text) await type(text);
};
/** What is in the fields for limits, in their order. */
const limitFields = () =>
  js("[...top_().querySelectorAll('[inputmode=decimal], select[aria-label^=Unit]')].map((i) => i.value).join(' ')");
/** Chooses with the keyboard, as in a list that is closed. */
const unit = async (label, steps) => {
  await js(`top_().querySelector('select[aria-label="${label}"]').focus()`);
  for (let i = 0; i < Math.abs(steps); i++) await (steps > 0 ? key("ArrowDown", 40) : key("ArrowUp", 38));
};
const isOpen = () => js("!!document.querySelector('[role=dialog]')");
const shows = (t) => js(`text().includes(${JSON.stringify(t)})`);
const api = (path) => js(`fetch('/api${path}').then((r) => r.json())`);
const shot = async (name) => {
  await sleep(250);
  const r = await send("Page.captureScreenshot", { format: "png" });
  fs.writeFileSync(`${outDir}/${name}.png`, Buffer.from(r.data, "base64"));
};
const open = async (hash) => {
  await send("Page.navigate", { url: "about:blank" });
  await send("Page.navigate", { url: `${URL_}/#${hash}` });
  await sleep(300);
  await until("the page is there", "document.readyState === 'complete' && document.querySelector('h1, h3') !== null");
  await js(HELPERS);
};
const row = (name) => `[...document.querySelectorAll('li')].find((l) => l.innerText.startsWith(${JSON.stringify(name)}))`;
const menu = async (name, item) => {
  await clickAt(`${row(name)}.querySelector('[aria-haspopup]')`);
  await click(item, "[role=menuitem]");
  await until(`${item} opens`, "!!document.querySelector('[role=dialog]')");
};

await send("Emulation.setDeviceMetricsOverride", { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });
const [name, value] = fs.readFileSync(sessionFile, "utf8").trim().replace(/^Cookie: /, "").split("=");
await send("Network.setCookie", { name, value, url: URL_, path: "/", secure: true, httpOnly: true });

const phone = (on) =>
  send("Emulation.setDeviceMetricsOverride", on
    ? { width: 390, height: 844, deviceScaleFactor: 2, mobile: true }
    : { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });
const dark = (on) =>
  send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: on ? "dark" : "light" }] });
/** In every look: wide and narrow, light and dark. */
const looks = async (name) => {
  for (const [narrow, night] of [[false, false], [false, true], [true, true], [true, false]]) {
    await phone(narrow);
    await dark(night);
    await sleep(200);
    check(`${name}: no sideways scrolling${narrow ? " on a phone" : ""}`, await js("document.documentElement.scrollWidth <= innerWidth"));
    await shot(`${name}${narrow ? "-phone" : ""}${night ? "-dark" : ""}`);
  }
  await phone(false);
  await sleep(300);
};
// The log viewer: what it says it has, and the rows that are there.
const total = () => js("Number(document.querySelector('footer').innerText.match(/^[\\d.,]+/)[0].replace(/\\D/g, ''))");
const LOG = "document.querySelector('.font-mono.overflow-auto')";
const rows = () => js(`[...${LOG}.querySelectorAll('[data-i]')].map((r) => r.innerText.replace(/\\s+/g, ' ').trim())`);
const logShows = (t) => `(${LOG}?.innerText ?? '').includes(${JSON.stringify(t)})`;
const scrollTo = async (where) => {
  await js(`${LOG}.scrollTop = ${where}`);
  await sleep(200);
};
// EventSource can't be read with fetch until it ends, which a stored log does.
const storedLog = (id) =>
  js(`fetch('/api/jobs/${id}/log').then((r) => r.text()).then((t) => t.split('\\n').filter((l) => l.startsWith('data: [')).flatMap((l) => JSON.parse(l.slice(6))))`);

async function emptyPage() {
  await open("/");
  await click("Jobs", "a");
  await until("it says that there are none", "text().includes('No jobs yet')");
  check("the link in the sidebar leads there", (await js("location.hash")) === "#/jobs" && (await js("document.title")) === "Jobs · Driftwatch");
  check("and is marked", await js("find('Jobs', 'nav a').ariaCurrent === 'page' || find('Jobs', 'nav a').getAttribute('aria-current') === 'page'"));
  await looks("jobs-empty");
  await click("job key", "a");
  await until("it leads to the keys", "location.hash === '#/admin/jobs' && text().includes('Address on the LAN')");
}

async function jobsPage() {
  const list = () => api("/jobs");
  await open("/jobs");
  const first = await list();
  const [runs, waits, next, later] = first.open;
  const of = (id) => `document.querySelector('a[href="#/jobs/${id}"]')?.closest('li')`;
  const says = (id, ...texts) => js(`${JSON.stringify(texts)}.every((t) => (${of(id)}?.innerText ?? '').includes(t))`);
  const count = () => js(`document.querySelectorAll('li a[href^="#/jobs/"]').length`);
  const old = (n) => `old${String(n).padStart(29, "0")}`;
  const ended = (is) => first.ended.find(is).id;
  const silent = ended((j) => j.keyName === "lab" && j.outcome.code === 0);
  const cut = ended((j) => j.log?.startCut);
  const timedOut = ended((j) => j.outcome.reason === "timeout");
  check("one runs and three wait", first.open.length === 4 && runs.state === "running" && first.open.slice(1).every((j) => j.state === "queued"));

  // ---- the list ----

  await until("the jobs are listed", `!!${of(runs.id)}`);
  check("what runs", await says(runs.id, "Running", "Worker · lab · running for"));
  check("what waits, and why", (await says(waits.id, "Waiting", "Waits for 1 job before it on Worker")) && (await says(later.id, "Waits for 3 jobs before it on Worker")));
  check("an exit code", await says(cut, "Exit code 3"));
  check("why one failed", await says(timedOut, "Failed", first.ended.find((j) => j.id === timedOut).outcome.message.slice(1)));
  check("one that is done", await says(silent, "Done", "ended"));
  check("only those that aren't over can be cancelled", (await js(`document.querySelectorAll('li button').length`)) === 4);
  const all = JSON.stringify(first) + (await js("document.documentElement.innerHTML"));
  check("no arguments, here or in the answer", !["sleep 900", "while :", "seq -f"].some((a) => all.includes(a)));
  check("one page of those that ended", (await count()) === 54);
  await looks("jobs");
  await click("Show more", "button");
  await until("the rest is there", `document.querySelectorAll('li a[href^="#/jobs/"]').length === 67`);
  check("there is no more", !(await js("!!find('Show more', 'button')")));
  await sleep(3500);
  check("it stays when the list is loaded again", (await count()) === 67);
  const asked = () => js("performance.getEntriesByType('resource').filter((r) => r.name.endsWith('/api/jobs')).length");
  const hide = (hidden) => js(`Object.defineProperty(document, 'hidden', {value: ${hidden}, configurable: true}); document.dispatchEvent(new Event('visibilitychange'))`);
  await hide(true);
  await sleep(300);
  const before = await asked();
  await sleep(4000);
  check("a hidden tab asks for nothing", (await asked()) === before);
  await hide(false);
  await sleep(500);
  check("and at once when it is seen again", (await asked()) === before + 1);

  // ---- a job that runs ----

  await clickAt(`${of(runs.id)}.querySelector('a')`);
  await until("its log comes", logShows("tick"));
  const had = await total();
  await until("and goes on", `Number(document.querySelector('footer').innerText.match(/^[\\d.,]+/)[0].replace(/\\D/g, '')) > ${had + 3}`);
  check("it is live", (await shows("Live")) && (await shows("Running")) && (await shows("Following new lines")));
  check("nothing in it but its lines", (await rows()).every((r) => /tick \d+$/.test(r)));
  check("the settings are closed", !(await shows("Scratch folders")));
  await click("Details", "button");
  check("and can be opened", await js("['Scratch folders', '/scratch', '/data', 'None', '1d', 'localhost/lab:1'].every((t) => text().includes(t))"));
  check("what it got by the machine's limits", await js("/CPUs\\n2\\n/.test(text()) && text().includes('1.0 GB')"));
  await looks("job-runs");
  await click("Details", "button");
  await click("Pause", "button");
  const still = await total();
  await sleep(1000);
  check("Pause stops it", (await total()) === still);
  await click("Resume", "button");

  // ---- logs of jobs that are over ----

  await open(`/jobs/${cut}`);
  await until("the end is there", logShows("last"));
  await sleep(500);
  const stored = await storedLog(cut);
  check(`all ${stored.length} events of a log that was cut`, stored[0].state === "startCut" && (await total()) === stored.length);
  const [job, { worker: has }] = [await api(`/jobs/${cut}`), await api("/machines/worker/jobs")];
  check(`what it got without a limit: ${job.cpus} CPUs, ${job.memoryMb} MB`, job.cpus === has.cpus && job.memoryMb === Math.floor((has.memoryMb * 8) / 10) && job.timeout === 86400);
  check("it is at its end", (await rows()).at(-1).endsWith(" last"));
  check("nothing says that it is live or can be paused", !(await shows("Live")) && !(await js("!!find('Pause', 'button')")) && !(await shows("Load last")));
  await shot("job-cut-end");
  await scrollTo(0);
  check("its first row says that the start is cut off", (await rows())[0].startsWith("The start is cut off, over 1 MiB"));
  check("then its first line", (await rows())[1].endsWith(` ${stored[1].m}`));
  await click("Details", "button");
  check("the details say so too", await js("/1\\.0 MB, the start is cut off/.test(text())"));
  await looks("job-cut");
  await click("Details", "button");
  await click("stderr", "button");
  await until("only stderr", "text().includes(' shown')");
  check("the notice stays with a filter", (await rows())[0].startsWith("The start is cut off"));

  await open(`/jobs/${timedOut}`);
  await until("the log of one that failed", logShows("something is wrong"));
  check("with both streams, and why it failed", (await js(logShows("working"))) && (await shows("Failed")));
  await click("Details", "button");
  check("what it asked for", await js("/CPUs\\n1\\.5\\n/.test(text()) && text().includes('512 MB') && /May run for\\n2s/.test(text())"));
  await shot("job-failed");
  await click("Details", "button");
  await open(`/jobs/${old(1)}`);
  await until("one whose end is missing", logShows("The end of the log is missing"));
  check("after its last line", (await rows()).length === 2 && (await rows())[0].endsWith("the only line"));
  await shot("job-end-missing");
  await open(`/jobs/${old(2)}`);
  await until("one that had to make room", "text().includes('No log is stored: it had to make room for newer ones.')");
  await open(`/jobs/${old(3)}`);
  await until("one whose machine was away", "text().includes('No log is stored: its machine was away.')");
  await click("Details", "button");
  check("it may follow", (await shows("It follows if the machine comes back")) && (await shows("Something may be.")));
  await shot("job-machine-lost");
  await click("Details", "button");
  await open(`/jobs/${silent}`);
  await until("one that said nothing", "text().includes('It printed nothing.')");
  await shot("job-silent");
  await open("/jobs/0123456789abcdef");
  await until("one that isn't there", "text().includes('Job not found')");

  // ---- cancel ----

  await open(`/jobs/${waits.id}`);
  await until("one that waits has no log yet", "text().includes('There is no log until the job starts.')");
  check("and isn't live", (await shows("Waits for 1 job before it on Worker")) && !(await shows("Live")));
  await click("Details", "button");
  check("nobody knows yet what it gets", await js("text().split('Decided when it starts').length === 4"));
  await shot("job-waits");
  await click("Details", "button");
  await click("Cancel", "button");
  check("it asks first", (await shows("Cancel this job?")) && (await shows("It hasn't started yet.")));
  await click("Cancel this job?");
  await shot("cancel");
  await click("Keep it", "button");
  const isOpenJob = async (id) => (await list()).open.some((j) => j.id === id && !j.ending);
  check("Keep it keeps it", !(await isOpen()) && (await isOpenJob(waits.id)));
  await click("Cancel", "button");
  await key("Escape", 27);
  check("so does Escape", !(await isOpen()) && (await isOpenJob(waits.id)));
  await click("Cancel", "button");
  await click("Cancel job", "button");
  await until("it is cancelled", "text().includes('Cancelled in the web UI')");
  await until("and has no log", "text().includes('No log is stored: the job never started.')");
  check("the button is gone", !(await js("!!find('Cancel', 'button')")));
  await shot("job-cancelled");

  // The next one is looked at while the one before it is cancelled: it starts, speaks and ends.
  await open(`/jobs/${next.id}`);
  await until("the next one waits", "text().includes('Waits for 1 job before it on Worker')");
  await js(`fetch('/api/jobs/${runs.id}/cancel', {method: 'POST'}).then((r) => r.status)`);
  await until("it starts by itself", logShows("first"), 20_000);
  await until("and is live", "text().includes('Live') && text().includes('Running')");
  await until("its last line comes", logShows("last"), 15_000);
  await until("then it is over", `${logShows("The job is over")} && text().includes('Done')`, 15_000);
  check("in this order", (await rows()).map((r) => r.replace(/^[\d:.]+ | [\d:]+$/g, "")).join("|") === "first|last|The container has ended|The job is over");
  await shot("job-ended");
  await click("Load the stored log", "button");
  await until("what is stored has only its lines", "document.querySelectorAll('[data-i]').length === 2");

  // The last one runs now, and is cancelled from the list.
  await open("/jobs");
  await until("the last one runs", `(${of(later.id)}?.innerText ?? '').includes('Running')`, 20_000);
  check("the one before is listed as cancelled", await says(runs.id, "Cancelled", "Cancelled in the web UI"));
  await clickAt(`${of(later.id)}.querySelector('button')`);
  check("a click on Cancel doesn't open the job", (await js("location.hash")) === "#/jobs" && (await shows("It is stopped at once.")));
  await phone(true);
  await shot("cancel-phone");
  await phone(false);
  await click("Cancel job", "button");
  await until("it has ended", "text().includes('No job waits or runs.')", 15_000);
  check("nothing is left", (await list()).open.length === 0 && (await says(later.id, "Cancelled")));
}

async function startingMachine() {
  await open("/jobs");
  await until("a job waits until the machine is off", "text().includes('The machine is shutting down, and is turned on after that')", 90_000);
  const [job] = (await api("/jobs")).open;
  check("it waits", job.state === "queued" && (await shows("Waiting")));
  await looks("jobs-stopping");
  await until("the machine starts", "text().includes('Starting the machine')", 90_000);
  check("and who started it", await shows("Turned on for a job"));
  await shot("jobs-starting");
  // Not loaded again: Driftwatch restarts about now.
  await clickAt(`document.querySelector('a[href="#/jobs/${job.id}"]')`);
  await until("so does the job's page", "text().includes('Starting the machine') && text().includes('Turned on for a job')");
  await shot("job-starting");
  await phone(true);
  await dark(true);
  await shot("job-starting-phone-dark");
  await phone(false);
  await dark(false);
  await until("it runs and ends", logShows("it works"), 90_000);
  await until("well", "text().includes('Done')", 20_000);
}

async function stoppingMachine() {
  const SOON = "/Worker is turned off in (\\d+ minutes|a minute|a moment), since a job turned it on/.test(text())";
  await open("/jobs");
  await until("the Jobs page says when", SOON, 240_000);
  const [plan] = await api("/jobs/turn-off");
  const minutes = (plan.at - Date.now() / 1000) / 60;
  check(`in ${minutes.toFixed(1)} minutes`, plan.ours && plan.staysOn === null && minutes > 5 && minutes <= 10.1);
  await looks("jobs-stops");
  await open("/m/worker");
  await until("so does the machine's page", SOON);
  await looks("machine-stops");
  await open("/admin/agents");
  await menu("Worker", "Jobs");
  await until("and the dialog", SOON);
  check("all three switches are on", (await js("[...top_().querySelectorAll('[role=switch]')].map((s) => s.getAttribute('aria-checked')).join()")) === "true,true,true");
  await looks("dialog-stops");
  // Driftwatch restarts meanwhile. The page isn't loaded again.
  await open("/m/worker");
  await until("it shuts down", "text().includes('Shutting down')", 800_000);
  check("which is all that is said then", !(await js(SOON)));
  await shot("machine-stopping");
  await open("/jobs");
  await until("the next job waits for that", "text().includes('The machine is shutting down, and is turned on after that')", 60_000);
  await shot("jobs-stopping-late");
}

async function takeover() {
  const SOON = "text().includes('since a job turned it on')";
  const change = (turnOff) =>
    js(`fetch('/api/machines/worker/jobs', {method: 'PUT', headers: {'Content-Type': 'application/json'}, body: '{"turnOff": ${turnOff}}'}).then((r) => r.ok)`);
  await open("/m/worker");
  check("the switch is turned on", await change(true));
  await until("the machine's page says when", SOON);
  await click("Shut down", "button");
  await until("it asks first", "text().includes('Shut down Worker?')");
  await click("Shut down", "button");
  await until("it shuts down", "document.body.innerText.includes('Shutting down')");
  check("which is all that is said then", !(await js("document.body.innerText.includes('since a job turned it on')")));
  await shot("takeover");
  check("the machine isn't the jobs' any more", !(await api("/jobs/turn-off")).some((p) => p.ours));
  check("the switch is turned off", await change(false));
}

async function containerLogs() {
  await open("/m/worker/c/lab-brief");
  await until("a container's log", logShows("hello"), 20_000);
  check("live, without its first state", (await shows("Live")) && (await rows()).length === 1);
  // The viewer says so, unless the list of machines was faster: then the page says that there is no such container.
  const gone = "Stream ended: the container no longer exists";
  await until("it says when the container is gone", `${logShows(gone)} || text().includes('Container not found')`, 45_000);
  if (await js(logShows(gone))) {
    const end = (await rows()).map((r) => r.replace(/^[\d:.]+ | [\d:]+$/g, ""));
    check(`the last rows: ${end.join("|")}`, end[0] === "hello" && end[1] === "bye" && end.at(-1) === gone);
  } else console.log("       the list was faster");
  await shot("container-gone");

  await open("/m/worker/c/lab-ticks");
  await until("one that goes on", logShows("ticks"));
  await until("it stops", "/Container (stopped|restarting)/.test(text())", 20_000);
  await until("and starts again", logShows("Container started"), 20_000);
  check("nothing about jobs", !(await shows("The job")) && (await shows("Load last")) && (await js("!!find('Pause', 'button')")));
  console.log(`       ${[...new Set((await rows()).filter((r) => r.startsWith("Container")).map((r) => r.replace(/ [\d:]+$/, "")))].join("|")}`);
  await shot("container");
  await open("/m/worker/p/lab-demo");
  await until("two together", `${logShows("ticks")} && ${logShows("tocks")}`);
  await until("with their names in the notices", "/(ticks|tocks): Container (stopped|restarting|started)/.test(text())", 20_000);
  check("how many", await shows("2 containers"));
  await click("tocks", "button");
  await sleep(300);
  check("one can be hidden", (await shows(" shown")) && !(await rows()).some((r) => / tocks \d+$/.test(r)));
  await shot("project");
}

async function testButton() {
  const report = () => api("/machines/worker/jobs/test");
  const dialog = async () => {
    await open("/admin/agents");
    await until("the agent is listed", `!!${row("Worker")}`);
    await menu("Worker", "Jobs");
    await until("the Test button is there", "!!find('Test', 'h3')");
  };
  const shown = () => js("Object.fromEntries([...top_().querySelectorAll('dl > div')].map((d) => d.innerText.split('\\n').filter(Boolean)))");
  const over = "!!find('Test again', 'button') && !find('Test again', 'button').disabled";
  await dialog();

  if (state === "untested") {
    check("it can't be pressed", await js("find('Test', 'button').disabled"));
    check("and says why", await shows("Its agent or docker-jobs is too old for a test. Update both to this version."));
    await looks("test-untested");
    return;
  }
  check("there is no result yet", (await report()) === null && !(await shows("Tested")) && !(await js("!!top_().querySelector('dl')")));
  if (state === "test") await looks("test-before");
  await click("Test", "button");
  if (state === "broken") {
    await until("it fails", over, 20_000);
    const { failed } = await report();
    check(`it says which part: ${failed.message}`, failed.part === "mount" && (await shows("The machine couldn't mount the files")) && (await shows("couldn't mount the files: ")));
    check("and only what it knew by then", Object.keys(await shown()).join() === "LAN address,Response time" && (await shows("Tested just now.")));
    await looks("test-failed");
    return;
  }
  await until("it runs", "!!find('Testing', 'button') && find('Testing', 'button').disabled");
  check("it says that it takes a moment", await shows("It takes a few seconds."));
  await shot("test-runs");
  await until("it is over", over, 30_000);
  const [is, says] = [await report(), await shown()];
  check(`it worked: ${JSON.stringify(says)}`, is.failed === null && !is.running);
  check("the address", says["LAN address"] === is.lan && is.lan === (await api("/jobs/lan")).address);
  check("the numbers", ["Response time", "Read", "Write", "Small files read", "Small files written"].every((k, n) => says[k].endsWith([" ms", "B/s", "B/s", "/s", "/s"][n])));
  await looks("test-done");

  // Another browser would see the same, and so does this one when it comes back.
  await click("Done", "button");
  await dialog();
  await until("the last result is still there", "!!top_().querySelector('dl')");
  check("the same one", JSON.stringify(await shown()) === JSON.stringify(says));
  // Somebody else has started one.
  await js("fetch('/api/machines/worker/jobs/test', {method: 'POST'}).then((r) => r.status)");
  await click("Test again", "button");
  await until("a second one is refused", "text().includes('A test runs already.')");
  await until("but the first one is shown", over, 30_000);
  check("it is another result", (await report()).startedAt > is.startedAt && (await report()).failed === null);
  // On a phone, with the limits below it.
  await phone(true);
  await click("Test again", "button");
  await until("it runs on a phone", "!!find('Testing', 'button')");
  await shot("test-runs-phone");
  await until("and ends", over, 30_000);
  check("the error of before is gone", !(await shows("A test runs already")));
  await phone(false);

  const jobs = await api("/jobs");
  check("none of them is a job", jobs.open.length === 0 && jobs.ended.length === 0);
  check("nor counts for a key", (await api("/jobs/keys")).keys.every((k) => k.jobs === 0));
  await open("/jobs");
  await until("the Jobs page knows nothing of them", "text().includes('No jobs yet')");
}

async function loginsPage() {
  const SCOPE = "ghcr.io/made-up";
  const [USER, TOKEN, NEXT] = ["some-user", "a made-up token", "another made-up token"];
  const list = async () => (await api("/jobs/logins")).logins;
  const keys = async () => (await api("/jobs/keys")).keys;
  const box = "top_().querySelector('input[type=checkbox]')";
  // Everything that the browser was ever sent, as far as the page can say, and what it shows.
  const nowhere = async (what) => {
    const all = JSON.stringify([await api("/jobs/logins"), await api("/jobs/keys")]) + (await js("document.documentElement.innerHTML"));
    check(`${what}: neither the token nor the user name is on the page or in an answer`, ![USER, TOKEN, NEXT].some((t) => all.includes(t)));
  };
  const section = () => js("[...document.querySelectorAll('section')].find((s) => s.innerText.startsWith('Registry logins')).scrollIntoView()");

  await open("/admin/jobs");
  await until("the section is there", "text().includes('No logins yet')");
  await click("New key", "button");
  await until("a new key opens", "!!document.querySelector('[role=dialog]')");
  check("without a login, a key has nothing to choose", !(await shows("Registry logins")));
  await key("Escape", 27);
  await section();
  await looks("logins-empty");

  await click("Add login", "button");
  await until("the dialog opens", "!!document.querySelector('[role=dialog]')");
  check("it can't be saved while it is empty", await js("find('Add login', 'button').disabled"));
  await looks("login-new");
  await fill("Registry and path", "ghcr.io");
  await fill("User name", USER);
  await fill("Token", TOKEN);
  check("the token isn't readable", await js("top_().querySelectorAll('input[type=password]').length === 1"));
  await click("Add login", "button");
  await until("a registry without a path is refused", "text().includes('give the registry and a path')");
  check("and nothing was stored", (await list()).length === 0);
  await shot("login-refused");
  await mouse(5, 5);
  check("a click beside it keeps what was typed", await isOpen());
  await fill("Registry and path", "ghcr.io/Made-Up/");
  await key("Enter", 13);
  await until("it is saved", "!document.querySelector('[role=dialog]') && text().includes('No key may use it')");
  const [login] = await list();
  check(`as it counts: ${login.scope}`, login.scope === SCOPE && !!(await js(`!!${row(SCOPE)}`)));
  await nowhere("added");

  await click("Add login", "button");
  await fill("Registry and path", SCOPE);
  await fill("User name", USER);
  await fill("Token", TOKEN);
  await click("Add login", "button");
  await until("a second one for the same path is refused", "text().includes('already; replace that one')");
  await click("Cancel", "button");
  check("Cancel closes it", !(await isOpen()) && (await list()).length === 1);

  // ---- a key with it ----

  await click("New key", "button");
  await until("there is something to choose now", "text().includes('Registry logins')");
  check("nothing is chosen by itself", !(await js(`${box}.checked`)));
  await fill("Name", "With a login");
  await click(SCOPE, "label span");
  check("a click on the path chooses it", await js(`${box}.checked`));
  await looks("key-with-login");
  await click("Create key", "button");
  await until("the key is made", "text().includes('Your new key')");
  await click("Done", "button");
  const made = async () => (await keys()).find((k) => k.name === "With a login");
  check("it has the login", JSON.stringify((await made()).permissions.logins) === `[${login.id}]`);
  await until("the key says so", `${row("With a login")}.innerText.includes('Private images from ${SCOPE}')`);
  await until("and the login", `${row(SCOPE)}.innerText.includes('1 key may use it')`);
  check("other keys don't", (await keys()).filter((k) => k.permissions.logins).length === 1);
  await section();
  await looks("logins");

  await menu("With a login", "Edit");
  check("it is ticked in the dialog, which says what waiting jobs need", (await js(`${box}.checked`)) && (await shows("those that still wait need the registry login")));
  await click(SCOPE, "label span");
  await click("Save changes", "button");
  await until("it is taken away", `!${row("With a login")}.innerText.includes('Private images')`);
  check("also on the server", !(await made()).permissions.logins && (await list())[0].keys === 0);
  await menu("With a login", "Edit");
  await click(SCOPE, "label span");
  await click("Save changes", "button");
  await until("and given back", `${row("With a login")}.innerText.includes('Private images from ${SCOPE}')`);

  // ---- replace and delete ----

  await sleep(1100); // the times are in seconds
  await menu(SCOPE, "Replace");
  check("nothing of the old one is there", await js("[...top_().querySelectorAll('input')].every((i) => i.value === '')"));
  check("and its path can't be changed", !(await shows("Registry and path")));
  await fill("User name", USER);
  await fill("Token", NEXT);
  await shot("login-replace");
  await click("Replace login", "button");
  await until("it is replaced", `${row(SCOPE)}.innerText.includes('Replaced')`);
  check("its key keeps it", (await list())[0].id === login.id && (await list())[0].keys === 1);
  await nowhere("replaced");

  await menu(SCOPE, "Delete");
  check("it says what that opens", (await shows("1 key will lose it")) && (await shows("every key can run those that are still on its machines")));
  await looks("login-delete");
  await click("Cancel", "button");
  check("Cancel keeps it", !(await isOpen()) && (await list()).length === 1);
  await menu(SCOPE, "Delete");
  await click("Delete login", "button");
  await until("it is gone", "!document.querySelector('[role=dialog]') && text().includes('No logins yet')");
  check("also from its key", !(await made()).permissions.logins && !(await js(`${row("With a login")}.innerText.includes('Private images')`)));
}

if (state === "logins") {
  await loginsPage();
  await done();
}

if (["test", "broken", "untested"].includes(state)) {
  await testButton();
  await done();
}

if (["empty", "jobs", "starts", "stops", "takeover", "containers"].includes(state)) {
  await { empty: emptyPage, jobs: jobsPage, starts: startingMachine, stops: stoppingMachine, takeover, containers: containerLogs }[state]();
  await done();
}

// ---- the machine ----

await open("/admin/agents");
await until("the agent is listed", `!!${row("Worker")}`);
const accepts = async () => (await api("/machines/worker/jobs")).accepts;

if (state === "old") {
  // Not what the last poll said of the agent before it: the released one is asked now.
  await until("it is online", "fetch('/api/machines/refresh', {method: 'POST'}).then((r) => r.json()).then((l) => l.find((m) => m.id === 'worker').online)", 30_000);
  const old = (await api("/machines")).find((m) => m.id === "worker");
  check(`its containers are listed (version ${old.info.version})`, old.containers.some((c) => c.name === "lab-agent"));
  await menu("Worker", "Jobs");
  await until("the problem shows", "text().includes('Not ready for jobs')");
  check("it says why", await shows("DRIFTWATCH_JOBS_DOCKER isn't set, or it is too old."));
  check("it can't be tested", (await js("find('Test', 'button').disabled")) && (await shows("It can be tested once it is ready for jobs.")));
  await shot("machine-old");
  await click("Done");
  check("Done closes it", !(await isOpen()));
} else {
  check("the list says that it accepts jobs", await js(`${row("Worker")}.innerText.includes('Accepts jobs')`));
  await menu("Worker", "Jobs");
  await until("the switch is there", "!!document.querySelector('[role=dialog] [role=switch]')");
  const on = () => js("document.querySelector('[role=dialog] [role=switch]').getAttribute('aria-checked') === 'true'");
  check("it is on, and there is no problem", (await on()) && !(await shows("Not ready")));
  check("nothing about turning it on or off, without power control", !(await shows("Turn on for jobs")) && !(await shows("Turn off afterwards")));
  await shot("machine");
  await click("Jobs on Worker");
  check("a click on the title changes nothing", (await on()) && (await accepts()));
  await clickAt("document.querySelector('[role=dialog] [role=switch]')");
  await sleep(400);
  check("the switch turns it off, also on the server", !(await on()) && !(await accepts()) && (await isOpen()));
  await click("Accept jobs", "span");
  await sleep(400);
  check("a click on its text turns it on", (await on()) && (await accepts()) && (await isOpen()));

  await click("Test", "button");
  await until("no test beside a job", "text().includes('A job waits or runs on this machine, and a test would get in its way.')");
  check("it says nothing else", (await api("/machines/worker/jobs/test")) === null && (await js("!find('Test', 'button').disabled")));
  await shot("test-refused");

  // ---- its limits ----

  const limits = async () => JSON.stringify((await api("/machines/worker/jobs")).limits);
  const has = (text) => js(`!!find(${JSON.stringify(text)}, 'button')`);
  check("no limits at first", (await limitFields()) === "  GB  hours" && (await has("Done")) && !(await has("Save limits")));
  await fill("CPUs", "1.5");
  check("now there is something to save", (await has("Save limits")) && !(await has("Done")));
  await fill("Memory", "512");
  await unit("Unit of memory", -1);
  await fill("Run time", "2");
  check("the fields", (await limitFields()) === "1.5 512 MB 2 hours");
  await clickAt("document.querySelector('[role=dialog] [role=switch]')");
  await sleep(400);
  check("the switch leaves them alone", !(await accepts()) && (await limitFields()) === "1.5 512 MB 2 hours" && (await limits()) === "{}");
  await mouse(20, 450);
  check("a click beside it doesn't lose them", await isOpen());
  await looks("machine-limits");
  await click("Save limits", "button");
  await until("they are saved", "!!find('Done', 'button')");
  const all = '{"cpus":1.5,"memoryMb":512,"timeout":7200}';
  check("also on the server", (await limits()) === all && !(await accepts()));
  await clickAt("document.querySelector('[role=dialog] [role=switch]')");
  await sleep(400);
  check("the switch keeps them", (await accepts()) && (await limits()) === all);
  for (const [field, bad, says] of [
    ["CPUs", "two", "CPUs have to be a number"],
    ["CPUs", "0", "CPUs have to be a number"],
    ["Memory", "5", "at least 6 MB"],
    ["Run time", "-1", "The run time has to be a number"],
  ]) {
    await fill(field, bad);
    await key("Enter", 13);
    check(`${field}: ${bad} is refused`, (await shows(says)) && (await limits()) === all);
    if (bad === "two") await shot("machine-limits-wrong");
    await click("Discard", "button");
    check("Discard brings back what was saved", (await limitFields()) === "1.5 512 MB 2 hours" && !(await shows(says)) && (await has("Done")));
  }
  await fill("Memory", "1.5");
  await unit("Unit of memory", 1);
  await fill("CPUs", "");
  await key("Enter", 13);
  await until("Enter saves too", "!!find('Done', 'button')");
  check("an empty field is no limit", (await limits()) === '{"memoryMb":1536,"timeout":7200}' && (await limitFields()) === " 1.5 GB 2 hours");
  await click("Done", "button");
  check("Done closes it", !(await isOpen()));
  await menu("Worker", "Jobs");
  await until("they are there when it opens again", "top_().querySelectorAll('[inputmode=decimal]').length === 3");
  check("as they were", (await limitFields()) === " 1.5 GB 2 hours");
  await key("Escape", 27);
  check("Escape closes it", !(await isOpen()));

  // ---- turning it on ----

  // `ui.sh` has put a power button into the database. A change to the machine makes Driftwatch read it.
  const settings = () => api("/machines/worker/jobs");
  check("refused without power control", !(await settings()).power && (await js("fetch('/api/machines/worker/jobs', {method: 'PUT', headers: {'Content-Type': 'application/json'}, body: '{\"turnOn\": true}'}).then((r) => r.status)")) === 400);
  const { agent } = (await api("/agents")).find((a) => a.agent.id === "worker");
  await js(`fetch('/api/agents/worker', {method: 'PATCH', headers: {'Content-Type': 'application/json'}, body: ${JSON.stringify(JSON.stringify({ name: agent.name, address: agent.address, port: agent.port }))}}).then((r) => r.ok)`);
  await menu("Worker", "Jobs");
  await until("there are two more switches", "top_().querySelectorAll('[role=switch]').length === 3");
  const switches = () => js("[...top_().querySelectorAll('[role=switch]')].map((s) => s.getAttribute('aria-checked')).join()");
  check("it is off at first", (await shows("Turn on for jobs")) && (await switches()) === "true,false,false" && (await settings()).turnOn === false);
  await fill("CPUs", "3");
  await click("Turn on for jobs", "span");
  await sleep(400);
  check("a click on its text turns it on, and only it", (await switches()) === "true,true,false" && (await settings()).turnOn === true && (await settings()).accepts);
  check("what is typed stays", (await limitFields()) === "3 1.5 GB 2 hours" && (await limits()) === '{"memoryMb":1536,"timeout":7200}');
  await click("Discard", "button");
  await looks("machine-power");
  await clickAt("top_().querySelectorAll('[role=switch]')[0]");
  await sleep(400);
  check("the other switch leaves it alone", (await switches()) === "false,true,false" && (await settings()).turnOn === true);
  await clickAt("top_().querySelectorAll('[role=switch]')[0]");
  await sleep(400);
  await clickAt("top_().querySelectorAll('[role=switch]')[1]");
  await sleep(400);
  check("and off again", (await switches()) === "true,false,false" && (await settings()).turnOn === false);

  // ---- turning it off ----

  check("turning off is off at first", (await shows("Turn off afterwards")) && (await settings()).turnOff === false);
  check("it says that it can't see logins", (await shows("so Driftwatch can't see logins")) && !(await settings()).hostData);
  await click("Turn off afterwards", "span");
  await sleep(400);
  check("a click on its text turns it on, and only it", (await switches()) === "true,false,true" && (await settings()).turnOff && !(await settings()).turnOn);
  check("nothing is planned while a job runs", (await api("/jobs/turn-off")).length === 0 && !(await shows("stays on:")));
  await click("Turn on for jobs", "span");
  await sleep(400);
  check("both together", (await switches()) === "true,true,true" && (await settings()).turnOff && (await settings()).turnOn);
  await looks("machine-power-both");
  for (const n of [1, 2]) {
    await clickAt(`top_().querySelectorAll('[role=switch]')[${n}]`);
    await sleep(400);
  }
  check("and both off again", (await switches()) === "true,false,false" && !(await settings()).turnOff && !(await settings()).turnOn);
  await click("Done", "button");

  // ---- keys ----

  await open("/admin/jobs");
  await until("the key is listed", `!!${row("lab")}`);
  const before = (await api("/jobs/keys")).keys.length;
  await click("New key", "button");
  check("the name has the focus", await js("document.activeElement.placeholder === 'Video converter'"));
  check("no key without a name", await js("find('Create key', 'button').disabled"));
  await type("A test");
  for (const t of ["Name", "Which program or computer uses it.", "Expires in", "Machines"]) {
    await click(t);
    if (await js("document.activeElement.tagName === 'SELECT'")) await key("Escape", 27);
    if (!(await isOpen())) break;
  }
  check("clicks on labels and hints change nothing", (await isOpen()) && (await js("find('All machines', 'button').ariaPressed === 'true'")));
  await mouse(20, 450);
  check("a click beside it doesn't lose what was typed", await isOpen());
  await click("Selected", "button");
  const boxes = () => js("[...document.querySelectorAll('[role=dialog] input[type=checkbox]')].map((b) => b.parentElement.innerText.trim() + b.checked)");
  check("only machines with an agent", JSON.stringify(await boxes()) === '["Workerfalse"]');
  await click("Create key", "button");
  check("at least one machine", (await shows("Select at least one machine")) && (await isOpen()));
  await click("Worker");
  check("a click on its name ticks it", JSON.stringify(await boxes()) === '["Workertrue"]');
  check("no limits, and 20 jobs at once", (await limitFields()) === "  GB  hours" && (await js("find('Jobs at once', 'label').control.value")) === "20");
  await fill("CPUs", "x");
  await click("Create key", "button");
  check("a limit has to be a number", (await shows("CPUs have to be a number")) && (await isOpen()));
  await fill("CPUs", "2");
  await fill("Run time", "3");
  await unit("Unit of run time", 1);
  for (const bad of ["0", "201", "2.5", "x"]) {
    await fill("Jobs at once", bad);
    await click("Create key", "button");
    check(`${bad} jobs at once are refused`, (await shows("between 1 and 200 jobs at once")) && (await isOpen()));
  }
  await fill("Jobs at once", "3");
  check("the error goes once something is typed", !(await shows("between 1 and 200 jobs at once")));
  await looks("new-key");
  await click("Create key", "button");
  await until("the key is shown", "text().includes('Your new key')");
  const token = await js("[...document.querySelectorAll('[role=dialog] pre')][0].innerText.trim()");
  check("it is a job key", token.startsWith("dwjob_"));
  const rest = await js("(() => { const d = top_().cloneNode(true); d.querySelector('pre').remove(); return d.innerText; })()");
  check("nothing else has the key in it", !rest.includes(token) && rest.includes("dw login"));
  check("it has the LAN address", !(await shows("no address on your LAN")));
  await js("document.querySelector('[role=dialog] pre').style.filter = 'blur(6px)'");
  await shot("created");
  await mouse(20, 450);
  check("a click beside it doesn't close it", await isOpen());
  await click("Done", "button");
  await until("it is listed", `!!${row("A test")}`);
  let keys = (await api("/jobs/keys")).keys;
  const made = keys.find((k) => k.name === "A test");
  check("one more key, for this machine", keys.length === before + 1 && made.permissions.machines.join() === "worker");
  const allowed = (k) => JSON.stringify([k.permissions.limits, k.permissions.maxOpen]);
  check("with its limits", allowed(made) === '[{"cpus":2,"timeout":259200},3]');
  check("which are in the list", await js(`${row("A test")}.innerText.includes('Worker · at most 2 CPUs, 3d · 3 jobs at once')`));
  check("the key is nowhere on the page", !(await js(`document.documentElement.innerHTML.includes(${JSON.stringify(token)})`)));

  await clickAt(`${row("A test")}.querySelector('button')`);
  check("a click on the row edits it", await shows("Edit “A test”"));
  check("its machine is ticked, the expiry fixed", JSON.stringify(await boxes()) === '["Workertrue"]' && !(await shows("Expires in")));
  check("so are its limits", (await limitFields()) === "2  GB 3 days");
  await clickAt("document.querySelector('[role=dialog] input')");
  await clear();
  await type("Renamed");
  await click("All machines", "button");
  await fill("Memory", "4");
  await fill("CPUs", "");
  await click("Save changes", "button");
  await until("the new name is listed", `!!${row("Renamed")}`);
  keys = (await api("/jobs/keys")).keys;
  check("name and machines are changed", keys.find((k) => k.id === made.id)?.permissions.machines === null);
  check("and limits, each by itself", allowed(keys.find((k) => k.id === made.id)) === '[{"memoryMb":4096,"timeout":259200},3]');
  const hints = keys.map((k) => k.hint);
  check("the list tells the keys apart", new Set(hints).size === hints.length && token.startsWith(keys.find((k) => k.id === made.id).hint));
  await shot("keys");

  await menu("Renamed", "Revoke");
  check("it says that jobs end, and that there are none", (await shows("its jobs end, also those that run")) && (await shows("None waits or runs now.")));
  await click("Cancel", "button");
  check("Cancel keeps it", (await api("/jobs/keys")).keys.length === before + 1);
  await menu("Renamed", "Revoke");
  await click("Revoke key", "button");
  await until("it is gone from the list", `!${row("Renamed")}`);
  check("and from the server", (await api("/jobs/keys")).keys.length === before);

  // ---- a key with a job that runs, and the job isn't among the containers ----

  const running = (await api("/jobs/keys")).keys.find((k) => k.name === "lab");
  check("the key's job counts", running.jobs === 1);
  await until("the list shows it", `${row("lab")}.innerText.includes('1 job')`);
  await open("/m/worker");
  await until("the containers are listed", "document.body.innerText.includes('lab-agent')", 15_000);
  await sleep(6000);
  const html = await js("document.documentElement.innerText");
  check("no job container on the machine's page", !html.includes("driftwatch-job-"));
  const machines = await api("/machines");
  const worker = machines.find((m) => m.id === "worker");
  const everywhere = machines.flatMap((m) => m.containers.map((c) => c.name));
  check("nor for any machine, with others there", everywhere.includes("lab-agent") && !everywhere.some((n) => n.startsWith("driftwatch-job-")));
  const known = worker.containers.map((c) => c.id);
  const measured = Object.keys(worker.stats?.containers ?? {});
  check("nor in the usage and sizes", measured.length > 0 && [...measured, ...Object.keys(worker.sizes)].every((id) => known.includes(id)));
  await shot("machine-page");

  await open("/admin/jobs");
  await until("the key is listed", `!!${row("lab")}`);
  await menu("lab", "Revoke");
  await until("it says how many jobs end", "text().includes('1 job waits or runs now.')");
  await shot("revoke");
  await click("Revoke key and end 1 job", "button");
  await until("the key is gone", `!${row("lab")}`);

  // ---- the LAN address ----

  const lan = () => api("/jobs/lan");
  const found = (await lan()).address;
  await until("the address is shown", `text().includes(${JSON.stringify(found)}) && text().includes('Works')`, 15_000);
  check("found in Docker's list", await shows("Looked up in Docker on this server"));
  await click("Change", "button");
  check("no field while it is looked up", !(await js("!!document.querySelector('[role=dialog] input')")));
  await click("Set by hand", "button");
  await type("192.168.1.10");
  await click("Check and save", "button");
  check("a port is needed", (await shows("with its port")) && (await isOpen()));
  await clickAt("document.querySelector('[role=dialog] input')");
  await clear();
  await type("127.0.0.1:1");
  await click("Check and save", "button");
  await until("one that isn't Driftwatch is refused", "text().includes(\"isn't this Driftwatch\")", 15_000);
  await shot("lan-refused");
  check("and not saved", (await lan()).set === null && (await isOpen()));
  await clickAt("document.querySelector('[role=dialog] input')");
  await clear();
  await type(found);
  await key("Enter", 13);
  await until("Enter saves a good one", "!document.querySelector('[role=dialog]')", 15_000);
  await until("the page says so", "text().includes('Set by hand')", 15_000);
  check("so does the server", (await lan()).set === found);
  await click("Change", "button");
  await click("Find it", "button");
  await click("Save", "button");
  await until("it is looked up again", "text().includes('Looked up in Docker on this server')", 15_000);
  check("nothing is set any more", (await lan()).set === null);

  await send("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 2, mobile: true });
  await sleep(300);
  check("no sideways scrolling on a phone", await js("document.documentElement.scrollWidth <= innerWidth"));
  await shot("phone");
  await send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: "dark" }] });
  await shot("phone-dark");
}

await done();
