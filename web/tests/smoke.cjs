// Exercise the production canvas and keyboard path; do not send chat commands directly to the API.
const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { once } = require("node:events");
const { mkdir, mkdtemp, rm, writeFile } = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { isDeepStrictEqual } = require("node:util");
const { chromium } = require("playwright-core");
const { startProvider } = require("./provider.cjs");

const HISTORY_BLOCK = 40;

const frames = page => page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));

// InteractiveText only sets PointingHand during paint for the hovered text range.
async function overControl(page, x, y) {
  await page.mouse.move(x, y);
  await page.evaluate(() => new Promise(requestAnimationFrame));
  return page.evaluate(() => document.body.style.cursor === "pointer");
}

// Button hitboxes update document.body.style.cursor synchronously during pointermove.
async function overButton(page, x, y) {
  await page.mouse.move(x, y);
  return page.evaluate(() => document.body.style.cursor === "pointer");
}

function range(start, end, step) {
  const values = [];
  for (let y = start; step > 0 ? y < end : y > end; y += step) values.push(y);
  return values;
}

// GPUI paints links on a canvas. Hit-test the conversation column rather than relying on a
// particular font's line height; literal Markdown would have no clickable link here.
async function openGuide(page, url, fromBottom = false) {
  const { width, height } = page.viewportSize();
  const x = width / 2 - 210;
  // The older link precedes the tool cards; the latest link follows them.
  for (const y of fromBottom ? range(height - 160, 150, -16) : range(150, height - 160, 16)) {
    if (!await overControl(page, x, y)) continue;
    // InteractiveText installs its release handler on the frame after pointer-down.
    await page.mouse.down();
    await frames(page);
    const [guide] = await Promise.all([
      page.context().waitForEvent("page", { timeout: 15000 }), page.mouse.up(),
    ]);
    try {
      await guide.waitForURL(url, { timeout: 15000 });
      assert.equal(await guide.evaluate(() => window.opener === null), true);
    } finally { await guide.close(); }
    return;
  }
  assert.fail("Ely did not render the Markdown link in the conversation");
}

// Whether the conversation column shows this link, without failing when it does not.
async function guideVisible(page, url) {
  const { width, height } = page.viewportSize();
  const x = width / 2 - 210;
  let inside = false;
  for (const y of range(height - 160, 150, -16)) {
    if (!await overControl(page, x, y)) {
      inside = false;
      continue;
    }
    if (inside) continue;
    inside = true;
    await page.mouse.down();
    await frames(page);
    const opened = page.context().waitForEvent("page", { timeout: 600 }).catch(() => null);
    await page.mouse.up();
    const guide = await opened;
    if (!guide) continue;
    try {
      if (guide.url() === url) return true;
    } finally { await guide.close(); }
  }
  return false;
}

async function testSimulatedSelection(page, expectedSnippets) {
  await page.evaluate(() => {
    window.copied = [];
    navigator.clipboard.writeText = async value => { window.copied.push(value); };
  });
  const { width, height } = page.viewportSize();
  const x0 = Math.round(width / 2 - 260);
  const y0 = 300;
  const x1 = Math.round(width / 2 + 260);
  const y1 = height - 180;
  await page.mouse.move(x0, y0);
  await page.mouse.down();
  await frames(page);
  await page.mouse.move(x1, y1, { steps: 8 });
  await frames(page);
  await page.mouse.up();
  await frames(page);

  // Right-click copies the simulated selection across messages and Markdown blocks.
  await page.mouse.click(Math.round(width / 2), Math.round((y0 + y1) / 2), { button: "right" });
  await frames(page);
  const afterRightClick = await page.evaluate(() => window.copied);
  assert.ok(afterRightClick.length >= 1, `right-click did not copy selection: ${JSON.stringify(afterRightClick)}`);
  for (const snippet of expectedSnippets) {
    assert.ok(
      afterRightClick.at(-1).includes(snippet),
      `right-click selection missing ${JSON.stringify(snippet)}: ${JSON.stringify(afterRightClick.at(-1))}`,
    );
  }

  // Keyboard copy (Ctrl+C / Cmd+C) copies the same selection.
  const copyShortcut = process.platform === "darwin" ? "Meta+c" : "Control+c";
  await page.keyboard.press(copyShortcut);
  await frames(page);
  const afterShortcut = await page.evaluate(() => window.copied);
  assert.equal(afterShortcut.length, afterRightClick.length + 1, "keyboard copy shortcut did not copy selection");
  assert.equal(afterShortcut.at(-1), afterRightClick.at(-1));

  // Escape clears selection so a subsequent right-click is a no-op.
  await page.keyboard.press("Escape");
  await frames(page);
  await page.mouse.click(Math.round(width / 2), Math.round((y0 + y1) / 2), { button: "right" });
  await frames(page);
  assert.equal((await page.evaluate(() => window.copied)).length, afterShortcut.length, "Escape must clear selection");
}

async function copyBlocks(page, expected, top = 150, rightOffset = 325) {
  // Read the actual Ely Copy buttons without touching the user's system clipboard.
  await page.evaluate(() => {
    window.copied = [];
    navigator.clipboard.writeText = async value => { window.copied.push(value); };
  });
  const { width, height } = page.viewportSize();
  const x = width / 2 + rightOffset;
  const ys = range(height - 170, top - 1, -20);
  const deadline = Date.now() + 12000;
  for (let attempt = 0; attempt < 3 || Date.now() < deadline; attempt++) {
    await frames(page);
    for (const y of ys) {
      if (!await overButton(page, x, y)) continue;
      await page.mouse.click(x, y);
      const copied = await page.evaluate(() => window.copied);
      if (expected.every(value => copied.includes(value))) return;
    }
    // CopyButton briefly replaces its button with a 1.4s confirmation checkmark.
    await page.waitForTimeout(200);
  }
  assert.fail(`Tool blocks did not display their literal bodies: ${JSON.stringify(await page.evaluate(() => window.copied))}`);
}

async function composePrompt(page) {
  const anchor = async () => { await frames(page); return page.locator("textarea:focus").boundingBox(); };
  const start = await anchor();
  const canvas = page.locator("canvas").first();
  const { width, height } = page.viewportSize();
  assert.deepEqual(await canvas.evaluate(c => [devicePixelRatio, c.width, c.height]),
    [2, width * 2, height * 2], "canvas backing pixels must follow the emulated DPR, not the physical display");
  assert.ok(start && start.y > height / 2 && start.y + start.height <= height && start.height > 1,
    "IME anchor must be in the composer, in viewport CSS pixels");
  await page.keyboard.type("first line");
  const end = await anchor();
  assert.ok(end.x > start.x + 10, "IME anchor must follow the text caret");
  await page.keyboard.press("Enter");
  const nextLine = await anchor();
  assert.ok(Math.abs(nextLine.x - start.x) < 2, "IME anchor must return to the start of the next line");
  await page.keyboard.type("second line");
  const caret = await anchor();
  const ime = await page.context().newCDPSession(page);
  const compose = text => ime.send("Input.imeSetComposition", { text, selectionStart: text.length, selectionEnd: text.length });
  const key = (type, key, code, keyCode, extra) => ime.send("Input.dispatchKeyEvent", {
    type, key, code, windowsVirtualKeyCode: keyCode, nativeVirtualKeyCode: keyCode, ...extra,
  });
  try {
    await compose("ni");
    const marked = await anchor();
    assert.ok(Math.abs(marked.x - caret.x) < 2 && Math.abs(marked.y - caret.y) < 2,
      "Composition must stay anchored to the marked text");
    // A CSS-scaled/offset canvas still needs a viewport-space IME anchor.
    await canvas.evaluate(c => { c.style.transformOrigin = "0 0"; c.style.transform = "translate(12px, 8px) scale(0.8)"; });
    await compose("nin");
    const scaled = await anchor();
    assert.ok(Math.abs(scaled.x - (12 + marked.x * 0.8)) < 2 && Math.abs(scaled.y - (8 + marked.y * 0.8)) < 2,
      "IME anchor must follow the displayed canvas, not its backing buffer");
    await canvas.evaluate(c => { c.style.removeProperty("transform"); c.style.removeProperty("transform-origin"); });
    await key("keyDown", "Enter", "Enter", 13, { isComposing: true });
    await key("keyUp", "Enter", "Enter", 13);
    await ime.send("Input.insertText", { text: "\u4f60" });
    await compose("hao");
    await ime.send("Input.insertText", { text: "\u597d" });
    // The native confirming key may be reported as IME-processed *after* compositionend.
    await key("keyDown", " ", "Space", 229, { text: " " });
    await key("keyUp", " ", "Space", 229);
    await page.keyboard.press("Space"); // This independent space must survive.
    await page.keyboard.type("end");
  } finally { await ime.detach(); }
  return "first line\nsecond line\u4f60\u597d end";
}

async function command(page, name, after) {
  await page.keyboard.press("Control+p");
  await frames(page);
  await page.keyboard.type(name);
  await frames(page);
  if (after) return (await Promise.all([after(), page.keyboard.press("Enter")]))[0];
  await page.keyboard.press("Enter");
}

function attachWireObserver(page, origin) {
  const actions = [];
  const blocks = [];
  const waiters = [];
  const live = {
    sessionId: null,
    turn: null,
    phase: "ready",
    submission: null,
    followups: [],
    preview: [],
    eventSeq: 0,
  };

  function notify(kind, payload) {
    for (let i = waiters.length - 1; i >= 0; i--) {
      const waiter = waiters[i];
      if (waiter.kind !== kind) continue;
      waiter.last = payload;
      if (waiter.match(payload)) {
        waiters.splice(i, 1);
        clearTimeout(waiter.timer);
        waiter.resolve(payload);
      }
    }
  }

  function snapshotLive() {
    return {
      sessionId: live.sessionId,
      turn: live.turn,
      phase: live.phase,
      submission: live.submission,
      followups: [...live.followups],
      preview: live.preview.map(b => {
        if (b.kind === "text") return { kind: "text", text: b.text };
        if (b.kind === "tool_call") return { kind: "tool_call", name: b.name, arguments: b.arguments };
        return { kind: "tool_output", name: b.name, output: b.output };
      }),
    };
  }

  function applyPreviewSegments(segments) {
    live.preview = (segments || []).map(seg => {
      if (!seg.tool) return { kind: "text", call: seg.model_call_id, text: seg.text };
      if (seg.tool.output) {
        return { kind: "tool_output", call: seg.model_call_id, toolId: seg.tool.id || "", name: seg.tool.name, output: seg.text };
      }
      return { kind: "tool_call", call: seg.model_call_id, index: seg.tool.index, name: seg.tool.name, arguments: seg.text };
    });
  }

  function applyPreviewDelta(delta) {
    const inner = delta?.delta;
    if (!inner) return;
    if (delta.kind === "Text") {
      const last = live.preview.at(-1);
      if (last?.kind === "text" && last.call === inner.model_call_id) {
        last.text += inner.text;
      } else {
        live.preview.push({ kind: "text", call: inner.model_call_id, text: inner.text });
      }
    } else if (delta.kind === "ToolCall") {
      const existing = [...live.preview].reverse().find(
        b => b.kind === "tool_call" && b.call === inner.model_call_id && b.index === inner.index,
      );
      if (existing) {
        if (!existing.name && inner.name) existing.name = inner.name;
        existing.arguments += inner.arguments || "";
      } else {
        live.preview.push({
          kind: "tool_call",
          call: inner.model_call_id,
          index: inner.index ?? 0,
          name: inner.name,
          arguments: inner.arguments || "",
        });
      }
    } else if (delta.kind === "ToolOutput") {
      const ctx = inner.context;
      if (!ctx) return;
      const existing = [...live.preview].reverse().find(
        b => b.kind === "tool_output" && b.call === ctx.model_call_id && b.toolId === ctx.tool_call_id,
      );
      if (existing) {
        existing.output = inner.value || "";
      } else {
        live.preview.push({
          kind: "tool_output",
          call: ctx.model_call_id,
          toolId: ctx.tool_call_id,
          name: ctx.name,
          output: inner.value || "",
        });
      }
    }
  }

  function applySnapshot(snap, { allowSameSeq = true } = {}) {
    const sessionId = snap.session?.id || null;
    const seq = typeof snap.event_seq === "number" ? snap.event_seq : 0;
    if (sessionId && sessionId === live.sessionId) {
      if (allowSameSeq ? seq < live.eventSeq : seq <= live.eventSeq) return;
      live.eventSeq = Math.max(live.eventSeq, seq);
    } else {
      live.eventSeq = seq;
    }
    const nextTurn = snap.active_invocation?.turn_id || null;
    const keepPreview = snap.phase === "running"
      && live.phase === "running"
      && live.turn
      && live.turn === nextTurn
      && (!snap.preview?.segments?.length)
      && live.preview.length > 0;
    live.sessionId = sessionId;
    live.turn = nextTurn;
    live.phase = snap.phase;
    live.submission = snap.phase === "running" ? snap.active_prompt : null;
    live.followups = (snap.followups || []).map(f => f.preview);
    if (!keepPreview) {
      applyPreviewSegments(snap.preview?.segments);
    }
    notify("live", snapshotLive());
  }

  page.on("request", r => {
    const reqUrl = new URL(r.url());
    if (reqUrl.origin !== origin || !reqUrl.pathname.startsWith("/api/v1/")) return;
    if (r.method() === "POST" && /^\/api\/v1\/sessions\/[^/]+\/turns$/.test(reqUrl.pathname)) {
      const body = r.postDataJSON();
      actions.push({ kind: "send", text: body?.prompt });
    } else if (r.method() === "POST" && /^\/api\/v1\/sessions\/[^/]+\/queue$/.test(reqUrl.pathname)) {
      const body = r.postDataJSON();
      actions.push({ kind: "queue", text: body?.text });
    } else if (r.method() === "GET" && /^\/api\/v1\/sessions\/[^/]+\/messages$/.test(reqUrl.pathname)) {
      const start = Number(reqUrl.searchParams.get("start") || 0);
      blocks.push(Math.floor(start / HISTORY_BLOCK));
    }
  });

  page.on("response", async r => {
    const reqUrl = new URL(r.url());
    if (reqUrl.origin !== origin || !reqUrl.pathname.startsWith("/api/v1/")) return;
    if (r.status() < 200 || r.status() >= 300) return;
    let body;
    try { body = await r.json(); } catch { return; }
    if (reqUrl.pathname === "/api/v1/server") {
      notify("server", body);
    } else if (r.request().method() === "GET" && reqUrl.pathname === "/api/v1/sessions") {
      notify("sessions", body);
    } else if (r.request().method() === "GET" && /^\/api\/v1\/sessions\/([^/]+)\/state$/.test(reqUrl.pathname)) {
      applySnapshot(body);
      notify("state", body);
    } else if (r.request().method() === "GET" && /^\/api\/v1\/sessions\/([^/]+)\/messages$/.test(reqUrl.pathname)) {
      const sessionId = reqUrl.pathname.split("/")[4];
      const start = Number(reqUrl.searchParams.get("start") || 0);
      notify("messages", { sessionId, block: Math.floor(start / HISTORY_BLOCK), ...body });
    } else if (r.request().method() === "POST" && /^\/api\/v1\/sessions\/[^/]+\/(turns|queue)$/.test(reqUrl.pathname)) {
      if (body.snapshot) applySnapshot(body.snapshot, { allowSameSeq: false });
    }
  });

  page.on("websocket", ws => {
    ws.on("framereceived", frame => {
      if (typeof frame.payload !== "string") return;
      let msg;
      try { msg = JSON.parse(frame.payload); } catch { return; }
      if (msg.kind === "welcome") {
        notify("ws_welcome", msg);
      } else if (msg.kind === "session_snapshot" && msg.snapshot) {
        applySnapshot(msg.snapshot);
      } else if (msg.kind === "session_event" && msg.envelope) {
        const { session_id, seq, event } = msg.envelope;
        if (session_id && session_id !== live.sessionId) {
          live.eventSeq = typeof seq === "number" ? seq : 0;
        } else if (typeof seq === "number") {
          if (seq < live.eventSeq) return;
          live.eventSeq = seq;
        }
        if (event.kind === "submitted") {
          const sameTurn = live.phase === "running" && live.turn === event.invocation.turn_id;
          live.sessionId = session_id;
          live.turn = event.invocation.turn_id;
          live.phase = "running";
          live.submission = event.prompt;
          if (!sameTurn) live.preview = [];
          notify("live", snapshotLive());
        } else if (event.kind === "preview_delta") {
          applyPreviewDelta(event.delta);
          notify("live", snapshotLive());
        } else if (event.kind === "queue_updated") {
          live.followups = (event.followups || []).map(f => f.preview);
          notify("live", snapshotLive());
        } else if (event.kind === "turn_finished") {
          live.sessionId = session_id;
          live.turn = event.invocation.turn_id;
          live.phase = event.phase;
          live.submission = null;
          if (event.phase !== "cancelled" && !event.retained) live.preview = [];
          notify("live", snapshotLive());
          notify("turn_finished", { sessionId: session_id, ...event });
        }
      }
    });
  });

  function wait(kind, match = () => true, timeout = 60000) {
    if (kind === "live") {
      const current = snapshotLive();
      if (match(current)) return Promise.resolve(current);
    }
    return new Promise((resolve, reject) => {
      const waiter = { kind, match, last: undefined, resolve, timer: null };
      waiter.timer = setTimeout(() => {
        const idx = waiters.indexOf(waiter);
        if (idx >= 0) waiters.splice(idx, 1);
        reject(new Error(`Timed out waiting for ${kind} (last: ${JSON.stringify(waiter.last)})`));
      }, timeout);
      waiters.push(waiter);
    });
  }

  return { actions, blocks, wait, snapshotLive };
}

async function switchSession(page, wait, id) {
  const [menu] = await Promise.all([wait("sessions"), page.keyboard.press("Control+s")]);
  const index = menu.sessions.findIndex(session => session.id === id);
  assert.ok(index >= 0, "target session must be in the picker");
  await frames(page);
  for (let i = 0; i < index; i++) await page.keyboard.press("ArrowDown");
  await frames(page);
  await Promise.all([
    wait("messages", m => m.sessionId === id),
    page.keyboard.press("Enter"),
  ]);
  await frames(page);
}

async function refocusEditor(page) {
  await page.keyboard.press("Escape");
  await frames(page);
  await page.keyboard.press("i");
  await frames(page);
}

async function browseHistory(page, wait, provider, workspace, blocks, sessionId) {
  // A long agent loop pushes the original guide and its own prompt outside the newest block.
  await writeFile(path.join(workspace, "page.txt"), Array.from({ length: 72 }, (_, i) => `**literal page result ${i}**`).join("\n"));
  await refocusEditor(page);
  await page.keyboard.type("Read a long tool exchange");
  let answer = (await Promise.all([provider.nextAnswer(), page.keyboard.press("Alt+Enter")]))[0];
  for (let batch = 0; batch < 6; batch++) {
    for (let index = 0; index < 12; index++) {
      const args = JSON.stringify({ path: "page.txt", start_line: batch * 12 + index + 1, limit: 1 });
      answer.tool({ index, id: `page-${batch}-${index}`, type: "function", function: { name: "read", arguments: args } });
    }
    const [next] = await Promise.all([provider.nextAnswer(), answer.finish("tool_calls")]);
    answer = next;
  }
  answer.send(`[Open the latest conversation guide](${provider.origin}/guide#latest)`);
  const [, tail] = await Promise.all([
    wait("turn_finished", e => e.sessionId === sessionId && e.phase === "succeeded"),
    wait("messages", m => m.sessionId === sessionId && m.range_start > 0),
    answer.finish(),
  ]);
  assert.deepEqual(
    tail.messages.map(r => r.sequence),
    Array.from({ length: tail.range_end - tail.range_start }, (_, i) => tail.range_start + i),
  );
  assert.ok(tail.messages.some(r => r.message.kind === "tool_result"), "A block boundary can split a tool exchange");
  assert.match(tail.messages.find(r => r.message.kind === "tool_result").message.content, /\*\*literal page result \d+\*\*/);
  await frames(page);
  const { width } = page.viewportSize();
  const baseCount = blocks.length;
  const loaded = () => blocks.slice(baseCount);
  const earlier = wait("messages", m => m.sessionId === sessionId && m.block < tail.block, 90000);
  await page.mouse.move(width / 2, 480);
  for (let step = 0; step < 40 && blocks.length === baseCount; step++) {
    await page.mouse.wheel(0, -1600);
    await page.evaluate(() => new Promise(requestAnimationFrame));
    await page.waitForTimeout(30);
  }
  assert.ok(blocks.length > baseCount, "scrolling up must request an earlier block");
  await earlier;
  await frames(page);
  // The reader stays away from the tail and keeps the newest answer off screen.
  let pill = false;
  for (const y of range(690, 520, -8)) {
    if (await overButton(page, width / 2, y)) {
      pill = true;
      break;
    }
  }
  assert.ok(pill, "an earlier block must not throw the reader back to the newest records");
  assert.equal(await guideVisible(page, `${provider.origin}/guide#latest`), false,
    "an earlier block must not scroll the reader to the tail");
  // Keep scrolling until the oldest block is in; blocks are requested from the tail backwards.
  for (let step = 0; step < 60 && !loaded().includes(0); step++) {
    await page.mouse.wheel(0, -2000);
    await page.evaluate(() => new Promise(requestAnimationFrame));
    await page.waitForTimeout(40);
  }
  const order = loaded();
  assert.ok(order.includes(0), `scrolling up must load the oldest block: ${JSON.stringify(order)}`);
  assert.ok(order.every((block, index) => index === 0 || block < order[index - 1]),
    `earlier blocks must be requested from the tail backwards: ${JSON.stringify(order)}`);
  // Idle time must neither reload stored blocks nor move the reader off the older records.
  const clip = { x: 0, y: 150, width, height: 460 };
  await frames(page);
  await page.waitForTimeout(300);
  const settled = await page.screenshot({ clip });
  const stored = blocks.length;
  await page.waitForTimeout(2400);
  assert.equal(blocks.length, stored, "idle wait must not reload stored blocks");
  assert.ok((await page.screenshot({ clip })).equals(settled), "idle wait must not move the reader");
  await command(page, "Jump to the latest messages");
  await frames(page);
  await openGuide(page, `${provider.origin}/guide#latest`, true);
}

// Deliver a delayed history error from an earlier visit after A -> B -> A, when checking session ID alone would accept it.
async function lateHistoryReply(page, wait, long, short) {
  await page.evaluate(id => {
    const send = window.fetch;
    window.fetch = async (request, ...args) => {
      const url = request instanceof Request ? request.url : String(request);
      if (new URL(url).pathname === `/api/v1/sessions/${id}/messages`) {
        window.fetch = send;
        await new Promise(resolve => { window.deliverOldRead = resolve; });
        return new Response(JSON.stringify({ code: "stale", message: "stale visit response" }), {
          status: 409,
          headers: { "Content-Type": "application/json" },
        });
      }
      return send(request, ...args);
    };
  }, long);
  await Promise.all([
    wait("state", s => s.session?.id === long),
    (async () => {
      const [menu] = await Promise.all([wait("sessions"), page.keyboard.press("Control+s")]);
      const index = menu.sessions.findIndex(session => session.id === long);
      assert.ok(index >= 0, "target session must be in the picker");
      await frames(page);
      for (let i = 0; i < index; i++) await page.keyboard.press("ArrowDown");
      await frames(page);
      await page.keyboard.press("Enter");
    })(),
  ]);
  await page.waitForFunction(() => !!window.deliverOldRead);
  await switchSession(page, wait, short);
  await switchSession(page, wait, long);
  await frames(page);
  const { width, height } = page.viewportSize();
  const clip = { x: 0, y: 155, width, height: height - 320 };
  const before = await page.screenshot({ clip });
  await page.evaluate(() => window.deliverOldRead());
  await page.waitForTimeout(150);
  await frames(page);
  assert.ok((await page.screenshot({ clip })).equals(before), "a previous visit's history error must not change the current transcript");
}

const root = path.resolve(__dirname, "../..");
async function smoke() {
  const dir = await mkdtemp(path.join(os.tmpdir(), "mf-chat-web-"));
  const workspace = path.join(dir, "work");
  await mkdir(workspace);
  const provider = await startProvider();
  const host = spawn(path.join(root, "target/debug/mf"), [
    "run", path.join(root, "target/chat-coding"), "--chat", "--web",
    "--chat-db", path.join(dir, "chat.sqlite"), "--params.model", provider.model,
    "--params.base_url", `${provider.origin}/v1`, "--params.api_key", "fixture-only",
    "--params.workspace_root", workspace, "--params.load_instructions", "false",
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
      args: ["--enable-unsafe-swiftshader", "--force-device-scale-factor=1"] });
    const page = await browser.newPage({ viewport: { width: 1240, height: 920 }, deviceScaleFactor: 2 });
    const errors = [];
    page.on("pageerror", e => errors.push(e.message));
    const { actions, blocks, wait } = attachWireObserver(page, url.origin);

    const [ready] = await Promise.all([
      wait("server"),
      wait("ws_welcome"),
      page.goto(url.href),
    ]);
    assert.equal(ready.mode, "chat");
    await page.locator("canvas").first().waitFor();
    const prompt = await composePrompt(page);
    await page.keyboard.press("Escape");
    await frames(page);
    await page.keyboard.type("x"); // Browse mode must not insert this character.
    await page.keyboard.press("i");
    await frames(page);
    assert.deepEqual(actions, []);
    const [first] = await Promise.all([provider.nextAnswer(), page.keyboard.press("Alt+Enter")]);
    assert.equal(actions[0].text, prompt);
    const preview = (...parts) => wait("live", s => s.phase === "running" && isDeepStrictEqual(s.preview, parts));
    const text = value => ({ kind: "text", text: value });
    const tool = args => ({ kind: "tool_call", name: "bash", arguments: args });
    const prefix = "## Result\n\n- **One";
    const suffix = "**\n- `two`";
    const [partial] = await Promise.all([preview(text(prefix)), first.send(prefix)]);
    await Promise.all([preview(text(prefix + suffix)), first.send(suffix)]);
    await page.keyboard.type("Continue");
    await Promise.all([wait("live", s => s.followups.includes("Continue")), page.keyboard.press("Alt+Enter")]);
    const [next] = await Promise.all([provider.nextAnswer(), first.finish()]);
    const guide = `${provider.origin}/guide`;
    const answer = `[Open the local conversation guide](${guide})`;
    const [followup] = await Promise.all([preview(text(answer)), next.send(answer)]);
    assert.notEqual(followup.turn, partial.turn);
    assert.equal(followup.submission, "Continue");
    // Keep stdout still and update only stderr, below the fold of a normal Ely code block.
    const stdout = Array.from({ length: 12 }, (_, i) => `**literal stdout ${i}**`).join("\n");
    const stderr = "**literal stderr phase one**";
    await writeFile(path.join(workspace, "progress.sh"), [
      `printf '%s' '${stdout}'`, `printf '%s' '${stderr}' >&2`,
      "while [ ! -f advance ]; do sleep 0.1; done", "printf ' / phase two' >&2",
      "while [ ! -f release ]; do sleep 0.1; done", "printf '\\ndone' >&2",
    ].join("\n"));
    const head = '{"command":';
    const tail = '"/bin/sh progress.sh","timeout":600}';
    await Promise.all([preview(text(answer), tool(head)), next.tool({
      index: 0, id: "call-1", type: "function", function: { name: "bash", arguments: head },
    })]);
    const args = head + tail;
    await Promise.all([preview(text(answer), tool(args)), next.tool({ index: 0, function: { arguments: tail } })]);
    await copyBlocks(page, [args]);
    const out = { kind: "tool_output", name: "bash", output: `stdout:\n${stdout}\nstderr:\n${stderr}` };
    await Promise.all([preview(text(answer), tool(args), out), next.finish("tool_calls")]);
    await copyBlocks(page, [out.output]);
    await page.mouse.move(0, 0);
    await frames(page);
    // Exclude header buttons and editor; only the literal output should repaint.
    const { width, height } = page.viewportSize();
    const clip = { x: width / 2 - 200, y: 155, width: 360, height: height - 305 };
    const firstPaint = await page.screenshot({ clip });
    const second = { ...out, output: out.output + " / phase two" };
    await Promise.all([preview(text(answer), tool(args), second), writeFile(path.join(workspace, "advance"), "")]);
    await frames(page);
    assert.ok(!(await page.screenshot({ clip })).equals(firstPaint), "updating stderr must repaint visible output before Bash exits");
    await copyBlocks(page, [second.output]);
    const [last] = await Promise.all([provider.nextAnswer(), writeFile(path.join(workspace, "release"), "")]);
    const finalOutput = { ...out, output: second.output + "\ndone" };
    const lastBody = "Follow-up complete.";
    const [live] = await Promise.all([preview(text(answer), tool(args), finalOutput, text(lastBody)), last.send(lastBody)]);
    assert.equal(live.turn, followup.turn);
    await openGuide(page, guide); // The earlier call must still be rendered, not just present in JSON.
    const [savedTurn, savedPage] = await Promise.all([
      wait("turn_finished", e => e.phase === "succeeded" && e.next_sequence >= 6),
      wait("messages", m => m.messages.length >= 6),
      last.finish(),
    ]);
    const savedSessionId = savedTurn.sessionId;
    const rows = savedPage.messages;
    assert.deepEqual(
      rows.map(r => {
        if (r.message.kind === "user") return r.message.placement === "queued" ? "queued" : "user";
        if (r.message.kind === "tool_result") return { tool: { id: r.message.id } };
        return r.message.kind;
      }),
      ["user", "assistant", "queued", "assistant", { tool: { id: "call-1" } }, "assistant"],
    );
    assert.deepEqual(
      rows.filter(r => r.message.kind !== "tool_result").map(r => r.message.content),
      [prompt, prefix + suffix, "Continue", answer, lastBody],
    );
    assert.deepEqual(rows[3].message.tools.map(c => [c.id, c.name, JSON.parse(c.arguments)]), [
      ["call-1", "bash", JSON.parse(args)],
    ]);
    const result = JSON.parse(rows[4].message.content);
    assert.equal(result.stdout, stdout);
    assert.equal(result.stderr, stderr + " / phase two\ndone");
    // Both surfaces read the footer text the native side formats from the same call facts.
    const footers = rows.map(r => r.footer).filter(Boolean);
    assert.equal(footers.length, 2);
    assert.equal(footers[0].wide_at, 60);
    assert.match(footers[0].full, /^FTT .+ · Gen .+ \| E2E .+ tok\/s$/);
    assert.match(footers[0].compact, /^FTT .+ · Gen .+ tok\/s$/);
    assert.match(footers[1].full, /^Avg FTT .+ · Gen .+ \| E2E .+ tok\/s$/);
    await frames(page);
    await command(page, "New conversation");
    await frames(page);
    await page.keyboard.type("A shorter conversation");
    const [shortAnswer] = await Promise.all([provider.nextAnswer(), page.keyboard.press("Alt+Enter")]);
    const shortGuide = guide + "#short";
    shortAnswer.send(`[Open the short conversation guide](${shortGuide})`);
    const [shortTurn, shortPage] = await Promise.all([
      wait("turn_finished", e => e.sessionId !== savedSessionId && e.phase === "succeeded"),
      wait("messages", m => m.sessionId !== savedSessionId && m.messages.length === 2),
      shortAnswer.finish(),
    ]);
    const shortSessionId = shortTurn.sessionId;
    assert.equal(shortPage.messages.length, 2);
    await frames(page);
    await testSimulatedSelection(page, ["A shorter conversation", "Open the short conversation guide"]);
    // Reload the short session so both it and the session we switch to have loaded one block.
    const [restored] = await Promise.all([
      wait("messages", m => m.sessionId === shortSessionId && m.messages.length === 2),
      page.reload(),
    ]);
    assert.deepEqual(restored.messages, shortPage.messages);
    await frames(page);
    const draft = "Unsent short-session draft";
    await page.keyboard.type(draft);
    await switchSession(page, wait, savedSessionId);
    await openGuide(page, guide); // This link is beyond the short session's last row.
    await browseHistory(page, wait, provider, workspace, blocks, savedSessionId);
    assert.equal(actions.at(-1).text, "Read a long tool exchange");
    await switchSession(page, wait, shortSessionId);
    await openGuide(page, shortGuide, true);
    await refocusEditor(page);
    assert.equal(await page.locator("textarea:focus").inputValue(), draft);
    await lateHistoryReply(page, wait, savedSessionId, shortSessionId);
    assert.deepEqual(actions.map(a => a.kind), ["send", "queue", "send", "send"]);
    assert.deepEqual(errors, []);
    console.log("PASS Ely/WASM: IME anchor and candidate keys, streaming Markdown, live tool arguments and output, queue, turn rates, infinite history and session switching");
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
