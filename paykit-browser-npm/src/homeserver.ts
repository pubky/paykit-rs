import type { HomeserverErrorCode, WalletHomeserver } from "./types/host.js";

/** What `pubkyHomeserver` uses of a `Client` of `@synonymdev/pubky`. */
export interface PubkyClient {
  /** Fetch `url`, whose host may be a Pubky ID. */
  fetch(url: string, init: RequestInit): Promise<Response>;
}

/** What `pubkyHomeserver` takes from your own copy of `@synonymdev/pubky`. */
export interface PubkySdk {
  /** A `Client`, such as `new Pubky().client`. */
  readonly client: PubkyClient;
  /** The function `resolvePubky`, which gives the URL of a file. */
  readonly resolvePubky: (identifier: string) => string;
}

/** The longest that a read takes, in milliseconds. The wallet waits no longer either. */
const longestReadMs = 10_000;

/** The largest file that the wallet takes of a Homeserver, in bytes. */
const maxFileBytes = 524_288;

const failures: Readonly<Record<HomeserverErrorCode, string>> = {
  Refused: "the Homeserver refused access",
  Timeout: "the Homeserver took too long",
  TooLarge: "the file is too large",
};

/**
 * The reads of Homeservers for `WalletHost.homeserver`, with `client` and `resolvePubky` of your own copy
 * of `@synonymdev/pubky`. Made for its version 0.20.0.
 *
 * It asks for a file without cookies, and past the browser's HTTP cache. Only an HTTP 404 is an absent
 * file.
 *
 * The client looks a Homeserver up at pkarr relays, over HTTPS with the certificates that browsers trust
 * (WebPKI). Your page's Content Security Policy must allow the relays and the Homeservers. The client
 * also keeps the pkarr records it found, in a cache of its own. So for a while after a user moved, a read
 * can still go to their earlier Homeserver.
 */
export function pubkyHomeserver({ client, resolvePubky }: PubkySdk): WalletHomeserver {
  /** The file, `null` for none, or the code of a failure that has one. It throws for the others. */
  const read = async (
    identifier: string,
    signal: AbortSignal,
  ): Promise<Uint8Array | null | HomeserverErrorCode> => {
    // The storage reads of the SDK take no such options, and its `fetch` sends cookies without them.
    const options: RequestInit = { cache: "no-store", credentials: "omit", signal };
    const { status, body } = await client.fetch(resolvePubky(identifier), options);
    if (status === 404) return null;
    if (status === 403) return "Refused";
    if (status !== 200) throw new Error("no file");
    return body ? download(body, signal) : new Uint8Array();
  };

  return {
    async get(identity, path, limitMs) {
      const ending = new AbortController();
      let timer: ReturnType<typeof setTimeout> | undefined;
      // The signal alone isn't enough: the client looks up the Homeserver without it.
      const timeout = new Promise<"Timeout">((resolve) => {
        timer = setTimeout(() => resolve("Timeout"), Math.min(limitMs, longestReadMs));
      });
      // What was thrown stays here, as its text can name the file and whose it is.
      const outcome = await Promise.race([
        read(`pubky${identity}${path}`, ending.signal),
        timeout,
      ]).catch(() => undefined);
      clearTimeout(timer);
      // Nothing takes the rest of an answer that wasn't read to its end.
      ending.abort();
      if (outcome === undefined) throw new Error("the Homeserver can't be read");
      if (typeof outcome !== "string") return outcome;
      throw Object.assign(new Error(failures[outcome]), { code: outcome });
    },
  };
}

/** All of `body`. It is cancelled once it is too large, whatever its headers say, or `signal` aborts. */
async function download(
  body: ReadableStream<Uint8Array>,
  signal: AbortSignal,
): Promise<Uint8Array | "TooLarge"> {
  const chunks: Uint8Array[] = [];
  let size = 0;
  const sink = new WritableStream<Uint8Array>({
    write(chunk) {
      size += chunk.byteLength;
      if (size > maxFileBytes) throw new Error(failures.TooLarge);
      chunks.push(chunk);
    },
  });
  try {
    await body.pipeTo(sink, { signal });
  } catch (error) {
    if (size > maxFileBytes) return "TooLarge";
    throw error;
  }
  const file = new Uint8Array(size);
  let end = 0;
  for (const chunk of chunks) {
    file.set(chunk, end);
    end += chunk.byteLength;
  }
  return file;
}
