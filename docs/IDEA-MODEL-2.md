# Universal backend: an API that is created as clients call it

The idea: a backend for web applications with no predefined API. Endpoints come into existence as client applications call them, with an LLM agent behind the API deciding what each call means.

The idea is workable, but the version worth building is "LLM as a just-in-time compiler for the backend", not "LLM answers every request". The client can define the *shape* of the API, but it can't be allowed to define the *rules*.

## Two ways to build it

| | LLM in the hot path | LLM as compiler |
|---|---|---|
| **How it works** | Every request is interpreted by the agent, which reads and writes state directly | An unknown route triggers the agent once; it writes a handler, schema and spec entry, and plain code serves from then on |
| **Latency and cost** | Seconds and tokens on every call | Slow on first call only, then normal |
| **Consistency** | The same request can behave differently twice | Deterministic once generated |
| **Debuggability** | Nothing to inspect | Generated code you can read, test and commit |

The first makes a fun demo (people built toy "the LLM is the backend" todo apps in 2023) but is not a real backend. The second is the one to pursue.

## How the compiler version would work

1. A catch-all router looks the request up in a registry of known endpoints.
2. On a hit, it runs the stored handler in a sandbox with a narrow capability API: database, auth context, nothing else.
3. On a miss, the agent gets the request, the current schema and the existing endpoints. It produces a handler, a migration, an OpenAPI entry and a test.
4. The output is validated, registered, and then executed.

Starting storage as schemaless documents (JSON columns) lets a new field from the client avoid a migration. The agent can promote hot fields to real columns and indexes later.

## Hard problems

- **Security:** if the client defines the API, so does an attacker. `POST /api/make-me-admin` or `GET /users?include=password_hash` are "new endpoints" too. Authorization has to come from a human-written policy, never be inferred from requests. Request bodies are also a prompt injection channel into the agent.
- **Invisible intent:** a request shows the shape of data, not server-side rules. "Price is computed server-side", "send an email on signup" and "only the owner may delete" need a side channel: a short rules file, intent hints, or letting the agent read the frontend source.
- **Typos become features:** `/api/todoss` silently creates a new collection. The agent needs a "did you mean" refusal path, not only a create path.
- **Contract drift:** once an endpoint exists it is a contract. The agent must extend it, not reinterpret it, when a slightly different request arrives.
- **Production:** a self-modifying backend in production is hard to defend. You need two modes: *explore* in development, where misses generate code, and *frozen* in production, where misses return 404.

## Where the value is

Plain CRUD is already solved without an LLM: Firebase, Supabase, PocketBase and PostgREST are "universal backends". The LLM earns its place on the rest:

- Business actions, such as `POST /orders/123/refund`.
- Aggregate and derived endpoints, such as `GET /dashboard/summary`.
- Validation, and the rules from the side channel.

The strongest pitch is frontend-first development: you write the UI, the backend crystallises behind it, and you end up with an ordinary, ejectable codebase and OpenAPI spec.

## Implementation language

Rust/Axum works fine as the host: the dynamic part doesn't have to be Rust, it only has to be something the Axum process can load and run at runtime. The recommendation is **Axum + declarative handlers (JSON Schema + SQL) with an embedded JavaScript engine as the escape hatch**.

### Options for the dynamic part

| Option | How it works | Pros | Cons |
|---|---|---|---|
| **Declarative handlers** | Agent emits data, not code: an input schema, parameterised SQL statements and a response mapping, which Rust interprets | Safest, easiest to audit and validate, no sandbox needed | Can't express arbitrary logic |
| **Embedded JavaScript** (`rquickjs`, or `deno_core` for V8) | Agent writes a JS handler; the host exposes a small API such as `db.query` and `auth.user` | LLMs write JS very well; real sandbox; loads in milliseconds | `deno_core` is a heavy dependency; QuickJS is slower than V8 |
| **Embedded Lua** (`mlua`) | Same model, with Lua handlers | Tiny, fast, easy to sandbox | LLMs are weaker at Lua; thinner ecosystem |
| **Rhai / Starlark** | Rust-native scripting languages | Simple embedding | Models have seen little of them, so expect more generation errors |
| **WASM** (`wasmtime`, or Extism on top) | Agent writes Rust (or JS), you compile it to WASM and load the module | Strongest isolation; handlers can be real Rust | Needs a compiler toolchain on the server; the compile step is slow |
| **Native Rust plugins** (`libloading`) | Compile a dynamic library and load it | Full speed | No stable ABI, no sandbox, a bad handler crashes the server |

Leaving Rust entirely is also an option: TypeScript on Deno or Bun gives you dynamic `import()` for free and is the fastest route to a prototype, at the cost of the Rust host.

### Why that combination

- **Most endpoints are just queries.** A validated input schema plus SQL covers CRUD, filters and aggregates, and it is much easier to check for safety than code.
- **JavaScript handles the rest.** Business actions with branching logic go to a JS handler that can only touch what the host exposes.
- **Rust still pays off at freeze time.** In frozen mode the agent can translate the stable handlers into ordinary Axum routes and compile them in, so the dynamic layer exists only while exploring.

Start with `rquickjs` over `deno_core` for build simplicity. Its current state on Windows MSVC is unchecked, so verify that before committing.

## A first prototype

A small Axum server is enough:

- SQLite for storage, with JSON columns for the schemaless documents.
- A catch-all route that looks requests up in a file-based handler registry.
- Declarative handlers (JSON Schema + SQL) interpreted by the host, with `rquickjs` for the handlers that need logic.
- A rules file the agent reads for the server-side rules the client can't express.
- An explore/frozen switch, where frozen simply returns 404 on a miss.

Pair it with a demo frontend that calls endpoints that don't exist yet. That would show quickly how good the inference is and how painful the first-call latency feels. Translating frozen handlers into native Axum routes can wait until after the prototype.
