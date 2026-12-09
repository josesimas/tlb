// A small client for TLB. It is plain fetch with three conveniences: the hints that help a
// first call compile, the caller's token, and errors as values with their code.
//
//   const tlb = createClient({ url: "http://127.0.0.1:7884", token: () => session.token });
//   const todos = await tlb.get<Todo[]>("/todos", {
//     query: { done: false },
//     intent: "my open todos, newest first",
//     returns: TodoList,          // a JSON Schema, e.g. from zod or typebox
//   });
//
// Hints only matter on the call that compiles the endpoint; on every later call the server
// ignores them, so they can stay in the code.

/** A JSON Schema. */
export type Schema = Record<string, unknown>;

export interface ClientOptions {
  /** Where TLB answers. */
  url: string;
  /** The caller's signed token, or a function that gives the current one. */
  token?: string | (() => string | undefined | Promise<string | undefined>);
  /** Headers for every call, such as `TLB-Dev-User` on a developer's machine. */
  headers?: Record<string, string>;
  /** The fetch to use; the global one by default. */
  fetch?: typeof fetch;
}

export interface CallOptions {
  /** Query parameters. Ones that are undefined or null are left out. */
  query?: Record<string, string | number | boolean | null | undefined>;
  /** One sentence on what the call should do. */
  intent?: string;
  /** The JSON Schema of the response expected. */
  returns?: Schema;
  /** Says an unusual path is meant, when the server would take it for a slip. */
  create?: boolean;
  headers?: Record<string, string>;
  signal?: AbortSignal;
}

/** What came back, and what the server said about it. */
export interface Answer<T> {
  data: T;
  status: number;
  /** The contract that answered, such as `todos.list@1.2`. */
  contract: string | null;
  /** Whether this call compiled or extended the contract. */
  compiled: boolean;
}

/** An error answer: `code` is what to branch on. */
export class TlbError extends Error {
  readonly status: number;
  readonly code: string;
  /** More about the failure, such as each input error. */
  readonly details?: unknown;
  /** The path that was probably meant. */
  readonly didYouMean?: string;

  constructor(status: number, code: string, message: string, details?: unknown, didYouMean?: string) {
    super(message);
    this.name = "TlbError";
    this.status = status;
    this.code = code;
    this.details = details;
    this.didYouMean = didYouMean;
  }
}

export interface Client {
  get<T = unknown>(path: string, options?: CallOptions): Promise<T>;
  post<T = unknown>(path: string, body?: unknown, options?: CallOptions): Promise<T>;
  put<T = unknown>(path: string, body?: unknown, options?: CallOptions): Promise<T>;
  patch<T = unknown>(path: string, body?: unknown, options?: CallOptions): Promise<T>;
  delete<T = unknown>(path: string, options?: CallOptions): Promise<T>;
  /** Any call, with the status and the server's headers about it. */
  call<T = unknown>(method: string, path: string, body?: unknown, options?: CallOptions): Promise<Answer<T>>;
}

export function createClient(client: ClientOptions): Client {
  const base = client.url.replace(/\/+$/, "");
  const send = client.fetch ?? fetch;

  async function call<T>(method: string, path: string, body?: unknown, options: CallOptions = {}): Promise<Answer<T>> {
    const query = new URLSearchParams();
    for (const [name, value] of Object.entries(options.query ?? {})) {
      if (value !== undefined && value !== null) query.set(name, String(value));
    }
    const search = query.toString();
    const headers: Record<string, string> = { ...client.headers, ...options.headers };
    const token = typeof client.token === "function" ? await client.token() : client.token;
    if (token) headers["Authorization"] = `Bearer ${token}`;
    // A header carries plain ASCII: other characters in the intent become "?", and in the
    // schema they are written as JSON escapes, which lose nothing.
    if (options.intent) headers["TLB-Intent"] = options.intent.replace(/[^\x20-\x7e]/g, "?");
    if (options.returns) headers["TLB-Returns"] = JSON.stringify(options.returns).replace(/[^\x20-\x7e]/g, (c) => "\\u" + c.charCodeAt(0).toString(16).padStart(4, "0"));
    if (options.create) headers["TLB-Create"] = "true";
    if (body !== undefined) headers["Content-Type"] = "application/json";

    const response = await send(`${base}${path}${search ? `?${search}` : ""}`, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: options.signal,
    });
    const text = await response.text();
    let data: unknown = null;
    if (text) {
      try {
        data = JSON.parse(text);
      } catch {
        throw new TlbError(response.status, "bad_response", "The server's answer isn't JSON.");
      }
    }
    if (!response.ok) {
      const error = (data as { error?: { code?: string; message?: string; details?: unknown; did_you_mean?: string } } | null)?.error;
      throw new TlbError(
        response.status,
        error?.code ?? "unknown",
        error?.message ?? `The server answered ${response.status}.`,
        error?.details,
        error?.did_you_mean,
      );
    }
    return {
      data: data as T,
      status: response.status,
      contract: response.headers.get("TLB-Contract"),
      compiled: response.headers.get("TLB-Compiled") === "true",
    };
  }

  const data = <T>(answer: Promise<Answer<T>>) => answer.then((a) => a.data);
  return {
    call,
    get: (path, options) => data(call("GET", path, undefined, options)),
    post: (path, body, options) => data(call("POST", path, body, options)),
    put: (path, body, options) => data(call("PUT", path, body, options)),
    patch: (path, body, options) => data(call("PATCH", path, body, options)),
    delete: (path, options) => data(call("DELETE", path, undefined, options)),
  };
}
