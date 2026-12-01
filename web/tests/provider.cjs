const http = require("node:http");
const { once } = require("node:events");

// Only the upstream provider is a fixture. The runner, preview channel, browser and storage are real.
async function startProvider() {
  const model = "local-fixture";
  const title = "Streamed conversation";
  const usage = { prompt_tokens: 2, completion_tokens: 2, total_tokens: 4 };
  const server = http.createServer(async (req, res) => {
    if (req.url === "/guide") return res.end("Local guide");
    if (req.method !== "POST" || req.url !== "/v1/chat/completions") {
      res.writeHead(404).end();
      return;
    }
    let raw = "";
    for await (const bytes of req) raw += bytes;
    const request = JSON.parse(raw);
    const meta = { id: "local-reply", created: 1, model };
    if (!request.stream) {
      res.writeHead(200, { "Content-Type": "application/json" }).end(JSON.stringify({
        ...meta, object: "chat.completion", usage,
        choices: [{ index: 0, message: { role: "assistant", content: title }, finish_reason: "stop" }],
      }));
      return;
    }
    res.writeHead(200, { "Content-Type": "text/event-stream" });
    const chunk = (delta, finish_reason) => `data: ${JSON.stringify({
      ...meta, object: "chat.completion.chunk", choices: [{ index: 0, delta, finish_reason }],
      ...(finish_reason && { usage }),
    })}\n\n`;
    server.emit("answer", {
      send: content => res.write(chunk({ content }, null)),
      tool: delta => res.write(chunk({ tool_calls: [delta] }, null)),
      finish: (reason = "stop") => res.end(chunk({}, reason) + "data: [DONE]\n\n"),
    });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    origin: `http://127.0.0.1:${server.address().port}`, model, title,
    nextAnswer: () => once(server, "answer", { signal: AbortSignal.timeout(30000) }).then(([stream]) => stream),
    close() { server.closeAllConnections(); server.close(); },
  };
}

module.exports = { startProvider };
