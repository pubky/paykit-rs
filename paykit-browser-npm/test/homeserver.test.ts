import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { setImmediate as turn } from "node:timers/promises";
import { Client, resolvePubky, type PublicStorage } from "@synonymdev/pubky";
import { pubkyHomeserver, type PubkyClient, type PubkySdk } from "../src/homeserver.js";
import { deferred } from "./engine.js";
import { same } from "./typing.js";

const identity = "8pinxxgqs41n4aididenw5apqp1urfmzdztr8jt4abrkdn435ewo";
const path = "/pub/pubky-dispatch/v1/identity.json";
const url = "https://home.test/file";
const maxFileBytes = 524_288;

/** A reader whose client answers with `fetch`, and what the client was given. */
function reader(fetch: () => Promise<Response>) {
  const identifiers: string[] = [];
  const requests: { url: string; init: RequestInit }[] = [];
  const homeserver = pubkyHomeserver({
    client: {
      fetch: (url, init) => {
        requests.push({ url, init });
        return fetch();
      },
    },
    resolvePubky: (identifier) => {
      identifiers.push(identifier);
      return url;
    },
  });
  const get = async (limitMs = 10_000) => homeserver.get(identity, path, limitMs);
  return { get, identifiers, requests };
}

/** A reader that gets `response`. */
const answering = (response: Response) => reader(() => Promise.resolve(response));

/** A body that gives `chunks` as they are asked for, and then stalls. */
function stalling(...chunks: Uint8Array[]) {
  const seen = { pulls: 0, cancelled: 0 };
  const body = new ReadableStream<Uint8Array>(
    {
      pull(controller) {
        const chunk = chunks[seen.pulls];
        seen.pulls += 1;
        if (chunk) controller.enqueue(chunk);
        return chunk ? undefined : new Promise(() => {});
      },
      cancel() {
        seen.cancelled += 1;
      },
    },
    { highWaterMark: 0 },
  );
  return { body, seen };
}

/** That `read` fails with `code` or without one, and with nothing but a fixed text. */
async function fails(read: Promise<unknown>, code?: "Refused" | "Timeout" | "TooLarge") {
  const texts = {
    Refused: "the Homeserver refused access",
    Timeout: "the Homeserver took too long",
    TooLarge: "the file is too large",
  };
  await assert.rejects(read, (error) => {
    assert(error instanceof Error);
    assert.equal(error.message, code ? texts[code] : "the Homeserver can't be read");
    assert.deepEqual({ ...error }, code ? { code } : {});
    assert.equal(error.cause, undefined);
    return true;
  });
}

/** Whether the request of a reader was ended. */
const ended = ({ requests }: ReturnType<typeof reader>) => requests[0]?.init.signal?.aborted;

/** Make the timers of the code under test wait for `tick`. */
function stopClock(t: TestContext) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  return (ms: number) => t.mock.timers.tick(ms);
}

test("a file is read without cookies and past the HTTP cache", async () => {
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(Uint8Array.of(1, 2));
      controller.enqueue(Uint8Array.of(3));
      controller.close();
    },
  });
  const read = answering(new Response(body));
  assert.deepEqual(await read.get(), Uint8Array.of(1, 2, 3));
  assert.deepEqual(read.identifiers, [`pubky${identity}${path}`]);
  const [request, ...others] = read.requests;
  assert.deepEqual(others, []);
  assert.equal(request?.url, url);
  const { signal, ...options } = request.init;
  assert(signal instanceof AbortSignal);
  assert.deepEqual(options, { cache: "no-store", credentials: "omit" });
});

test("an empty file is a file", async () => {
  assert.deepEqual(await answering(new Response("")).get(), new Uint8Array());
  assert.deepEqual(await answering(new Response(null)).get(), new Uint8Array());
});

test("only a 404 is an absent file", async () => {
  assert.equal(await answering(new Response("not here", { status: 404 })).get(), null);
  await fails(answering(new Response("no", { status: 403 })).get(), "Refused");
  for (const status of [201, 204, 206, 302, 304, 400, 401, 408, 410, 413, 429, 500, 502, 503, 504]) {
    await fails(answering(new Response(null, { status })).get());
  }
  await fails(answering(Response.error()).get());
});

test("an answer that isn't read to its end is ended", async () => {
  for (const status of [403, 404, 500]) {
    const read = answering(new Response("text", { status }));
    await read.get().catch(() => undefined);
    assert.equal(ended(read), true, String(status));
  }
});

test("the error of a read that failed says nothing of the file", async () => {
  const secret = new Error(`no record of ${identity} for ${path}`, { cause: url });
  await fails(reader(() => Promise.reject(secret)).get());
  // A code of the SDK's own isn't one of the wallet's.
  const coded = Object.assign(new Error(path), { code: "Refused" });
  await fails(reader(() => Promise.reject(coded)).get());

  const broken = new ReadableStream({ start: (controller) => controller.error(secret) });
  await fails(answering(new Response(broken)).get());

  const client: PubkyClient = { fetch: () => Promise.reject(new Error("not reached")) };
  const resolvePubky = () => {
    throw secret;
  };
  await fails(Promise.resolve(pubkyHomeserver({ client, resolvePubky }).get(identity, path, 1)));
});

test("the largest file is taken, and a larger one is cancelled as it comes", async () => {
  const largest = new Uint8Array(maxFileBytes).fill(7);
  assert.deepEqual(await answering(new Response(largest)).get(), largest);

  const one = Uint8Array.of(1);
  for (const headers of [{}, { "content-length": "1" }, { "content-length": "0" }]) {
    const { body, seen } = stalling(largest, one, one, one);
    await fails(answering(new Response(body, { headers })).get(), "TooLarge");
    assert.equal(seen.cancelled, 1);
    assert(seen.pulls < 4, "read on past the limit");
  }
});

test("a header that names a larger file doesn't refuse a small one", async () => {
  const headers = { "content-length": String(maxFileBytes + 1) };
  assert.deepEqual(
    await answering(new Response(Uint8Array.of(1), { headers })).get(),
    Uint8Array.of(1),
  );
});

test("a stalled lookup ends at the limit", async (t) => {
  const tick = stopClock(t);
  const read = reader(() => new Promise(() => {}));
  const got = read.get(500);
  let settled = false;
  got.catch(() => (settled = true));
  tick(499);
  await turn();
  assert.equal(settled, false);
  assert.equal(ended(read), false);
  tick(1);
  await fails(got, "Timeout");
  assert.equal(ended(read), true);
});

test("no read takes longer than ten seconds", async (t) => {
  const tick = stopClock(t);
  const got = reader(() => new Promise(() => {})).get(60_000);
  tick(10_000);
  await fails(got, "Timeout");
});

test("a stalled body ends at the limit, which the lookup counts towards", async (t) => {
  const tick = stopClock(t);
  const { body, seen } = stalling(Uint8Array.of(1));
  const response = deferred<Response>();
  const got = reader(() => response.promise).get(500);
  tick(300);
  response.resolve(new Response(body));
  await turn();
  assert.equal(seen.pulls, 2);
  tick(200);
  await fails(got, "Timeout");
  assert.equal(seen.cancelled, 1);
});

test("an answer after the limit isn't read", async (t) => {
  const tick = stopClock(t);
  const { body, seen } = stalling(Uint8Array.of(1));
  const response = deferred<Response>();
  const got = reader(() => response.promise).get(500);
  tick(500);
  await fails(got, "Timeout");
  response.resolve(new Response(body));
  await turn();
  assert.deepEqual(seen, { pulls: 0, cancelled: 1 });
});

test("a failure after the limit goes nowhere", async (t) => {
  const tick = stopClock(t);
  const unhandled = t.mock.fn();
  process.on("unhandledRejection", unhandled);
  t.after(() => process.off("unhandledRejection", unhandled));
  const late = deferred<void>();
  const got = reader(async () => {
    await late.promise;
    throw new Error(url);
  }).get(500);
  tick(500);
  await fails(got, "Timeout");
  late.resolve();
  await turn();
  assert.equal(unhandled.mock.callCount(), 0);
});

test("no timer is left after a read", async (t) => {
  const cleared = t.mock.method(globalThis, "clearTimeout");
  await answering(new Response("")).get();
  await fails(reader(() => Promise.reject(new Error())).get());
  assert.equal(cleared.mock.callCount(), 2);
});

// The package itself, as far as it goes without a network. It compiles only if its types fit.

const sdk: PubkySdk = { client: new Client(), resolvePubky };
// Its storage reads take no options, so they don't fit.
same<PublicStorage extends PubkyClient ? true : false, false>(true);

test("the client of the SDK passes on how to read", async (t) => {
  const requests: Request[] = [];
  t.mock.method(globalThis, "fetch", (request: Request) => {
    requests.push(request);
    return Promise.resolve(new Response("text"));
  });
  // It looks up no host that has an ordinary name.
  const homeserver = pubkyHomeserver({ ...sdk, resolvePubky: () => url });
  const file = await homeserver.get(identity, path, 10_000);
  assert.deepEqual(file, new TextEncoder().encode("text"));
  assert.equal(requests.length, 1);
  assert.equal(requests[0]?.url, url);
  assert.equal(requests[0].cache, "no-store");
  assert.equal(requests[0].credentials, "omit");
  // The signal of the request follows the one it was given.
  assert.equal(requests[0].signal.aborted, true);
});

test("the SDK resolves what a file is asked for by", async () => {
  const urls: string[] = [];
  const client: PubkyClient = {
    fetch: (url) => {
      urls.push(url);
      return Promise.resolve(new Response(null, { status: 404 }));
    },
  };
  const homeserver = pubkyHomeserver({ ...sdk, client });
  assert.equal(await homeserver.get(identity, path, 10_000), null);
  assert.deepEqual(urls, [`https://_pubky.${identity}/storage/${identity}${path}`]);
  await fails(Promise.resolve(homeserver.get("not-an-identity", path, 10_000)));
  assert.equal(urls.length, 1);
});
