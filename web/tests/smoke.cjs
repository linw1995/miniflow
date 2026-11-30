// Exercise the production canvas and keyboard path; do not send chat commands directly to the API.
const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { once } = require("node:events");
const { mkdtemp, rm } = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { chromium } = require("playwright-core");

const root = path.resolve(__dirname, "../..");
async function smoke() {
  const dir = await mkdtemp(path.join(os.tmpdir(), "mf-chat-web-"));
  const host = spawn(path.join(root, "target/debug/mf-chat-web"), [
    "--database", path.join(dir, "chat.sqlite"), "--flow", "examples/chat-echo-flow.json",
  ], { cwd: root, stdio: ["ignore", "pipe", "inherit"] });
  const exited = once(host, "exit");
  const output = createInterface({ input: host.stdout });
  let browser;
  try {
    const [line] = await Promise.race([
      once(output, "line", { signal: AbortSignal.timeout(15000) }),
      exited.then(([code]) => { throw new Error(`Chat host exited: ${code}`); }),
    ]);
    const url = new URL(line.match(/^Open (http:\/\/127\.0\.0\.1:\d+\/)$/)[1]);
    browser = await chromium.launch({ channel: "chrome", executablePath: process.env.CHROMIUM_PATH,
      args: ["--enable-unsafe-swiftshader"] });
    const page = await browser.newPage({ viewport: { width: 1240, height: 820 } });
    const errors = [], actions = [];
    page.on("pageerror", e => errors.push(e.message));
    page.on("request", r => {
      if (r.url() === new URL("api/chat", url).href && r.postDataJSON()?.action) actions.push(r.postDataJSON().action);
    });
    const wait = (kind, match = () => true) => page.waitForResponse(async r => {
      if (r.url() !== new URL("api/chat", url).href) return false;
      const value = await r.json();
      return value.kind === kind && match(value);
    }, { timeout: 30000 }).then(r => r.json());
    const [ready] = await Promise.all([wait("state"), page.goto(url.href)]);
    assert.equal(ready.session, null);
    await page.locator("canvas").first().waitFor();
    await page.keyboard.type("first line");
    await page.keyboard.press("Enter");
    await page.keyboard.press("Escape");
    await page.keyboard.type("x"); // Browse mode must not insert this character.
    await page.keyboard.press("i");
    await page.keyboard.type("second line");
    assert.deepEqual(actions, []);
    const [saved] = await Promise.all([wait("state", s => s.phase === "succeeded" && s.history), page.keyboard.press("Alt+Enter")]);
    assert.equal(actions[0].text, "first line\nsecond line");
    assert.equal(saved.history.items[1].text, "Echo: first line\nsecond line");
    await page.keyboard.press("Control+e");
    await page.keyboard.press("Control+p");
    await page.waitForTimeout(150); // The palette focuses its search field on the following frame.
    await page.keyboard.type("New conversation");
    await Promise.all([wait("state", s => !s.session), page.keyboard.press("Enter")]);
    await Promise.all([wait("sessions"), page.keyboard.press("Control+s")]);
    await page.waitForTimeout(150);
    await page.keyboard.type("first line");
    await Promise.all([wait("state", s => s.session?.id === saved.session.id), page.keyboard.press("Enter")]);
    const [restored] = await Promise.all([wait("state", s => s.history), page.reload()]);
    assert.deepEqual(restored.history, saved.history);
    assert.deepEqual(actions.map(a => a.kind), ["send", "new", "switch"]);
    assert.deepEqual(errors, []);
    console.log("PASS Ely/WASM: edit, browse, multiline submission, commit, new chat, switch and reload");
  } finally {
    try { await browser?.close(); } finally {
      output.close();
      if (host.exitCode === null && host.signalCode === null) host.kill("SIGINT");
      await exited;
      await rm(dir, { recursive: true, force: true });
    }
  }
}
smoke().catch(e => { console.error(e); process.exitCode = 1; });
