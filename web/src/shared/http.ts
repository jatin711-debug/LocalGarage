/** A failed request, with what the daemon said about it. */
export class RequestError extends Error {
  constructor(
    message: string,
    readonly status: number,
    /** Stable name of the problem, such as `busy`. */
    readonly kind: string,
  ) {
    super(message);
  }
}

export async function responseError(response: Response): Promise<RequestError> {
  let message = `${response.status} ${response.statusText}`;
  let kind = "";
  try {
    const body = await response.json();
    message = body.error || message;
    kind = body.kind || "";
  } catch (_) {
    // A proxy in between answers in its own words.
  }
  return new RequestError(message, response.status, kind);
}

export const SESSION_ENDED = "Your session has ended. Sign in again.";

/** Whether the answer means that nobody is signed in any more, as opposed to a wrong password. */
export function endsSession(path: string, status: number): boolean {
  return status === 401 && path !== "/v1/auth/login" && path !== "/v1/auth/me";
}

/** 128 random bits. `crypto.randomUUID` is missing on pages that came over plain HTTP. */
export function randomId(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

const RETRY_DELAYS_MS = [1000, 2000, 5000, 10000, 20000];

/** Whether the same request can work a moment later: no answer, or "not now". */
function passes(cause: unknown): boolean {
  if (cause instanceof RequestError) return cause.status === 502 || cause.status === 503 || cause.status === 504;
  // What `fetch` throws when there is no connection.
  return cause instanceof TypeError;
}

/** Repeat a request that may safely be repeated until the connection is back. */
export async function retrying<T>(send: () => Promise<T>): Promise<T> {
  for (const delay of RETRY_DELAYS_MS) {
    try {
      return await send();
    } catch (cause) {
      if (!passes(cause)) throw cause;
      await new Promise((resolve) => setTimeout(resolve, delay));
    }
  }
  return send();
}

/**
 * After signing in over plain HTTP: whether the browser kept the session. It
 * drops a cookie marked secure without a word, and every request after that
 * would fail as if nobody had signed in.
 */
export async function checkSessionKept(request: (path: string) => Promise<unknown>): Promise<void> {
  if (location.protocol === "https:") return;
  try {
    await request("/v1/auth/me");
  } catch (cause) {
    if (cause instanceof RequestError && cause.status === 401) {
      throw new Error("The browser does not keep the session because this page is not encrypted. Use HTTPS, or start the daemon with --allow-insecure-cookies on a network you trust.");
    }
    throw cause;
  }
}
