// Clicks through the web UI of jobs with real mouse and keyboard events, and checks what each click did.
// Usage: node ui.mjs <outDir> <sessionFile> <state>
//   state `ready`: after `ui.sh` in the VM.
//   state `old`: after `ui.sh old`, with an agent from before jobs. Only the dialog of the machine is looked at.
// Chrome has to run already, with CHROME_PORT as its debugging port (see README.md). It never prints a key.
import fs from "node:fs";

const [outDir, sessionFile, state = "ready"] = process.argv.slice(2);
const URL_ = "https://logs.lab:9443";
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// A tab of its own: others may use the same Chrome.
const chrome = `http://127.0.0.1:${process.env.CHROME_PORT ?? 9377}/json`;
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
    const r = e.getBoundingClientRect(); return {x: r.x + Math.min(r.width / 2, 200), y: r.y + r.height / 2}; })()`);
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
  await until("the page is there", "document.readyState === 'complete' && document.querySelector('h1') !== null");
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
  await shot("machine-old");
  await click("Done");
  check("Done closes it", !(await isOpen()));
} else {
  check("the list says that it accepts jobs", await js(`${row("Worker")}.innerText.includes('Accepts jobs')`));
  await menu("Worker", "Jobs");
  await until("the switch is there", "!!document.querySelector('[role=dialog] [role=switch]')");
  const on = () => js("document.querySelector('[role=dialog] [role=switch]').getAttribute('aria-checked') === 'true'");
  check("it is on, and there is no problem", (await on()) && !(await shows("Not ready")));
  await shot("machine");
  await click("Jobs on Worker");
  check("a click on the title changes nothing", (await on()) && (await accepts()));
  await clickAt("document.querySelector('[role=dialog] [role=switch]')");
  await sleep(400);
  check("the switch turns it off, also on the server", !(await on()) && !(await accepts()) && (await isOpen()));
  await click("Accept jobs", "span");
  await sleep(400);
  check("a click on its text turns it on", (await on()) && (await accepts()) && (await isOpen()));
  await key("Escape", 27);
  check("Escape closes it", !(await isOpen()));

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
  await shot("new-key");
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
  check("the key is nowhere on the page", !(await js(`document.documentElement.innerHTML.includes(${JSON.stringify(token)})`)));

  await clickAt(`${row("A test")}.querySelector('button')`);
  check("a click on the row edits it", await shows("Edit “A test”"));
  check("its machine is ticked, the expiry fixed", JSON.stringify(await boxes()) === '["Workertrue"]' && !(await shows("Expires in")));
  await clickAt("document.querySelector('[role=dialog] input')");
  await clear();
  await type("Renamed");
  await click("All machines", "button");
  await click("Save changes", "button");
  await until("the new name is listed", `!!${row("Renamed")}`);
  keys = (await api("/jobs/keys")).keys;
  check("name and machines are changed", keys.find((k) => k.id === made.id)?.permissions.machines === null);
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

check(`no errors on the page: ${problems.join("; ") || "none"}`, problems.length === 0);
ws.close();
await fetch(`${chrome}/close/${tab.id}`);
process.exit(failed ? 1 : 0);
