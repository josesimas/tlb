# Universal LLM-backed backend: design notes

A universal backend for web applications with no predefined API. The API is created as client applications call it, by an LLM agent behind the gateway.

The idea is viable only if the agent acts as a **compiler of the API rather than its runtime**. Having it answer every request live is slow, expensive and inconsistent; having it write the endpoint the first time a call arrives gives an ordinary backend that happens to write itself.

## How it works

1. A client calls something that doesn't exist yet, e.g. `POST /todos {title: "buy milk"}`.
2. A gateway looks the route up in a contract registry and misses.
3. The agent reads the request, the existing schema and the existing contracts, then writes a migration, a handler and a test, and registers them.
4. The handler runs and responds. Every later call to that route runs the generated code with no LLM involved.

The registry (an OpenAPI spec, migrations and handler code, kept in git) is the real product. It is reviewable, diffable and can be ejected as a normal backend.

## The hard problems

- **Security:** the one that decides the design. The client is untrusted, so if clients define the API, an attacker can simply call `GET /users/passwords`. Two modes are needed: a dev mode where the API is malleable, and a locked production mode where unknown calls are rejected. Authorization rules (who owns what, which roles exist) cannot be inferred from calls and must be declared by a human.
- **Ambiguous intent:** a `GET /orders` before anything was ever written gives the agent nothing to infer a shape from. A client SDK that passes the expected type helps, e.g. `backend.call<Todo[]>("list my todos")`, and so does letting the agent read the frontend source.
- **Invisible logic:** client calls reveal the data interface, not the side effects such as sending an email, charging a card, enforcing invariants or running scheduled jobs. These need a separate channel, such as a plain-language app description.
- **Schema drift:** early guesses will be wrong (a `done` boolean that later becomes a `status` enum). Either start with flexible document storage and harden it later, or have the agent write real migrations.
- **Consistency:** once a contract exists it must freeze, and changes should be explicit versions rather than silent reinterpretation.
- **Generated code safety:** handlers need a sandbox and a restricted database handle, and request payloads are a prompt-injection surface during generation.
- **First-call latency:** generating an endpoint takes seconds, which is fine in dev. Pre-warm by statically analysing the frontend or running its test suite.

## Where it fits

It sits between Firebase/Supabase (generic backend, client-driven, human-written rules) and mock servers (shape inferred, no real logic). The strongest positioning is "the frontend is the spec": frontend-first prototyping, internal tools, and AI-generated apps where a coding agent needs a backend to appear on demand. It is weakest for anything with heavy server-side business rules.

## Decisions that shape it

- **Protocol:** REST-style guessing works with any existing client, while an intent-style SDK carries much more signal. Support plain HTTP and add optional type and intent hints.
- **Storage:** start with SQLite plus agent-written migrations, which is simple and inspectable.
- **Audience:** developers prototyping, or non-developers who never look at the generated code. This changes how much review and UI is needed.

## Implementation language

Rust/Axum works as the host: the dynamic part doesn't have to be Rust. Axum owns the gateway, auth, registry and database pool, and the generated handlers run in something embedded inside it.

| Option | How it works | Pros | Cons |
|---|---|---|---|
| **Declarative handlers** | Agent emits data, not code: input schema, parameterized SQL, output mapping. Rust interprets it. | Fastest, safest, trivially reviewable; no sandbox needed | Only covers CRUD-shaped endpoints |
| **Embedded JS** (`rquickjs`, or `deno_core` for V8) | Agent writes a JS function; the host exposes a small API such as `db.query()` | LLMs write JS very well; instant load; sandboxed by default, since the script only sees what is exposed | QuickJS is slow for heavy compute; V8 is a heavy dependency |
| **WASM** (`wasmtime`) | Handlers compiled to WASM modules with capability-based access | Strongest isolation, with fuel and memory limits | Needs a compile step per handler; a toolchain must live on the server |
| **Embedded scripting** (Lua via `mlua`, Rhai) | Same as JS, with a smaller runtime | Tiny, easy to embed | LLMs are less reliable in Rhai; Lua is fine but has a poorer ecosystem |
| **Generated Rust** | Agent writes Rust, then recompile and restart, or load a dylib | Native speed, one language | Compile takes many seconds or more; dylib loading is unsafe and fragile |
| **Sidecar runtime** | Axum proxies to Deno/Node worker processes | Full ecosystem (npm, etc.) | Two runtimes to operate; IPC overhead |

### Recommended approach

Two tiers inside one Axum binary:

1. **Declarative first.** Most endpoints an app creates are "validate, run SQL, shape the result". Storing those as a spec means no generated code runs at all, and the security review becomes reading SQL.
2. **Embedded JS as the escape hatch.** When an endpoint needs real logic, the agent writes a JS handler instead. Start with `rquickjs` (small dependency, per-request memory and time limits) and move to `deno_core` only if performance demands it.

Generated Rust is still useful, but as an **eject target** rather than the runtime: once an API stabilises, the agent can translate the registry into a normal static Axum project.

WASM only becomes the right choice if untrusted tenants share one process and hard isolation guarantees are needed.

## Minimal prototype

A catch-all HTTP server, SQLite, a registry folder, an agent call on a route miss, and a todo frontend to drive it.
