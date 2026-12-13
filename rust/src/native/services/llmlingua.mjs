import http from "node:http";
import { LLMLingua2 } from "@atjsh/llmlingua-2";
import { Tiktoken } from "js-tiktoken/lite";
import o200k_base from "js-tiktoken/ranks/o200k_base";

const PORT = parseInt(process.env.PORT || "20135", 10);
const MODEL_NAME = process.env.LLMLINGUA_MODEL || "atjsh/llmlingua-2-js-tinybert-meetingbank";

let compressorPromise = null;
function getCompressor() {
  if (!compressorPromise) {
    compressorPromise = LLMLingua2.WithBERTMultilingual(MODEL_NAME, {
      transformerJSConfig: { device: "cpu", dtype: "fp32" },
      oaiTokenizer: new Tiktoken(o200k_base),
    }).then((r) => r.promptCompressor);
  }
  return compressorPromise;
}

const server = http.createServer((req, res) => {
  if (req.url === "/health" || req.url === "/healthz") {
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ status: "healthy", service: "llmlingua" }));
    return;
  }
  if (req.method === "POST" && req.url === "/compress") {
    let body = "";
    req.on("data", (chunk) => { body += chunk; });
    req.on("end", async () => {
      try {
        const parsed = JSON.parse(body);
        const text = typeof parsed.text === "string" ? parsed.text : "";
        const rate = typeof parsed.rate === "number" ? parsed.rate : 0.5;
        if (!text) {
          res.writeHead(200, { "Content-Type": "application/json" });
          res.end(JSON.stringify({ text: "", compressed: true, ratio: 1 }));
          return;
        }
        const compressor = await getCompressor();
        const compressedText = await compressor.compress_prompt(text, { rate });
        const ratio = text.length > 0 ? compressedText.length / text.length : 1;
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ text: compressedText, compressed: true, ratio }));
      } catch (err) {
        res.writeHead(500, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ error: err.message }));
      }
    });
    return;
  }
  res.writeHead(404);
  res.end();
});
server.listen(PORT, "127.0.0.1", () => {
  console.log("[llmlingua-server] Listening on 127.0.0.1:" + PORT);
});
