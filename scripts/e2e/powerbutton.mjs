// A stand-in for the ESP8266 power button (src/control/power/button.rs): the
// same digest login (user "power") and routes. Prints each press.
// Usage: node powerbutton.mjs <port> <password> [address, 127.0.0.1 without it]
import { createHash, randomBytes } from "node:crypto";
import http from "node:http";

const [port, password, address = "127.0.0.1"] = process.argv.slice(2);
const REALM = "PC power button";
const md5 = (s) => createHash("md5").update(s).digest("hex");
const hex = () => randomBytes(16).toString("hex");
let nonce = "";
let opaque = "";

function allowed(req) {
  const h = req.headers.authorization ?? "";
  // As the firmware's library does: whatever follows the first match.
  const get = (name, end = '"') => h.split(name)[1]?.split(end)[0] ?? "";
  const ha1 = md5(`power:${REALM}:${password}`);
  const ha2 = md5(`${req.method}:${get('uri="')}`);
  const want = md5(`${ha1}:${nonce}:${get("nc=", ",")}:${get('cnonce="')}:auth:${ha2}`);
  return nonce && get('nonce="') === nonce && get('opaque="') === opaque && get('response="') === want;
}

http
  .createServer((req, res) => {
    if (!allowed(req)) {
      [nonce, opaque] = [hex(), hex()];
      res.setHeader("WWW-Authenticate", `Digest realm="${REALM}", qop="auth", nonce="${nonce}", opaque="${opaque}"`);
      return res.writeHead(401).end("Log in.");
    }
    if (req.method === "GET" && req.url === "/") return res.end("PC power button");
    if (req.method === "POST" && ["/press", "/force-off"].includes(req.url)) {
      console.log(req.url);
      return res.end("Pressed.\n");
    }
    res.writeHead(404).end();
  })
  .listen(Number(port), address);
