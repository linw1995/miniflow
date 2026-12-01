// Exercise the production canvas and keyboard path; do not send chat commands directly to the API.
const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { once } = require("node:events");
const { mkdtemp, rm } = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { isDeepStrictEqual } = require("node:util");
const { chromium } = require("playwright-core");
const { startProvider } = require("./provider.cjs");

// GPUI paints links on a canvas. Hit-test the conversation column rather than relying on a
// particular font's line height; literal Markdown would have no clickable link here.
async function openGuide(page, url) {
  const { width, height } = page.viewportSize();
  const x = width / 2 - 210;
  for (let y = 150; y < height - 160; y += 6) {
    await page.mouse.move(x, y);
    await page.evaluate(() => new Promise(requestAnimationFrame));
    if (await page.evaluate(() => document.body.style.cursor !== "pointer")) continue;
    // InteractiveText installs its release handler on the frame after pointer-down.
    await page.mouse.down();
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    const [guide] = await Promise.all([
      page.context().waitForEvent("page", { timeout: 5000 }), page.mouse.up(),
    ]);
    try {
      await guide.waitForURL(url, { timeout: 5000 });
      assert.equal(await guide.evaluate(() => window.opener === null), true);
    } finally { await guide.close(); }
    return;
  }
  assert.fail("Ely did not render the Markdown link in the conversation");
}

const root = path.resolve(__dirname, "../..");
async function smoke() {
  const dir = await mkdtemp(path.join(os.tmpdir(), "mf-chat-web-"));
  const provider = await startProvider();
  const host = spawn(path.join(root, "target/debug/mf"), [
    "run", path.join(root, "target/chat-loop"), "--chat", "--web",
    "--chat-db", path.join(dir, "chat.sqlite"), "--params.model", provider.model,
    "--params.base_url", `${provider.origin}/v1`, "--params.api_key", "fixture-only",
  ], { cwd: dir, env: { ...process.env, HOME: dir, NO_PROXY: "127.0.0.1", no_proxy: "127.0.0.1" },
    stdio: ["ignore", "pipe", "inherit"] });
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
    // GPUI edits through a hidden textarea, so drive a real composition through it:
    // Enter accepts the candidate and must not reach the editor as a newline.
    const ime = await page.context().newCDPSession(page);
    const compose = text => ime.send("Input.imeSetComposition", { text, selectionStart: text.length, selectionEnd: text.length });
    await page.keyboard.type("second line");
    await compose("ni");
    await ime.send("Input.dispatchKeyEvent", { type: "keyDown", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13, isComposing: true });
    await ime.send("Input.dispatchKeyEvent", { type: "keyUp", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13 });
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    // The mirror shows a window around the caret, so only the submission proves
    // Enter stayed with the IME.
    assert.deepEqual(actions, []);
    await ime.send("Input.insertText", { text: "你" });
    await ime.detach();
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await page.keyboard.press("Escape");
    await page.keyboard.type("x"); // Browse mode must not insert this character.
    await page.keyboard.press("i");
    assert.deepEqual(actions, []);
    const [first] = await Promise.all([provider.nextAnswer(), page.keyboard.press("Alt+Enter")]);
    assert.equal(actions[0].text, "first line\nsecond line你");
    const preview = (...parts) => wait("state", s => s.phase === "running" && isDeepStrictEqual(s.preview, parts));
    const prefix = "## Result\n\n- **One";
    const suffix = "**\n- `two`";
    const [partial] = await Promise.all([preview(prefix), first.send(prefix)]);
    await Promise.all([preview(prefix + suffix), first.send(suffix)]);
    await page.keyboard.type("Continue");
    await Promise.all([wait("state", s => s.followups.includes("Continue")), page.keyboard.press("Alt+Enter")]);
    const [second] = await Promise.all([provider.nextAnswer(), first.finish()]);
    const secondBody = "First turn complete.";
    const [continuation] = await Promise.all([preview(prefix + suffix, secondBody), second.send(secondBody)]);
    assert.equal(continuation.turn, partial.turn);
    const [next] = await Promise.all([provider.nextAnswer(), second.finish()]);
    const guide = `${provider.origin}/guide`;
    const answer = `[Open the local conversation guide](${guide})`;
    const [followup] = await Promise.all([preview(answer), next.send(answer)]);
    assert.notEqual(followup.turn, partial.turn);
    assert.equal(followup.submission, "Continue");
    const [last] = await Promise.all([provider.nextAnswer(), next.finish()]);
    const lastBody = "Follow-up complete.";
    await Promise.all([preview(answer, lastBody), last.send(lastBody)]);
    await openGuide(page, guide); // The earlier call must still be rendered, not just present in JSON.
    const [saved] = await Promise.all([wait("state", s => s.phase === "succeeded" && s.history), last.finish()]);
    assert.deepEqual(saved.preview, []);
    assert.deepEqual(saved.history.items.map(row => row.text), [
      "first line\nsecond line你", prefix + suffix, secondBody, "Continue", answer, lastBody,
    ]);
    await page.keyboard.press("Control+p");
    await page.waitForTimeout(150); // The palette focuses its search field on the following frame.
    await page.keyboard.type("New conversation");
    await Promise.all([wait("state", s => !s.session), page.keyboard.press("Enter")]);
    await Promise.all([wait("sessions"), page.keyboard.press("Control+s")]);
    await page.waitForTimeout(150);
    await page.keyboard.type(saved.session.title);
    await Promise.all([wait("state", s => s.session?.id === saved.session.id), page.keyboard.press("Enter")]);
    const [restored] = await Promise.all([wait("state", s => s.history), page.reload()]);
    assert.deepEqual(restored.history, saved.history);
    await openGuide(page, guide);
    assert.deepEqual(actions.map(a => a.kind), ["send", "queue", "new", "switch"]);
    assert.deepEqual(errors, []);
    console.log("PASS Ely/WASM: IME composition, multiline send, multi-call Markdown, queued preview, saved Markdown after switch and reload");
  } finally {
    try { await browser?.close(); } finally {
      provider.close();
      output.close();
      if (host.exitCode === null && host.signalCode === null) host.kill("SIGINT");
      await exited;
      await rm(dir, { recursive: true, force: true });
    }
  }
}
smoke().catch(e => { console.error(e); process.exitCode = 1; });
