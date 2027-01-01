#!/usr/bin/env node
// TLS and CORS in front of a local Pubky Dispatch service, for the paykit-browser network tests.
// Test rig code only, never for production: it serves a throwaway self-signed certificate,
// answers CORS for pages served on a loopback address only, and runs a native enrollment program
// on request.
//
//   PAYKIT_BROWSER_RIG_TOKEN=<32 hex> node dispatch-rig.mjs --listen <port> --upstream <port> [--enroll-bin <path>]
//     [--harness-port <port> --harness-bundle <dir>]
//
// `test.sh --dispatch` starts it; the service listens on 127.0.0.1:<upstream> in plain HTTP with
// the origin https://localhost:<listen>. PAYKIT_BROWSER_RIG_TOKEN is a random token of the run,
// 32 lower-case hex digits, that POST /rig/world and /rig/fault require; the rig exits with an
// error without one. It comes in the environment, not as an argument, so that the process list
// does not show it.
//
// - At start it makes a self-signed certificate for localhost (DNS:localhost, IP:127.0.0.1,
//   IP:::1) with openssl in a temporary folder, reads it, and removes the folder. It then
//   serves https://localhost:<listen> on both 127.0.0.1 and ::1, since a browser may resolve
//   localhost to either, and prints "[dispatch-rig] ready <origin>". When the port is taken on
//   either address it exits with an error. Only when the host has no IPv6 loopback address,
//   so that no other process can listen on [::1] either, does it serve on 127.0.0.1 alone,
//   with a warning in its log.
// - It answers CORS only for the test page's origin: http://127.0.0.1, http://localhost or
//   http://[::1], on any port, since wasm-bindgen-test-runner picks one, and, given
//   --harness-port, the harness origin https://localhost:<harness port> (see "The hosted
//   harness" below). A dedicated worker's requests carry its page's origin. A request from
//   such an origin gets that origin back in access-control-allow-origin; a request from any
//   other origin, or with none, gets no CORS headers, so a browser hides the answer from any
//   other page. Every answer has vary: origin, a harness file's aside, which has no CORS
//   headers at all (see "The hosted harness" below).
// - It answers every OPTIONS request itself, as a CORS preflight, and forwards none to the
//   service, with access-control-max-age: 600. A preflight whose query has max_age=none gets
//   no access-control-max-age, and one with max_age=0 gets 0, on any path. The query of a
//   forwarded request reaches the service unchanged.
// - It serves the routes under /rig/, and GET /v1/rig/account, itself and never forwards them;
//   a bad parameter gets a 400 with a fixed text:
//   GET /rig/health                   200 "ok", once the rig serves.
//   any method but OPTIONS /rig/echo  200 JSON {"method", "path" (the raw request target),
//                                     "headers": [[lower-case name, value], ...] in the order
//                                     received, "body_b64": the body in base64url without
//                                     padding}.
//   GET /rig/bytes?n=N&seed=S[&chunked=1]
//                                     200 application/octet-stream, N bytes (at most 64 MiB),
//                                     byte i being (i * 31 + S) mod 256 for S in 0..255, with
//                                     x-rig-fixed: rig-fixed-value; with content-length, or
//                                     streamed in chunks without it given chunked=1.
//   GET /v1/rig/account?n=N&seed=S[&chunked=1]
//                                     the same answer as /rig/bytes, on a path of the shape of
//                                     account discovery (Dispatch wire 7.4.18), whose answer
//                                     has a smaller bound of its own (Dispatch account binding
//                                     2). "rig" is not a Pubky ID, so the route shadows no
//                                     account.
//   GET /rig/truncated?length=L       200 application/octet-stream with content-length L
//                                     (17..9999999999), then 16 bytes of body, then closes the
//                                     connection.
//   GET /rig/status?code=C            status C (200..299 or 400..599), body "status C".
//   GET /rig/redirect?tag=T           302 to /rig/echo?tag=T.
//   GET /rig/slow?ms=M                200 "slow" after M ms, at most 30000.
//   GET /rig/headers?case=C           200 "headers", with response headers that fetch merges
//                                     or that are not text: repeated-signed (dispatch-head
//                                     twice), tab-signed (dispatch-server-time with a tab
//                                     inside), nontext-signed (dispatch-service-signature with
//                                     the byte 0xE9), repeated-unsigned (x-rig-fixed twice,
//                                     "a" and "b"), nontext-unsigned (x-rig-fixed with the
//                                     byte 0xE9).
//   GET /rig/hang?tag=T[&stage=headers]
//                                     reads the request and never answers; with stage=headers
//                                     it sends the head of a 200 application/octet-stream
//                                     answer with content-length: 1024, and then no body. The
//                                     rig destroys the connection after 60 s.
//   GET /rig/cacheable?tag=T          200 with cache-control: public, max-age=60, body the
//                                     number of requests to this route with tag=T so far,
//                                     this one included, in decimal.
//   GET /rig/count?tag=T              200 JSON {"requests": the requests so far whose query
//                                     has tag=T, on any route but this one, preflights
//                                     included; "preflights": the OPTIONS requests among
//                                     them; "closed_early": the others whose connection the
//                                     client closed before the rig finished its answer (the
//                                     rig's own destroys, as on /rig/hang, do not count);
//                                     "open": the others still in progress}.
//   GET /rig/hits?path=P[&method=M]   200 JSON {"preflights": the OPTIONS requests so far to
//                                     the forwarded raw path P, without its query, of any
//                                     method; and among the other requests to P, with method
//                                     M when given: "forwarded": those the rig sent on to the
//                                     service, a lost or held one included once it is sent;
//                                     "refused": those a "refuse" fault kept from the service;
//                                     "open": those still in progress, sent on or not}. A
//                                     held request whose client closes its connection before
//                                     the hold ends is neither forwarded nor refused. P starts
//                                     with / and has at most 512 bytes.
//   POST /rig/world?token=<token>     body {"identities": [name, ...], "apps": [{"identity",
//                                     "app"}, ...]}, names matching ^[a-z][a-z0-9-]{0,31}$: runs
//                                     `<enroll-bin> --dispatch-url http://127.0.0.1:<upstream>
//                                     --origin https://localhost:<listen> --seed-prefix <32 hex>
//                                     --identity <name>... --app <identity>:<app>...` once, with
//                                     a fresh random seed prefix, and answers 200 with the JSON
//                                     object it prints, unchanged, or 500 with a fixed text when
//                                     it fails or takes over 45 s; its stderr goes to this log
//                                     only. When the client's connection closes first, the rig
//                                     stops the program. A request with an Origin header that
//                                     is not the test page's, or without the run's token, gets
//                                     a 403 and runs nothing, so no other page, and no program
//                                     that does not know the token, can start the enrollment
//                                     program, not even without CORS. The token is compared in
//                                     constant time.
//   POST /rig/fault?token=<token>     body {"method": "GET", "POST", "PUT" or "DELETE",
//                                     "path": a raw path without query, starting with / and of
//                                     at most 512 bytes, "kind": "lose", "refuse" or "hold",
//                                     "ms" in 1..30000 for "hold" only, and optionally "after"
//                                     in 0..16, 0 when left out}: arms that one fault, replacing
//                                     any armed one, and answers 200 JSON {"armed": true}. Only
//                                     a request that is the first its connection carries can
//                                     fire the fault or count toward "after": the forwarded
//                                     requests, not OPTIONS, with that method and path, each
//                                     first on its connection, go through unchanged until
//                                     "after" of them have; the next one fires the fault and
//                                     disarms it. A matching request on a connection that
//                                     carried a request before goes through unchanged and is
//                                     not counted. The rig first reads the body of the
//                                     request the fault fires on whole, at most 16 MiB (a 413
//                                     above that), then: "lose" forwards it, reads the
//                                     service's whole answer, and destroys the browser's
//                                     connection without a byte; "refuse" destroys the
//                                     browser's connection and forwards nothing; "hold"
//                                     forwards it after ms, or never when the client closes
//                                     its connection first. While a fault is armed, the rig
//                                     closes each browser connection after its answer, the
//                                     arming one included. When it is armed, the rig closes
//                                     the idle connections at once, and each busy one fully,
//                                     reading nothing more from it, once its answer in
//                                     progress has ended, without cutting that answer. A
//                                     browser may send a request again on its own when a
//                                     connection it reused closes without a byte of the
//                                     answer, which would hide the fault or have the service
//                                     apply the request twice. Firing only on the first
//                                     request of a connection is meant to avoid that, and
//                                     the rig counts any such resend: a later forwarded
//                                     request with the same method, raw request target,
//                                     Dispatch request headers (ALLOW_HEADERS below) in order
//                                     and body as the one the fault fired on, whose body it
//                                     reads whole to compare it, is forwarded unchanged and
//                                     counted in "resent".
//   GET /rig/fault?token=<token>      200 JSON {"armed": whether a fault is armed, "fired": the
//                                     faults fired since the rig started, "resent": the
//                                     resends of the request the last fault fired on, since
//                                     it was armed}.
//   DELETE /rig/fault?token=<token>   disarms the fault; 200 JSON {"armed": false}.
//                                     POST and DELETE both forget the request the last fault
//                                     fired on, and set "resent" to 0. /rig/fault checks the
//                                     Origin header and the token as POST /rig/world does,
//                                     with the same 403s.
//   GET /rig/harness/strict/<file>    given --harness-bundle, the hosted harness's files on
//                                     the rig's own origin, with the strict policy, for the
//                                     same-origin arrangement (see below).
// - It forwards every other request to the service as received: the method, the raw request
//   target, the raw headers in their order except the hop-by-hop ones, and the body. It passes
//   the status and the raw response headers back the same way, and the body. When the service
//   cannot be reached or breaks off, it destroys the browser's connection rather than make up an
//   answer.
// - It logs one line per request: the method, the path without the query, and the status,
//   one line per fired fault: the kind, the method and the path without the query, and one
//   line per resend of a faulted request: the method and the path without the query. It
//   never logs header values, bodies or the token.
//
// The hosted harness. Given --harness-port and --harness-bundle (both or neither), the rig
// also serves the hosted test harness (harness-runner.mjs, rig/harness/) over HTTPS on
// https://localhost:<harness port>, with the same certificate, on both loopback addresses as
// above, and prints "[dispatch-rig] harness ready <origin>" before its ready line. That origin
// differs from the Dispatch's, the rig's own, so the harness page and its worker reach the
// Dispatch cross-origin, as a web app would. The harness port serves only
//   GET /harness/<variant>/<file>
// where <file> is one of HARNESS_FILES below: index.html, page.mjs, worker.mjs and sw.mjs
// from rig/harness/www/, harness.js and harness_bg.wasm from the --harness-bundle folder.
// Any other path, method or name gets a 404 or a 405: no request reaches another file. Every
// file is served with cache-control: no-store and no CORS headers, as only its own origin
// loads it and the bundle holds the run's token, and the bundle as application/wasm. <variant>
// picks the Content Security Policy (harnessPolicy below), sent on index.html and, separately,
// on worker.mjs and sw.mjs, since a worker script runs under its own response's policy, not
// its page's:
//   strict            the policy under test, on the page and the worker scripts;
//   no-wasm           the same without 'wasm-unsafe-eval', on the page and the worker scripts;
//   worker-no-header  the page strict, the worker scripts with no policy header at all;
//   no-dispatch       connect-src without the Dispatch origin, on the page and the worker
//                     scripts.
// The rig's port serves the same files, strict only, under /rig/harness/strict/<file>, so
// that the harness can also run on the Dispatch's own origin and send no preflight.

import { execFile, execFileSync } from "node:child_process";
import { createHash, randomBytes, timingSafeEqual } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { readFile } from "node:fs/promises";
import http from "node:http";
import https from "node:https";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { Readable, finished, pipeline } from "node:stream";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

// The request headers a Dispatch request carries (RECEIVED_HEADERS of pubky_dispatch_core::http,
// Dispatch wire 7.1), and the body's type.
const ALLOW_HEADERS = [
  "dispatch-identity",
  "dispatch-app",
  "dispatch-cert",
  "dispatch-invite-code",
  "dispatch-transfer",
  "dispatch-timestamp",
  "dispatch-signature",
  "dispatch-created",
  "content-type",
];
// The signed response headers the Dispatch client reads, Retry-After (read on a 429), and the
// header of /rig/bytes. A cross-origin page can read only these and the CORS-safelisted ones.
const EXPOSE_HEADERS = [
  "dispatch-service-signature",
  "dispatch-server-time",
  "dispatch-head",
  "retry-after",
  "x-rig-fixed",
];
// The origins of the test page, which wasm-bindgen-test-runner serves over plain HTTP on a
// loopback address and a port it picks.
const PAGE_ORIGIN = /^http:\/\/(?:127\.0\.0\.1|localhost|\[::1\])(?::[1-9][0-9]{0,4})?$/;
const EXPOSE = ["access-control-expose-headers", EXPOSE_HEADERS.join(", ")];
const PREFLIGHT_HEADERS = [
  ["access-control-allow-methods", "GET, POST, PUT, DELETE"],
  ["access-control-allow-headers", ALLOW_HEADERS.join(", ")],
];
// Headers that belong to one connection, not to the message (RFC 9110 7.6.1).
const HOP_BY_HOP = new Set([
  "connection",
  "keep-alive",
  "proxy-connection",
  "transfer-encoding",
  "te",
  "trailer",
  "upgrade",
]);

// Whether the request's Origin header names the test page: a wasm-bindgen-test-runner page,
// or the hosted harness's page when the rig serves it.
function fromPage(req) {
  const value = req.headers.origin ?? "";
  return PAGE_ORIGIN.test(value) || (harnessOrigin !== undefined && value === harnessOrigin);
}

// The CORS headers of an answer to `req`, with `headers` added for the test page's origin:
// none but vary: origin for any other origin, or with no Origin header.
function corsHeaders(req, headers = [EXPOSE]) {
  const vary = ["vary", "origin"];
  if (!fromPage(req)) return [vary];
  return [["access-control-allow-origin", req.headers.origin], vary, ...headers];
}

const MAX_BYTES = 64 * 1024 * 1024;
const BYTES_CHUNK = 64 * 1024; // a multiple of 256, so every chunk of /rig/bytes is the same
const MAX_SLOW_MS = 30_000;
const MAX_ECHO_BODY = 16 * 1024 * 1024;
const MAX_WORLD_BODY = 64 * 1024;
const NAME = /^[a-z][a-z0-9-]{0,31}$/;
const MAX_IDENTITIES = 8;
const MAX_APPS = 16;
// Shorter than the 60 s the browser test gives /rig/world (tests/dispatch_flow/dispatch_world.rs),
// so a slow enrollment fails with the rig's answer rather than the client's timeout.
const ENROLL_TIMEOUT_MS = 45_000;
const ENROLL_MAX_OUTPUT = 4 * 1024 * 1024;
const HANG_CAP_MS = 60_000;
const MAX_HITS_PATH = 512;
const MAX_FAULT_BODY = 1024;
const FAULT_METHODS = ["GET", "POST", "PUT", "DELETE"];
const FAULT_KINDS = ["lose", "refuse", "hold"];
const FAULT_ERROR =
  `need {"method": GET, POST, PUT or DELETE, "path": a raw path starting with / of at most ` +
  `${MAX_HITS_PATH} bytes, "kind": lose, refuse or hold, "ms" in 1..30000 for hold only, and ` +
  'optionally "after" in 0..16}';
// The most matching requests a fault lets through before it fires.
const MAX_FAULT_AFTER = 16;

// The hosted harness's files (see "The hosted harness" above), by name: the folder each is
// read from, "www" (rig/harness/www/) or "bundle" (--harness-bundle), its content type, and
// which policy its response carries: "page", "worker" or none. Only these names are served.
const HARNESS_WWW = join(dirname(fileURLToPath(import.meta.url)), "harness", "www");
const JAVASCRIPT = "text/javascript; charset=utf-8";
const HARNESS_FILES = {
  "index.html": { folder: "www", type: "text/html; charset=utf-8", policy: "page" },
  "page.mjs": { folder: "www", type: JAVASCRIPT, policy: null },
  "worker.mjs": { folder: "www", type: JAVASCRIPT, policy: "worker" },
  "sw.mjs": { folder: "www", type: JAVASCRIPT, policy: "worker" },
  "harness.js": { folder: "bundle", type: JAVASCRIPT, policy: null },
  // instantiateStreaming refuses any other type, and the glue then falls back to a slower path
  // with a console warning, which the harness runner fails on.
  "harness_bg.wasm": { folder: "bundle", type: "application/wasm", policy: null },
};
// The policy variants of the harness port, and the one variant the rig's port serves.
const HARNESS_VARIANTS = ["strict", "no-wasm", "worker-no-header", "no-dispatch"];
const SAME_ORIGIN_VARIANTS = ["strict"];

// The Content Security Policy of the hosted harness: the one place it is defined. `variant`
// is one of HARNESS_VARIANTS, `role` "page" or "worker" (the dedicated and service worker
// scripts). Returns the header value, or null for no header. The Dispatch origin is the rig's
// own, `origin`. No variant ever allows 'unsafe-eval', 'unsafe-inline', blob: or data:.
function harnessPolicy(variant, role) {
  if (variant === "worker-no-header" && role === "worker") return null;
  const directives = [
    // Nothing loads that no directive below allows.
    ["default-src", "'none'"],
    // Scripts only from the harness's own origin, never inline; 'wasm-unsafe-eval' lets the
    // bundle compile WebAssembly without allowing JavaScript eval.
    ["script-src", variant === "no-wasm" ? "'self'" : "'self' 'wasm-unsafe-eval'"],
    // Workers only from the harness's own script files: no blob: or data: workers.
    ["worker-src", "'self'"],
    // The bundle's fetch from the harness's own origin, and the Dispatch's requests.
    ["connect-src", variant === "no-dispatch" ? "'self'" : `'self' ${origin}`],
    // No <base> element can move the page's relative URLs.
    ["base-uri", "'none'"],
    // No form can post anywhere.
    ["form-action", "'none'"],
    // No other page can frame the harness.
    ["frame-ancestors", "'none'"],
  ];
  return directives.map(([name, sources]) => `${name} ${sources}`).join("; ");
}

// The rig's routes: path -> [methods, or null for any, handler].
const ROUTES = {
  "/rig/health": [["GET"], health],
  "/rig/echo": [null, echo],
  "/rig/bytes": [["GET"], bytes],
  "/v1/rig/account": [["GET"], bytes],
  "/rig/truncated": [["GET"], truncated],
  "/rig/status": [["GET"], status],
  "/rig/redirect": [["GET"], redirect],
  "/rig/slow": [["GET"], slow],
  "/rig/headers": [["GET"], headers],
  "/rig/hang": [["GET"], hang],
  "/rig/cacheable": [["GET"], cacheable],
  "/rig/count": [["GET"], count],
  "/rig/hits": [["GET"], hits],
  "/rig/world": [["POST"], world],
  "/rig/fault": [["GET", "POST", "DELETE"], fault],
};

function log(line) {
  process.stdout.write(`[dispatch-rig] ${line}\n`);
}

function fail(message) {
  process.stderr.write(`[dispatch-rig] error: ${message}\n`);
  process.exit(2);
}

function port(text, option) {
  if (!/^[1-9][0-9]{0,4}$/.test(text ?? "") || Number(text) > 65535) {
    fail(`--${option} must be a port number`);
  }
  return Number(text);
}

let options;
try {
  ({ values: options } = parseArgs({
    options: {
      listen: { type: "string" },
      upstream: { type: "string" },
      "enroll-bin": { type: "string" },
      "harness-port": { type: "string" },
      "harness-bundle": { type: "string" },
    },
  }));
} catch (error) {
  fail(
    `${error.message}\nusage: dispatch-rig.mjs --listen <port> --upstream <port> [--enroll-bin <path>] ` +
      "[--harness-port <port> --harness-bundle <dir>]",
  );
}
const listenPort = port(options.listen, "listen");
const upstreamPort = port(options.upstream, "upstream");
const enrollBin = options["enroll-bin"];
if ((options["harness-port"] === undefined) !== (options["harness-bundle"] === undefined)) {
  fail("--harness-port and --harness-bundle go together");
}
const harnessPort =
  options["harness-port"] === undefined ? undefined : port(options["harness-port"], "harness-port");
if (harnessPort === listenPort) fail("--harness-port must differ from --listen");
// The folder of harness.js and harness_bg.wasm. It is read at each request, so the bundle may
// be built after the rig starts, as test.sh does once it knows the rig's origin.
const harnessBundle = options["harness-bundle"];
const harnessOrigin = harnessPort === undefined ? undefined : `https://localhost:${harnessPort}`;
// The run's token for /rig/world and /rig/fault, which test.sh makes and builds into the
// network tests.
const runToken = process.env.PAYKIT_BROWSER_RIG_TOKEN ?? "";
if (!/^[0-9a-f]{32}$/.test(runToken)) {
  fail("PAYKIT_BROWSER_RIG_TOKEN must be the run's token, 32 lower-case hex digits");
}
const origin = `https://localhost:${listenPort}`;
const dispatchUrl = `http://127.0.0.1:${upstreamPort}`;

// A fresh connection per forwarded request: a kept-alive connection the service closes while
// idle could break the next request on it.
const upstreamAgent = new http.Agent({ keepAlive: false });
// The requests seen per value of their `tag` query parameter: {requests, preflights,
// closed_early, open}.
const tagCounts = new Map();
// /rig/cacheable's requests per tag.
const cacheableCounts = new Map();
// The requests seen per raw path the rig forwards: {preflights, methods: method ->
// {forwarded, refused, open}}.
const pathHits = new Map();
// Answers the rig destroyed itself, so that their close does not count as the client's.
const cutByRig = new WeakSet();
// The browser connections that carried a request already: no fault fires on them.
const usedConnections = new WeakSet();
// The answers in progress, whose connections close after them once a fault is armed.
const inFlight = new Set();
// The servers, one per loopback address.
const servers = [];
// The armed fault, or null, and the faults fired so far.
let armedFault = null;
let faultsFired = 0;
// The request the last fault fired on, {method, target, digest} (see fingerprint), or null;
// the resends of it seen since; and a count of the arms and disarms, so that a fingerprint
// taken after the fault was replaced is dropped.
let faultedRequest = null;
let faultResends = 0;
let faultEpoch = 0;
// Running enrollment programs, stopped when the rig stops.
const enrollChildren = new Set();

// A throwaway certificate, generated at each start and kept in memory only.
function makeCertificate() {
  const dir = mkdtempSync(join(tmpdir(), "paykit-browser-rig-tls-"));
  const keyPath = join(dir, "key.pem");
  const certPath = join(dir, "cert.pem");
  let failure;
  try {
    execFileSync(
      "openssl",
      [
        "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
        "-keyout", keyPath, "-out", certPath, "-days", "2", "-subj", "/CN=localhost",
        "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1",
      ],
      { stdio: ["ignore", "ignore", "pipe"] },
    );
    return { key: readFileSync(keyPath), cert: readFileSync(certPath) };
  } catch (error) {
    failure = error.stderr?.toString().trim() || error.message;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
  fail(`openssl could not make the certificate: ${failure}`);
}

// [[name, value], ...] from a raw header list, which alternates names and values.
function rawPairs(raw) {
  const pairs = [];
  for (let i = 0; i < raw.length; i += 2) pairs.push([raw[i], raw[i + 1]]);
  return pairs;
}

// [[name, value], ...] from a raw header list, without the hop-by-hop headers and the headers
// the Connection header names.
function endToEndHeaders(raw) {
  const pairs = rawPairs(raw);
  const dropped = new Set(HOP_BY_HOP);
  for (const [name, value] of pairs) {
    if (name.toLowerCase() !== "connection") continue;
    for (const token of value.split(",")) dropped.add(token.trim().toLowerCase());
  }
  return pairs.filter(([name]) => !dropped.has(name.toLowerCase()));
}

// The service's own headers, without its CORS headers: it allows every origin (Dispatch wire
// 7.1), and a browser refuses an answer with two access-control-allow-origin headers.
function serviceHeaders(raw) {
  return endToEndHeaders(raw).filter(([name]) => !/^access-control-/i.test(name));
}

// Destroys the browser's connection, as the rig's own doing rather than the client's.
function cut(res) {
  cutByRig.add(res);
  res.destroy();
}

function plain(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

// The entry of `key` in `map`, made with `make` when missing.
function entry(map, key, make) {
  if (!map.has(key)) map.set(key, make());
  return map.get(key);
}

// Answers with `headers`, the content type and length and, unless `cors` is false, the CORS
// headers of the request.
function answer(res, code, type, body, headers = [], { cors = true } = {}) {
  const head = cors ? [...headers, ...corsHeaders(res.req)] : [...headers];
  if (type) head.push(["content-type", type]);
  if (code !== 204) head.push(["content-length", String(Buffer.byteLength(body))]);
  res.writeHead(code, head.flat());
  res.end(code === 204 ? undefined : body);
}

function text(res, code, body, headers) {
  answer(res, code, "text/plain; charset=utf-8", body, headers);
}

function json(res, value) {
  answer(res, 200, "application/json", JSON.stringify(value));
}

// The request body, up to `limit` bytes; null when it is longer.
function readBody(req, limit) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let length = 0;
    req.on("data", (chunk) => {
      length += chunk.length;
      if (length <= limit) chunks.push(chunk);
    });
    req.on("end", () => resolve(length <= limit ? Buffer.concat(chunks) : null));
    req.on("error", reject);
  });
}

// An integer query parameter within [min, max], or undefined when it is missing or malformed.
function intParam(query, name, min, max) {
  const value = query.get(name);
  if (value === null || !/^[0-9]{1,10}$/.test(value)) return undefined;
  const number = Number(value);
  return number >= min && number <= max ? number : undefined;
}

function health(req, res) {
  req.resume();
  text(res, 200, "ok");
}

// The request as the rig received it.
async function echo(req, res) {
  const body = await readBody(req, MAX_ECHO_BODY);
  if (body === null) return text(res, 413, "body too large");
  const headers = rawPairs(req.rawHeaders).map(([name, value]) => [name.toLowerCase(), value]);
  json(res, { method: req.method, path: req.url, headers, body_b64: body.toString("base64url") });
}

// N bytes, byte i being (i * 31 + seed) mod 256.
function bytes(req, res, query) {
  req.resume();
  const n = intParam(query, "n", 0, MAX_BYTES);
  const seed = intParam(query, "seed", 0, 255);
  const chunked = query.get("chunked");
  if (n === undefined || seed === undefined || (chunked !== null && chunked !== "1")) {
    return text(res, 400, `need n in 0..${MAX_BYTES}, seed in 0..255, and chunked=1 or nothing`);
  }
  const block = Buffer.alloc(Math.min(n, BYTES_CHUNK));
  for (let i = 0; i < block.length; i += 1) block[i] = (i * 31 + seed) % 256;
  const head = [["content-type", "application/octet-stream"], ["x-rig-fixed", "rig-fixed-value"]];
  if (chunked === null) head.push(["content-length", String(n)]);
  res.writeHead(200, [...head, ...corsHeaders(req)].flat());
  function* blocks() {
    for (let left = n; left > 0; left -= block.length) {
      yield left >= block.length ? block : block.subarray(0, left);
    }
  }
  pipeline(Readable.from(blocks(), { objectMode: false }), res, () => {});
}

// A body that breaks off: 16 bytes of the `length` its content-length announces.
function truncated(req, res, query) {
  req.resume();
  const length = intParam(query, "length", 17, 9_999_999_999);
  if (length === undefined) return text(res, 400, "need length in 17..9999999999");
  const head = [["content-type", "application/octet-stream"], ["content-length", String(length)]];
  res.writeHead(200, [...head, ...corsHeaders(req)].flat());
  res.write(Buffer.alloc(16), () => cut(res));
}

function status(req, res, query) {
  req.resume();
  const code = intParam(query, "code", 200, 599);
  if (code === undefined || (code >= 300 && code < 400)) {
    return text(res, 400, "need code in 200..299 or 400..599");
  }
  text(res, code, code === 204 || code === 205 ? "" : `status ${code}`);
}

function redirect(req, res, query) {
  req.resume();
  const location = `/rig/echo?tag=${encodeURIComponent(query.get("tag") ?? "")}`;
  text(res, 302, "redirect", [["location", location]]);
}

function slow(req, res, query) {
  req.resume();
  const ms = intParam(query, "ms", 0, MAX_SLOW_MS);
  if (ms === undefined) return text(res, 400, `need ms in 0..${MAX_SLOW_MS}`);
  const timer = setTimeout(() => text(res, 200, "slow"), ms);
  res.on("close", () => clearTimeout(timer));
}

// The headers of each /rig/headers case. Node writes a value's characters U+0080 to U+00FF as
// single bytes, and a name given twice as two header lines.
const HEADER_CASES = {
  "repeated-signed": [["dispatch-head", "1"], ["dispatch-head", "2"]],
  "tab-signed": [["dispatch-server-time", "1763593200\t000"]],
  "nontext-signed": [["dispatch-service-signature", "signature-\u00e9"]],
  "repeated-unsigned": [["x-rig-fixed", "a"], ["x-rig-fixed", "b"]],
  "nontext-unsigned": [["x-rig-fixed", "rig-fixed-\u00e9"]],
};

function headers(req, res, query) {
  req.resume();
  const name = query.get("case") ?? "";
  if (!Object.hasOwn(HEADER_CASES, name)) {
    return text(res, 400, `need case in ${Object.keys(HEADER_CASES).join(", ")}`);
  }
  text(res, 200, "headers", HEADER_CASES[name]);
}

// An answer that never comes, or whose body never comes, until the rig's cap.
function hang(req, res, query) {
  req.resume();
  const stage = query.get("stage");
  if (query.get("tag") === null || (stage !== null && stage !== "headers")) {
    return text(res, 400, "need tag, and stage=headers or nothing");
  }
  if (stage === "headers") {
    const head = [["content-type", "application/octet-stream"], ["content-length", "1024"]];
    res.writeHead(200, [...head, ...corsHeaders(req)].flat());
    res.flushHeaders();
  }
  const timer = setTimeout(() => cut(res), HANG_CAP_MS);
  res.on("close", () => clearTimeout(timer));
}

function cacheable(req, res, query) {
  req.resume();
  const tag = query.get("tag");
  if (tag === null) return text(res, 400, "need tag");
  const served = (cacheableCounts.get(tag) ?? 0) + 1;
  cacheableCounts.set(tag, served);
  text(res, 200, String(served), [["cache-control", "public, max-age=60"]]);
}

function newTagCount() {
  return { requests: 0, preflights: 0, closed_early: 0, open: 0 };
}

function count(req, res, query) {
  req.resume();
  const tag = query.get("tag");
  if (tag === null) return text(res, 400, "need tag");
  json(res, tagCounts.get(tag) ?? newTagCount());
}

// Whether `path` may name a forwarded raw path in /rig/hits and /rig/fault.
function validPath(path) {
  return typeof path === "string" && path.startsWith("/") && Buffer.byteLength(path) <= MAX_HITS_PATH;
}

function hits(req, res, query) {
  req.resume();
  const path = query.get("path");
  const method = query.get("method");
  if (!validPath(path) || (method !== null && !/^[A-Z]{1,16}$/.test(method))) {
    return text(
      res,
      400,
      `need a path starting with / of at most ${MAX_HITS_PATH} bytes, and an upper-case method or nothing`,
    );
  }
  const seen = pathHits.get(path);
  const total = { preflights: seen?.preflights ?? 0, forwarded: 0, refused: 0, open: 0 };
  for (const [name, counts] of seen?.methods ?? []) {
    if (method !== null && name !== method) continue;
    total.forwarded += counts.forwarded;
    total.refused += counts.refused;
    total.open += counts.open;
  }
  json(res, total);
}

// The identities and apps of a /rig/world request, or a fixed error text.
function parseWorld(body) {
  let request;
  try {
    request = JSON.parse(body.toString("utf8"));
  } catch {
    return { error: "the body is not JSON" };
  }
  if (!plain(request) || Object.keys(request).some((key) => key !== "identities" && key !== "apps")) {
    return { error: 'need an object with "identities" and "apps" only' };
  }
  const { identities, apps } = request;
  if (
    !Array.isArray(identities) ||
    identities.length < 1 ||
    identities.length > MAX_IDENTITIES ||
    !identities.every((name) => typeof name === "string" && NAME.test(name)) ||
    new Set(identities).size !== identities.length
  ) {
    return { error: `need 1..${MAX_IDENTITIES} distinct identity names matching ${NAME.source}` };
  }
  const seen = new Set();
  if (!Array.isArray(apps) || apps.length > MAX_APPS) {
    return { error: `need 0..${MAX_APPS} apps` };
  }
  for (const app of apps) {
    const valid =
      plain(app) &&
      Object.keys(app).length === 2 &&
      identities.includes(app.identity) &&
      typeof app.app === "string" &&
      NAME.test(app.app) &&
      !seen.has(`${app.identity}:${app.app}`);
    if (!valid) {
      return { error: `each app needs a declared "identity" and an "app" name matching ${NAME.source}, once` };
    }
    seen.add(`${app.identity}:${app.app}`);
  }
  return { identities, apps };
}

// Whether `query` carries the run's token, compared in constant time.
function hasRunToken(query) {
  const given = Buffer.from(query.get("token") ?? "", "utf8");
  const expected = Buffer.from(runToken, "utf8");
  return given.length === expected.length && timingSafeEqual(given, expected);
}

// Answers 403 and returns true for a request from another page, or without the run's token.
// A page of another origin can send a POST without CORS, and any local program can send
// one: the routes that change the rig refuse them before reading anything.
function refuseOutsider(req, res, query, route) {
  if (req.headers.origin !== undefined && !fromPage(req)) {
    req.resume();
    text(res, 403, `the rig serves ${route} to the test page only`);
    return true;
  }
  if (!hasRunToken(query)) {
    req.resume();
    text(res, 403, `the rig serves ${route} to this run's tests only`);
    return true;
  }
  return false;
}

// Enrolls the identities and approves the apps with the native enrollment program, under a fresh
// seed prefix, and answers with the JSON object it prints.
async function world(req, res, query) {
  if (refuseOutsider(req, res, query, "/rig/world")) return;
  const body = await readBody(req, MAX_WORLD_BODY);
  if (body === null) return text(res, 413, "body too large");
  const parsed = parseWorld(body);
  if (parsed.error) return text(res, 400, parsed.error);
  if (!enrollBin) return text(res, 500, "the rig has no enrollment program");

  const args = [
    "--dispatch-url", dispatchUrl,
    "--origin", origin,
    "--seed-prefix", randomBytes(16).toString("hex"),
  ];
  for (const name of parsed.identities) args.push("--identity", name);
  for (const { identity, app } of parsed.apps) args.push("--app", `${identity}:${app}`);

  const child = execFile(
    enrollBin,
    args,
    { encoding: "utf8", timeout: ENROLL_TIMEOUT_MS, maxBuffer: ENROLL_MAX_OUTPUT },
    (error, stdout, stderr) => {
      enrollChildren.delete(child);
      for (const line of stderr.split("\n")) if (line) log(`enroll: ${line}`);
      if (res.destroyed) {
        log("enrollment program stopped: the client left");
        return;
      }
      if (error) {
        log(`enrollment program failed: ${error.code ?? error.signal ?? error.message}`);
        return text(res, 500, "the enrollment program failed");
      }
      let output;
      try {
        output = JSON.parse(stdout);
      } catch {
        output = undefined;
      }
      if (output === null || typeof output !== "object" || Array.isArray(output)) {
        log("enrollment program printed no JSON object");
        return text(res, 500, "the enrollment program printed no JSON object");
      }
      answer(res, 200, "application/json", stdout);
    },
  );
  enrollChildren.add(child);
  // A client that gives up, such as on its own timeout, closes its connection: stop the
  // program rather than let it enroll for nobody.
  res.on("close", () => {
    if (enrollChildren.has(child)) child.kill("SIGTERM");
  });
}

// The fault a /rig/fault body describes, or null when it is not one.
function parseFault(body) {
  let request;
  try {
    request = JSON.parse(body.toString("utf8"));
  } catch {
    return null;
  }
  if (!plain(request)) return null;
  const { method, path, kind, ms, after = 0 } = request;
  const keys = Object.keys(request)
    .filter((key) => key !== "after")
    .sort()
    .join(" ");
  const valid =
    keys === (kind === "hold" ? "kind method ms path" : "kind method path") &&
    Number.isInteger(after) &&
    after >= 0 &&
    after <= MAX_FAULT_AFTER &&
    FAULT_METHODS.includes(method) &&
    FAULT_KINDS.includes(kind) &&
    validPath(path) &&
    (kind !== "hold" || (Number.isInteger(ms) && ms >= 1 && ms <= MAX_SLOW_MS));
  if (!valid) return null;
  return { method, path, kind, ms, after };
}

// Arms `fault`, or disarms with null, and forgets the request the last fault fired on.
function setFault(fault) {
  armedFault = fault;
  faultEpoch += 1;
  faultedRequest = null;
  faultResends = 0;
}

// Arms, reports or disarms the one fault for forwarded requests.
async function fault(req, res, query) {
  if (refuseOutsider(req, res, query, "/rig/fault")) return;
  if (req.method === "GET") {
    req.resume();
    return json(res, { armed: armedFault !== null, fired: faultsFired, resent: faultResends });
  }
  if (req.method === "DELETE") {
    req.resume();
    setFault(null);
    return json(res, { armed: false });
  }
  const body = await readBody(req, MAX_FAULT_BODY);
  if (body === null) return text(res, 413, "body too large");
  const parsed = parseFault(body);
  if (parsed === null) return text(res, 400, FAULT_ERROR);
  setFault(parsed);
  // The connections open now close, so the browser's next requests come on new ones, the
  // first request of which can fire the fault (see the header): the busy ones, this one
  // included, close after their answers, the idle ones now.
  for (const busy of inFlight) closeAfterAnswer(busy);
  for (const server of servers) server.closeIdleConnections();
  json(res, { armed: true });
}

// The variant and file name of a raw path `<prefix><variant>/<name>`, with the variant one of
// `variants` and the name one of HARNESS_FILES; otherwise null. The raw path is compared as
// it is, never decoded, so no spelling of it can name another file.
function harnessFile(path, prefix, variants) {
  if (harnessBundle === undefined || !path.startsWith(prefix)) return null;
  const parts = path.slice(prefix.length).split("/");
  if (parts.length !== 2) return null;
  const [variant, name] = parts;
  if (!variants.includes(variant) || !Object.hasOwn(HARNESS_FILES, name)) return null;
  return { variant, name };
}

// Answers a GET of one harness file, read from its folder now, with its variant's policy.
// `path` is the raw path without the query, for the log. Never rejects: an error is logged
// and cuts the connection.
async function serveHarness(req, res, path, { variant, name }) {
  try {
    req.resume();
    if (req.method !== "GET") return text(res, 405, "method not allowed", [["allow", "GET"]]);
    const file = HARNESS_FILES[name];
    let body;
    try {
      body = await readFile(join(file.folder === "www" ? HARNESS_WWW : harnessBundle, name));
    } catch {
      return text(res, 404, `the harness file ${name} is missing; is the bundle built?`);
    }
    const headers = [["cache-control", "no-store"], ["x-content-type-options", "nosniff"]];
    const policy = file.policy === null ? null : harnessPolicy(variant, file.policy);
    if (policy !== null) headers.push(["content-security-policy", policy]);
    // No CORS headers: only the harness's own origin loads its files, and the bundle holds
    // the run's token, which no other page may read.
    answer(res, 200, file.type, body, headers, { cors: false });
  } catch (error) {
    log(`${req.method} ${path}: ${error.message}`);
    cut(res);
  }
}

// The harness port's handler: the harness files and nothing else.
function handleHarness(req, res) {
  const target = req.url ?? "";
  const queryStart = target.indexOf("?");
  const path = queryStart < 0 ? target : target.slice(0, queryStart);
  res.on("close", () => {
    const code = res.headersSent ? res.statusCode : "no answer";
    log(`harness ${req.method} ${path} ${code}${res.writableFinished ? "" : " (connection closed early)"}`);
  });
  const file = harnessFile(path, "/harness/", HARNESS_VARIANTS);
  if (file === null) {
    req.resume();
    return text(res, 404, "no such harness file");
  }
  serveHarness(req, res, path, file);
}

// Makes the browser's connection of `res`, an answer in progress, close once the answer has
// ended, without cutting it: before the head is sent, the head says connection: close, and
// Node closes the connection after the answer; after, once the answer's last byte is handed
// to the connection, the rig stops reading from it, so that no request the browser sends on
// it later is parsed, then ends it and destroys it once that byte is written. A connection
// whose answer is already finished is idle, and closeIdleConnections closes it.
function closeAfterAnswer(res) {
  if (!res.headersSent) {
    res.shouldKeepAlive = false;
    return;
  }
  const socket = res.socket;
  if (!socket || socket.destroyed) return;
  const close = () => {
    socket.pause();
    socket.end(() => socket.destroy());
  };
  if (res.writableFinished) return close();
  res.once("finish", close);
}

function serveRig(req, res, path, query) {
  const file = harnessFile(path, "/rig/harness/", SAME_ORIGIN_VARIANTS);
  if (file !== null) {
    return serveHarness(req, res, path, file);
  }
  if (!Object.hasOwn(ROUTES, path)) {
    req.resume();
    return text(res, 404, "no such rig route");
  }
  const [methods, handler] = ROUTES[path];
  if (methods !== null && !methods.includes(req.method)) {
    req.resume();
    return text(res, 405, "method not allowed", [["allow", methods.join(", ")]]);
  }
  Promise.resolve(handler(req, res, query)).catch((error) => {
    log(`${req.method} ${path}: ${error.message}`);
    cut(res);
  });
}

// The armed fault when it matches this forwarded request, the first its connection carries
// (`firstOnConnection`), and let its "after" matching requests through already, disarmed;
// otherwise null.
function takeFault(req, path, firstOnConnection) {
  const armed = armedFault;
  if (armed === null || !firstOnConnection) return null;
  if (req.method !== armed.method || path !== armed.path) return null;
  if (armed.after > 0) {
    armed.after -= 1;
    return null;
  }
  armedFault = null;
  faultsFired += 1;
  log(`fault ${armed.kind} ${req.method} ${path}`);
  return armed;
}

// The fingerprint of a forwarded request, to recognize a browser's own resend of it: a
// SHA-256 of its method, raw request target, Dispatch request headers in order and body, the
// body read whole first. A Dispatch request's signature covers its timestamp, to the second,
// and its body's hash (Dispatch wire 7.1), so two requests the client signed in different
// seconds differ. The same request sent again within its second, and an unauthenticated read
// such as the public identity read, which carries no timestamp, are the same bytes, so a
// client's own retry of them counts too; the tests that check "resent" also check that the
// client sent the request once, by the forwarded counts. Returns {digest, body}, or null when
// the body is longer than MAX_ECHO_BODY. The digest is only compared, never logged or answered.
async function fingerprint(req) {
  const body = await readBody(req, MAX_ECHO_BODY);
  if (body === null) return null;
  const dispatchHeaders = rawPairs(req.rawHeaders).filter(([name]) =>
    ALLOW_HEADERS.includes(name.toLowerCase()),
  );
  const hash = createHash("sha256");
  hash.update(JSON.stringify([req.method, req.url, dispatchHeaders]));
  hash.update(body);
  return { digest: hash.digest(), body };
}

// Forwards a request to the service under its armed fault, if any. `methodHits` counts the
// request when it is sent on, or when the fault refuses it. The request the fault fires on,
// and any later one with its method and raw target, are read whole first and fingerprinted,
// so that a resend of the faulted request is counted (see the header).
function forwardWithFault(req, res, path, methodHits, firstOnConnection) {
  const armed = takeFault(req, path, firstOnConnection);
  const maybeResend =
    armed === null && faultedRequest?.method === req.method && faultedRequest.target === req.url;
  if (armed === null && !maybeResend) return forward(req, res, methodHits);
  if (armed?.kind === "refuse") methodHits.refused += 1;
  const epoch = faultEpoch;
  fingerprint(req).then(
    (print) => {
      if (res.destroyed) return;
      if (print === null) return text(res, 413, "body too large");
      if (armed === null) {
        if (epoch === faultEpoch && faultedRequest?.digest.equals(print.digest)) {
          faultResends += 1;
          log(`resend ${req.method} ${path}`);
        }
        return forward(req, res, methodHits, false, print.body);
      }
      if (epoch === faultEpoch) {
        faultedRequest = { method: req.method, target: req.url, digest: print.digest };
      }
      if (armed.kind === "refuse") return cut(res);
      if (armed.kind === "lose") return forward(req, res, methodHits, true, print.body);
      const timer = setTimeout(() => forward(req, res, methodHits, false, print.body), armed.ms);
      res.on("close", () => clearTimeout(timer));
    },
    () => {
      if (!res.destroyed) cut(res);
    },
  );
}

// Sends the request on to the service, counted in `methodHits.forwarded`, with `body` when the
// rig read it already, or else streaming it from the browser. With `lose`, the service's
// whole answer is read, so that it has acted, and the browser's connection is destroyed
// without a byte of it.
function forward(req, res, methodHits, lose = false, body = undefined) {
  methodHits.forwarded += 1;
  const upstream = http.request({
    host: "127.0.0.1",
    port: upstreamPort,
    method: req.method,
    path: req.url,
    headers: endToEndHeaders(req.rawHeaders).flat(),
    setHost: false,
    agent: upstreamAgent,
  });
  // The browser may close its connection before the service answers: a dropped call, a call
  // past its deadline, a held long poll it gives up. Then the service's request is stopped
  // and nothing is written to the closed answer, which would throw outside any handler. When
  // the service's answer breaks off first, the rig closes the browser's connection itself.
  let clientClosed = false;
  let upstreamBroke = false;
  res.on("close", () => {
    if (res.writableFinished) return;
    clientClosed = !upstreamBroke;
    upstream.destroy();
  });
  upstream.on("response", (reply) => {
    if (res.destroyed) {
      reply.resume();
      return;
    }
    if (lose) {
      reply.resume();
      return finished(reply, () => cut(res));
    }
    const head = [...serviceHeaders(reply.rawHeaders), ...corsHeaders(req)];
    res.writeHead(reply.statusCode, reply.statusMessage, head.flat());
    reply.once("error", () => {
      upstreamBroke = !clientClosed;
    });
    pipeline(reply, res, (error) => {
      // After the browser closed first, the error is the rig's own stop of the answer.
      if (!error || clientClosed) return;
      log(`upstream answer broke off: ${error.message}`);
      cut(res);
    });
  });
  upstream.on("error", (error) => {
    // After the browser closed first, the error is the rig's own stop of the request.
    if (res.destroyed) return;
    log(`upstream: ${error.message}`);
    cut(res);
  });
  if (body !== undefined) return upstream.end(body);
  pipeline(req, upstream, (error) => {
    if (error) upstream.destroy();
  });
}

// The CORS headers of a preflight, with the access-control-max-age its query asks for.
function preflightHeaders(query) {
  const maxAge = ["none", "0"].includes(query.get("max_age")) ? query.get("max_age") : "600";
  if (maxAge === "none") return PREFLIGHT_HEADERS;
  return [...PREFLIGHT_HEADERS, ["access-control-max-age", maxAge]];
}

function handle(req, res) {
  const target = req.url ?? "";
  const queryStart = target.indexOf("?");
  const path = queryStart < 0 ? target : target.slice(0, queryStart);
  const query = new URLSearchParams(queryStart < 0 ? "" : target.slice(queryStart + 1));
  inFlight.add(res);
  res.on("close", () => {
    inFlight.delete(res);
    const code = res.headersSent ? res.statusCode : "no answer";
    log(`${req.method} ${path} ${code}${res.writableFinished ? "" : " (connection closed early)"}`);
  });

  // While a fault is armed, no connection is kept for a next request, and a fault fires only
  // on the first request of a connection (see the header).
  if (armedFault !== null) res.shouldKeepAlive = false;
  const firstOnConnection = !usedConnections.has(req.socket);
  usedConnections.add(req.socket);

  // Decided on the raw path, so no spelling of a /rig/ path reaches the service.
  const forRig = Object.hasOwn(ROUTES, path) || path === "/rig" || path.startsWith("/rig/");
  const tags = path === "/rig/count" ? [] : [...new Set(query.getAll("tag"))];
  const counts = tags.map((tag) => entry(tagCounts, tag, newTagCount));
  for (const tagCount of counts) tagCount.requests += 1;
  const pathHit = forRig
    ? null
    : entry(pathHits, path, () => ({ preflights: 0, methods: new Map() }));
  if (req.method === "OPTIONS") {
    for (const tagCount of counts) tagCount.preflights += 1;
    if (pathHit !== null) pathHit.preflights += 1;
    req.resume();
    res.writeHead(204, corsHeaders(req, preflightHeaders(query)).flat());
    return res.end();
  }

  // Every other request is open until its connection closes: early when the client closes it
  // before the answer is finished, unless the rig destroyed it itself.
  const open = [...counts];
  let methodHits = null;
  if (pathHit !== null) {
    methodHits = entry(pathHit.methods, req.method, () => ({ forwarded: 0, refused: 0, open: 0 }));
    open.push(methodHits);
  }
  for (const counter of open) counter.open += 1;
  res.on("close", () => {
    for (const counter of open) counter.open -= 1;
    if (res.writableFinished || cutByRig.has(res)) return;
    for (const tagCount of counts) tagCount.closed_early += 1;
  });

  if (forRig) return serveRig(req, res, path, query);
  forwardWithFault(req, res, path, methodHits, firstOnConnection);
}

// One server per loopback address, with the same certificate and handler.
function serve(tls, address, listenOn, handler) {
  return new Promise((resolve, reject) => {
    const server = https.createServer(tls, handler);
    server.on("tlsClientError", (error, socket) => {
      log(`TLS client error: ${error.code ?? error.message}`);
      socket.destroy();
    });
    server.once("error", reject);
    server.listen(listenOn, address, () => {
      server.off("error", reject);
      server.on("error", (error) => fail(`serving on ${address}: ${error.message}`));
      servers.push(server);
      resolve(server);
    });
  });
}

// Serves `handler` on `listenOn` on 127.0.0.1 and ::1.
async function serveLoopback(tls, listenOn, handler) {
  try {
    await serve(tls, "127.0.0.1", listenOn, handler);
  } catch (error) {
    fail(`cannot serve on 127.0.0.1:${listenOn}: ${error.message}`);
  }
  try {
    await serve(tls, "::1", listenOn, handler);
  } catch (error) {
    // No IPv6 loopback address on this host: nothing can listen on [::1], and no browser
    // reaches localhost there.
    if (error.code !== "EADDRNOTAVAIL" && error.code !== "EAFNOSUPPORT") {
      fail(`cannot serve on [::1]:${listenOn}: ${error.message}`);
    }
    log(`warning: no IPv6 loopback address (${error.code}); serving on 127.0.0.1:${listenOn} only`);
  }
}

const tls = makeCertificate();
await serveLoopback(tls, listenPort, handle);
if (harnessPort !== undefined) {
  await serveLoopback(tls, harnessPort, handleHarness);
  log(`harness ready ${harnessOrigin}`);
}
log(`ready ${origin}`);

for (const signal of ["SIGINT", "SIGTERM"]) {
  process.on(signal, () => {
    for (const child of enrollChildren) child.kill("SIGTERM");
    process.exit(0);
  });
}
