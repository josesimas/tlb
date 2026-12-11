// Every call the page makes to the backend, through the SDK. Nothing here was agreed with a
// backend beforehand: each function names the endpoint it wants, says in a sentence what it
// should do, and gives the shape it expects back. In explore mode TLB compiles the endpoint
// on the first call; after that the hints are ignored.

import { createClient, TlbError, type Answer, type CallOptions, type Schema } from "../../../sdk/tlb.ts";

export { TlbError };

export interface Todo {
  id: number;
  title: string;
  done: boolean;
  created_at: string;
}

export interface Summary {
  total: number;
  done: number;
}

const TODO: Schema = {
  type: "object",
  required: ["id", "title", "done", "created_at"],
  properties: {
    id: { type: "integer" },
    title: { type: "string" },
    done: { type: "boolean" },
    created_at: { type: "string" },
  },
};

const SUMMARY: Schema = {
  type: "object",
  required: ["total", "done"],
  properties: {
    total: { type: "integer" },
    done: { type: "integer" },
  },
};

/** One call, as the page shows it. */
export interface Record {
  method: string;
  path: string;
  status: number;
  ms: number;
  contract: string | null;
  compiled: boolean;
  error?: string;
}

/** The people the page can be. On a developer's machine TLB takes the header's word for it. */
export const USERS = [
  { id: "7", name: "Alice" },
  { id: "8", name: "Bob" },
];

export class Api {
  private readonly tlb;

  constructor(
    user: string,
    private readonly report: (record: Record) => void,
    private readonly waiting: (path: string | null) => void,
  ) {
    this.tlb = createClient({ url: "/api", headers: { "TLB-Dev-User": user } });
  }

  /** Makes a call and tells the page what the backend did with it. */
  private async call<T>(method: string, path: string, body?: unknown, options?: CallOptions): Promise<T> {
    const shown = path + query(options);
    const started = performance.now();
    // A call that takes this long is being compiled; say so rather than look stuck.
    const slow = setTimeout(() => this.waiting(`${method} ${shown}`), 400);
    const record = { method, path: shown, status: 0, contract: null, compiled: false };
    try {
      const answer: Answer<T> = await this.tlb.call<T>(method, path, body, options);
      this.report({ ...record, status: answer.status, contract: answer.contract, compiled: answer.compiled, ms: performance.now() - started });
      return answer.data;
    } catch (e) {
      const status = e instanceof TlbError ? e.status : 0;
      const error = e instanceof TlbError ? `${e.code}: ${e.message}` : String(e);
      this.report({ ...record, status, error, ms: performance.now() - started });
      throw e;
    } finally {
      clearTimeout(slow);
      this.waiting(null);
    }
  }

  list(filter: "all" | "open" | "done"): Promise<Todo[]> {
    // Left out for "all", so the first call compiles the plain list and the filter extends it.
    // The intent only mentions done when it is sent: the compiler can bind only what it sees.
    const all = filter === "all";
    return this.call<Todo[]>("GET", "/todos", undefined, {
      query: { done: all ? undefined : filter === "done" },
      intent: all
        ? "my todos, newest first"
        : "my todos, newest first; done, when it is given, keeps only the todos whose done flag matches it",
      returns: { type: "array", items: TODO },
    });
  }

  add(title: string): Promise<Todo> {
    return this.call<Todo>("POST", "/todos", { title }, { intent: "add a todo, not done yet", returns: TODO });
  }

  /** Changes what is given and leaves the rest. */
  update(id: number, change: { title?: string; done?: boolean }): Promise<Todo> {
    return this.call<Todo>("PATCH", `/todos/${id}`, change, {
      intent: "change the title or the done flag of one of my todos; a field left out stays as it is",
      returns: TODO,
    });
  }

  remove(id: number): Promise<null> {
    return this.call<null>("DELETE", `/todos/${id}`, undefined, { intent: "delete one of my todos" });
  }

  summary(): Promise<Summary> {
    return this.call<Summary>("GET", "/todos/summary", undefined, {
      intent: "how many todos I have in total and how many of them are done",
      returns: SUMMARY,
    });
  }
}

function query(options?: CallOptions): string {
  const pairs = Object.entries(options?.query ?? {}).filter(([, value]) => value !== undefined && value !== null);
  return pairs.length ? "?" + pairs.map(([name, value]) => `${name}=${value}`).join("&") : "";
}
