// A fake Switchboard for end-to-end tests: takes POST /api/v1/notify with a
// token that starts with sb_good and appends each body to a file, one a line.
// Usage: node switchboard.mjs <port> <outFile>
import fs from "node:fs";
import http from "node:http";

const [port, out] = process.argv.slice(2);
http
  .createServer((req, res) => {
    let body = "";
    req.on("data", (d) => (body += d));
    req.on("end", () => {
      const ok = req.headers.authorization?.startsWith("Bearer sb_good");
      if (req.method !== "POST" || req.url !== "/api/v1/notify") res.writeHead(404).end();
      else if (!ok) res.writeHead(401).end();
      else {
        fs.appendFileSync(out, `${JSON.stringify(JSON.parse(body))}\n`);
        res.writeHead(202).end();
      }
    });
  })
  .listen(Number(port), "127.0.0.1");
