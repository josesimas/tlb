# TLB design: the interface between client applications and the data store

TLB (The Living Backend) is a backend for web applications with no predefined API. Client
applications call the endpoints they need, and the endpoints come into existence behind them.
The data lives in TUD, the universal database (`E:\Projects\tud`).

This document covers one part of that system: the layer between the client applications and the
data store. It merges the three exploration documents in this folder
([model 1](IDEA-MODEL-1.md), [model 2](IDEA-MODEL-2.md), [model 3](IDEA-MODEL-3.md)) into one
design and fits it to what TUD provides today.

## Contents

1. [The design in one page](#1-the-design-in-one-page)
2. [What the three opinions contribute](#2-what-the-three-opinions-contribute)
3. [System overview](#3-system-overview)
4. [The client-facing interface](#4-the-client-facing-interface)
5. [Contracts](#5-contracts)
6. [Request paths](#6-request-paths)
7. [The TUD interface](#7-the-tud-interface)
8. [Compiling a contract](#8-compiling-a-contract)
9. [Policy and rules](#9-policy-and-rules)
10. [Modes](#10-modes)
11. [The registry on disk](#11-the-registry-on-disk)
12. [Logic beyond SQL](#12-logic-beyond-sql)
13. [Build order](#13-build-order)
14. [Open questions](#14-open-questions)

## 1. The design in one page

- **The model compiles the API. It does not serve it.** An unknown call triggers one compilation
  that produces a *contract*. Every later call to that endpoint runs the contract with no model
  involved. All three documents reach this conclusion.
- **A contract is data, not code.** It holds an input schema, one or more parameterised SQL
  statements and an output mapping. A Rust interpreter runs it. Code (embedded JavaScript) is a
  later escape hatch for the few endpoints SQL can't express.
- **Clients speak plain HTTP.** Any existing frontend works unchanged. Optional hints (an intent
  sentence, an expected return type) improve the first compilation but are never required.
- **Clients define the shape of the API, never its rules.** Who may read or change what comes
  from a policy file a person wrote. A deterministic layer enforces it, and the model can't
  override it.
- **TUD compiles, TLB serves.** TLB does not run a second agent. On a miss it hands TUD a
  structured brief, and TUD's agent, which already knows the schema, designs the tables and
  writes the SQL. On a hit TLB runs the stored SQL itself, on its own connection to the same
  SQLite file, so neither TUD nor the model is on the serving path.
- **Two modes.** In *explore* mode a miss compiles a new contract. In *frozen* mode a miss is a
  404 and the model is never called.
- **The registry is the product.** Contracts live as files in git, next to a generated OpenAPI
  document. They can be read, reviewed, diffed and eventually ejected as an ordinary backend.

TUD needs one addition before this works: a `prepare` command whose agent returns SQL with named
parameters instead of literal values. [Section 7](#7-the-tud-interface) has the details, and
the costs of serving outside TUD.

## 2. What the three opinions contribute

### Taken from each

| Source | Ideas kept |
|---|---|
| **Model 1** | The model is the architect, and a deterministic executor is the operator. A capability registry with a domain model that notices when `customers` and `users` are the same thing. Typed plans made of steps. A policy engine where the model proposes and fixed rules decide. Usage statistics that drive later optimisation. "Created conversationally, consumed conventionally." |
| **Model 2** | The compiler framing and the catch-all router. Declarative handlers (JSON Schema, SQL, response mapping). A "did you mean" refusal so typos don't become features. Extending a contract instead of reinterpreting it. A rules file for server-side behaviour the client can't express. Explore and frozen modes. |
| **Model 3** | The registry in git as the real product. Optional type and intent hints from an SDK. A generated test per contract. Explicit contract versions. Pre-warming by scanning the frontend or running its tests. Generated Rust as an eject target, not as the runtime. |

### Where they disagree

| Question | Model 1 | Model 2 | Model 3 | Decision |
|---|---|---|---|---|
| When is an endpoint made permanent? | After a pattern repeats (interpret first, solidify later) | On the first miss | On the first miss | **On the first miss.** The second call must behave like the first. Usage counts drive indexes and optimisation, not correctness. |
| What does the client send? | Natural language or structured intent | Plain REST | Plain HTTP plus optional hints | **Plain HTTP plus optional hints.** Natural language stays a developer tool (TUD already has it). |
| Where does the data live? | Postgres | SQLite, schemaless JSON columns hardened later | SQLite with agent-written migrations | **TUD.** Its blob-then-organise flow covers the schemaless start, and its journaled operations cover migrations, with undo. |
| How is dynamic logic expressed? | Plan enum, then Lua or WASM | SQL, then embedded JS | SQL, then embedded JS | **SQL steps first, embedded JS later.** Model 1's step list survives as the `steps` of a contract. |
| Where does the agent run? | Possibly a separate Python service | In the host | In the host | **In TUD**, as a separate process that is only needed while exploring. One agent, one prompt, one place that knows the schema. |
| How is the model kept out of production? | Policy engine | Explore and frozen modes | Dev and locked modes | **Both.** Policy applies in every mode, and frozen mode removes the model entirely. |

## 3. System overview

```mermaid
flowchart TB
    subgraph clients["Client applications"]
        direction LR
        web["Web frontend<br/>plain fetch()"]
        sdk["Frontend with the TLB SDK<br/>adds intent and type hints"]
        agentc["Coding agent<br/>building an app"]
    end

    subgraph tlb["TLB (Rust, Axum)"]
        direction TB
        gw["Gateway<br/>catch-all route, auth, limits"]
        match["Matcher<br/>route to contract"]
        exec["Executor<br/>validate, bind, run steps, shape"]
        comp["Compiler front end<br/>brief, verification, registration"]
        policy["Policy engine<br/>deterministic"]
        reg[("Registry<br/>contracts, OpenAPI, tests<br/>files in git")]
        store["Store access<br/>own connections and guard,<br/>bound SQL, no model"]
    end

    subgraph tud["TUD (explore mode only)"]
        direction TB
        tprep["prepare<br/>agent designs tables, writes SQL"]
        guard["Guard and operations<br/>journal, undo, snapshots"]
    end

    db[("One SQLite file<br/>user tables + _tud_*")]
    human(["Developer"])
    rules["policy.toml and app.md<br/>written by a person"]
    llm[("Model API")]

    web & sdk & agentc --> gw
    gw --> match
    match -- "hit" --> exec
    match -- "miss, explore mode" --> comp
    match -- "miss, frozen mode" --> nf["404"]
    exec --> policy
    comp --> policy
    match --> reg
    comp --> reg
    exec --> store
    store -- "every hit" --> db
    comp -- "only on a miss" --> tprep
    tprep --> llm
    tprep --> guard --> db
    human --> rules --> policy
    human -- "reviews, commits" --> reg
```

| Part | Owner | What it does |
|---|---|---|
| Gateway | TLB | One catch-all Axum route. Authenticates the caller, applies size and rate limits, and builds a normalised request. |
| Matcher | TLB | Finds the contract for a method and path, and decides between hit, compatible extension, conflict and miss. |
| Executor | TLB | Validates the input against the contract, binds parameters, runs the steps and shapes the response. No model. |
| Store access | TLB | TLB's own connections to the SQLite file, with a guard that allows only row reads and writes on user tables. |
| Compiler front end | TLB | Builds the brief for a miss, sends it to TUD, verifies what comes back, writes the contract and its test. |
| Policy engine | TLB | Applies the human-written policy to every compile and every execution. |
| Registry | TLB | The contracts, the generated OpenAPI document and the tests, as files. |
| `prepare` | TUD | The agent creates or alters tables as needed, inside a journaled operation, and returns parameterised SQL. |

## 4. The client-facing interface

### 4.1 Requests

A client calls TLB as it would any JSON API. Nothing is required beyond the request itself.

```http
POST /todos HTTP/1.1
Authorization: Bearer <session token>
Content-Type: application/json

{ "title": "buy milk" }
```

TLB reads the route conventionally, and passes that reading to the compiler as a starting point:

| Request | Default reading |
|---|---|
| `GET /todos` | List the caller's todos. Query parameters are filters, sorting and paging. |
| `POST /todos` | Create a todo from the body. |
| `GET /todos/42` | Fetch one. Numeric and UUID segments are path parameters, so this is `/todos/{id}`. |
| `PATCH /todos/42`, `PUT /todos/42` | Update one. |
| `DELETE /todos/42` | Delete one. |
| `POST /orders/42/refund` | A business action on one order. Needs a rule or an intent hint to compile. |
| `GET /dashboard/summary` | A derived read across tables. Benefits from a type hint. |

### 4.2 Optional hints

Hints only matter on a miss. On a hit they are ignored, so a frontend can ship with them or
without them.

| Header | Example | Use |
|---|---|---|
| `TLB-Intent` | `my open todos, newest first` | One sentence on what the call should do. |
| `TLB-Returns` | `{"type":"array","items":{"$ref":"#/Todo"}}` | The JSON Schema of the expected response. Lets a `GET` compile before anything was ever written. |
| `TLB-Create` | `true` | Confirms that an unusual name is intended, which skips the "did you mean" check. |

A small TypeScript SDK fills these in from the call site, as model 3 suggests:

```ts
const todos = await tlb.get<Todo[]>("/todos", { intent: "my open todos, newest first" });
```

The SDK derives `TLB-Returns` from the type at build time. It is a convenience. The wire format
stays plain HTTP.

### 4.3 Responses

A response is whatever the contract's output mapping says, usually the row or rows as JSON.
TLB adds a few headers:

| Header | Meaning |
|---|---|
| `TLB-Contract` | The contract and version that answered, such as `todos.create@1`. |
| `TLB-Compiled` | `true` on the call that created or extended the contract. |

Errors share one envelope:

```json
{ "error": { "code": "unknown_route", "message": "No endpoint POST /todoss.", "did_you_mean": "/todos" } }
```

| Status | Code | When |
|---|---|---|
| 400 | `bad_request` | Malformed JSON, oversized body. |
| 401 | `unauthenticated` | No valid session, and the contract or policy needs one. |
| 403 | `forbidden` | Policy refuses the call, or refused to compile it. |
| 404 | `unknown_route` | A miss in frozen mode, or a likely typo in explore mode (with `did_you_mean`). |
| 404 | `not_found` | The contract ran and found no row. |
| 409 | `contract_conflict` | The request contradicts an existing contract and needs an explicit new version. |
| 422 | `invalid_input` | The input fails the contract's schema. |
| 422 | `needs_rule` | The compiler can't infer the behaviour. The message says what to add to `app.md` or which hint to send. |
| 503 | `compiling` | A compilation of this route is still running past the wait limit. Carries `Retry-After`. |

### 4.4 What the first call feels like

The first call to a new endpoint waits for the compilation, which takes seconds. Identical
misses that arrive meanwhile wait for the same compilation instead of starting their own.

```mermaid
gantt
    title Time to answer one endpoint (illustrative, not measured)
    dateFormat x
    axisFormat %S s
    section First call
    Match and build brief      :a1, 0, 50ms
    TUD prepare with the model :a2, after a1, 6000ms
    Verify and register        :a3, after a2, 300ms
    Execute                    :a4, after a3, 20ms
    section Every later call
    Match, validate, execute   :b1, 0, 20ms
```

Pre-warming ([section 10](#10-modes)) moves most first calls out of the developer's way.

## 5. Contracts

### 5.1 Anatomy

A contract is one file. This is what `POST /todos` compiles to:

```yaml
id: todos.create
version: 1
state: active
match:
  method: POST
  path: /todos
auth: user                      # from policy: todos are owned
input:
  body:
    type: object
    required: [title]
    additionalProperties: false
    properties:
      title: { type: string, minLength: 1, maxLength: 500 }
      done:  { type: boolean, default: false }
steps:
  - name: row
    sql: >
      INSERT INTO todos (title, done, owner_id)
      VALUES (:title, :done, :auth_user)
      RETURNING id, title, done, created_at
    expect: one                 # one | optional | many | none
    columns: { done: boolean }  # SQLite stores 0 and 1; answer true and false
output:
  status: 201
  body: $row
tables:
  reads: []
  writes: [todos]
  schema_hash: 9c1f0a52e77b3d10 # of the layout of the tables above
provenance:
  compiled_at: 2026-12-04T10:12:44Z
  tud_op: 14                    # the TUD operation that created the table
  hints: { intent: null, returns: null }
  sample: { body: { title: "buy milk" } }
```

| Field | Purpose |
|---|---|
| `match` | Method and path template. One contract per pair. |
| `auth` | `public`, `user`, or a role from the policy. |
| `input` | JSON Schemas for path, query and body. Everything not listed is rejected. |
| `steps` | SQL statements with named parameters, run in order in one transaction. A step that gives a single row passes its values on to later steps as `:{step}_{column}`. `columns` says how to present values SQLite has no type for (`boolean`, `json`). |
| `output` | The status and a mapping from step results to the response body. |
| `tables` | What the contract reads and writes, and the hash of their layout when it was compiled. |
| `provenance` | Where it came from, including the TUD operation, so a compilation that fails verification can be undone together with its schema change. |

Parameters come from four places: the path, the query, the body and the authenticated caller
(`:auth_user`, `:auth_role`). Client input can never set an `auth_` parameter.

### 5.2 Lifecycle

```mermaid
stateDiagram-v2
    [*] --> Draft: miss in explore mode
    Draft --> Active: verification passes
    Draft --> [*]: verification fails, TUD operation undone
    Active --> Active: compatible extension (minor version)
    Active --> Stale: its tables changed shape
    Stale --> Active: recompiled and verified
    Active --> Frozen: freeze
    Frozen --> Active: unfreeze (explore mode only)
    Active --> Deprecated: replaced by a new major version
    Deprecated --> [*]: removed by a person
```

### 5.3 Matching and drift

Once a contract exists it is a promise to the clients already using it. A request that doesn't
quite fit is handled by fixed rules before any model is involved.

```mermaid
flowchart TD
    req["Request"] --> known{"Contract for<br/>method + path?"}
    known -- "no" --> typo{"Path within a small edit<br/>distance of a known one,<br/>and no TLB-Create?"}
    typo -- "yes" --> dym["404 unknown_route<br/>with did_you_mean"]
    typo -- "no" --> mode1{"Mode?"}
    mode1 -- "frozen" --> nf["404 unknown_route"]
    mode1 -- "explore" --> compile["Compile a new contract"]

    known -- "yes" --> valid{"Input fits<br/>the schema?"}
    valid -- "yes" --> run["Execute"]
    valid -- "no" --> kind{"What differs?"}
    kind -- "bad value for a known field" --> inv["422 invalid_input"]
    kind -- "unknown optional field<br/>or query parameter" --> mode2{"Mode?"}
    mode2 -- "frozen" --> inv
    mode2 -- "explore" --> extend["Extend: add the field,<br/>keep everything else,<br/>bump minor version"]
    kind -- "known field with a new type,<br/>or a required field missing" --> conflict["409 contract_conflict"]
```

| Change | Example | Treated as |
|---|---|---|
| New optional body field | `{"title": "...", "due": "2026-12-24"}` | Extension. A column is added, existing callers are unaffected. |
| New query parameter | `GET /todos?done=true` | Extension. The filter becomes optional: `(:done IS NULL OR done = :done)`. |
| New field in a response | A type hint now includes `priority` | Extension. Adding output fields does not break readers. |
| A field changes type | `done: true` becomes `done: "archived"` | Conflict. Needs `todos.create@2` on purpose (a person edits the contract or sends an explicit version). |
| A required field disappears | `POST /todos {}` | Invalid input, not a reason to loosen the contract. |

An extension goes through the same compiler and the same verification as a new contract, with
one extra check: the previous version's test must still pass.

As built (phase 3): an extension keeps the contract's `version` and adds a `revision`, shown as
`todos.create@1.1`. The compatibility gate compares the contract before and after (every input
still taken with the same type, nothing newly required, the same status, every answered column
still answered) and then reruns every request the contract was made for, each kept as its own
file in `tlb/tests`. When a compilation or an extension changes a table, every other contract
on that table is prepared and tested again before anything is registered; one that fails means
the change is undone. A conflict is told from a bad value by the JSON type alone: a known body
field sent as another type is a 409, anything else that doesn't fit is a 422. A new major
version is made by a person editing the file; two versions are not served side by side.

## 6. Request paths

### 6.1 A hit

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant G as TLB gateway
    participant R as Registry (in memory)
    participant P as Policy
    participant T as TLB store access
    participant D as SQLite file

    C->>G: PATCH /todos/42 {"done": true}
    G->>G: authenticate, limits
    G->>R: match PATCH /todos/{id}
    R-->>G: todos.update@2
    G->>G: validate input against schema
    G->>P: may this caller use this contract?
    P-->>G: yes, with auth_user = 7
    G->>T: steps + bound parameters
    T->>D: one transaction, through TLB's guard
    D-->>T: rows
    T-->>G: results
    G->>G: apply output mapping
    G-->>C: 200 {"id": 42, "title": "buy milk", "done": true}
```

No step here involves the model or TUD. The cost is a registry lookup, a schema validation and
one local SQLite transaction.

### 6.2 A miss in explore mode

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant G as TLB gateway
    participant K as Compiler front end
    participant P as Policy
    participant T as TUD prepare
    participant M as Model
    participant V as Verifier
    participant R as Registry

    C->>G: POST /todos {"title": "buy milk"}
    G->>G: no contract, not a typo
    G->>K: compile (single flight per route)
    K->>P: may this route exist at all?
    P-->>K: yes: todos are owned by the caller
    K->>T: brief (request, hints, policy, rules, related contracts)
    T->>M: agent loop with schema tools
    M-->>T: CREATE TABLE todos ..., INSERT ... RETURNING
    T-->>K: plan: steps, parameters, tables, operation 14
    K->>V: verify
    V->>V: static checks, policy checks, run generated test
    alt passes
        V-->>K: ok
        K->>R: write todos.create@1, test, OpenAPI entry
        K-->>G: contract
        G-->>C: 201 {"id": 1, ...} with TLB-Compiled: true
    else fails
        V-->>K: reason
        K->>T: undo operation 14
        K-->>G: refusal
        G-->>C: 422 needs_rule or 403 forbidden
    end
```

The client's first request is executed by the same executor as every later one, using the
contract that was just registered. The compilation never answers the client itself, so the
first response and the hundredth come from the same code.

## 7. The TUD interface

### 7.1 What TUD already provides

These map directly onto needs that the three documents raise.

| Need | TUD feature | Where |
|---|---|---|
| A model that designs tables from examples | The agent loop and its schema tools | `src/agent/` |
| Schema changes that can be reverted | Every command is one transaction, journaled as a SQLite session changeset, with a snapshot on schema changes; `undo` and `undo --cascade` | `src/store.rs` |
| Keeping generated SQL away from internals | The guard: an authorizer that denies writes to `_tud_*`, `ATTACH`, triggers and virtual tables | `src/store.rs` (`authorize`) |
| Knowing which tables a statement reads | `tables_read_by`, recorded by the authorizer | `src/store.rs` |
| Detecting that a stored answer no longer fits | Schema fingerprints and per-table data versions | `src/cache.rs` (`stale`) |
| Notes and a description that steer the agent | `_tud_notes`, the database description, `system.md` | `src/store.rs`, `prompts/` |
| Indexes for the queries the database actually gets | `tud optimise`, which tests each index against real plans | `src/optimise.rs` |
| A JSON command surface | `Service::call`, served by `tud serve` and MCP | `src/service.rs`, `src/server.rs` |
| An audit trail | `_tud_ops` and `history` | `src/store.rs` |

The developer also keeps TUD's own tools. `tud tui` shows the history and can undo a
compilation's schema change, and `tud -i` is the natural-language console that model 1 wanted
as a "face for humans".

### 7.2 The split: TUD compiles, TLB serves

TLB needs TUD's agent only on a miss. On a hit it runs a stored statement with bound values,
which needs nothing from TUD. So the two share one database file and each does the part it is
suited to.

```mermaid
flowchart LR
    subgraph tlbp["TLB process"]
        direction TB
        cfe["Compiler front end"]
        sa["Store access<br/>1 write connection<br/>N read-only connections<br/>own guard"]
    end
    subgraph tudp["TUD process (explore mode only)"]
        direction TB
        prep["prepare<br/>agent, journal, snapshots"]
    end
    file[("One SQLite file<br/>user tables + _tud_*")]
    model[("Model API")]

    cfe -- "HTTP on loopback<br/>only on a miss" --> prep
    prep --> model
    prep -- "schema changes,<br/>journaled" --> file
    sa -- "bound statements,<br/>every hit" --> file
```

| | TUD | TLB |
|---|---|---|
| Runs | Only while exploring | Always |
| Touches the file to | Create and alter tables, inside a journaled operation | Read and write rows through contracts |
| Calls the model | Yes | Never |
| Protects internals with | Its guard | Its own, stricter guard |
| Keeps for undo | Every compilation | Nothing (see the costs below) |

This is less work than routing every call through TUD, and it keeps both TUD and the model off
the serving path. It has costs, which are accepted here on purpose:

| Cost | Detail |
|---|---|
| **Served writes can't be undone.** | Only TUD operations are journaled. A row written through a contract is not in `tud history` and `tud undo` can't revert it. |
| **Undoing a compilation later loses data.** | TUD undoes a schema-changing operation by restoring the user tables from a snapshot taken before it, which also reverts everything after it, including rows TLB wrote since. Undo is safe immediately after a failed verification, and destructive at any later time. |
| **TUD's answer cache doesn't see TLB's writes.** | TUD tracks row changes per table when its own operations commit. A cached `tud` answer that depended on row contents can be out of date. This affects people using the `tud` command line beside TLB, not the contracts. `tud cache clear` resets it. |
| **TLB needs its own guard.** | It bypasses TUD's, so it must keep served statements off `_tud_*` tables itself. |

### 7.3 What TUD needs: `prepare`

With this split the list of changes to TUD is short.

| Fact about TUD today | Does it matter? |
|---|---|
| The agent writes SQL with literal values, and the answer cache is keyed on the exact request text. | **Yes.** A contract is one statement run with different values. TUD needs a way to ask the agent for SQL with named parameters. This is the one required change. |
| Writes always go through the agent. | No. TLB runs served writes itself. |
| Commands run one at a time behind a lock. | No. Compilations should be serialised anyway. |
| TUD is a binary with a synchronous HTTP server. | No. TLB calls it over loopback HTTP, and only on a miss, where the model's seconds dominate. |

`prepare` follows the shape of the existing commands in `service.rs`: a name, a JSON object in,
a JSON object out. It runs the agent and returns a plan. It may change the schema.

```jsonc
// request
{
  "route":   { "method": "POST", "path": "/todos" },
  "sample":  { "body": { "title": "buy milk" } },
  "params":  ["title", "done", "auth_user"],          // names the SQL may bind
  "hints":   { "intent": null, "returns": null },
  "policy":  { "entity": "todos", "owner_column": "owner_id" },
  "rules":   "…the relevant part of app.md…",
  "related": [ /* existing contracts on the same tables, as context */ ],
  "extend":  null                                      // or the contract being extended
}

// response: a plan
{
  "outcome": "plan",
  "steps":  [ { "name": "row", "sql": "INSERT INTO todos … RETURNING …", "expect": "one" } ],
  "input":  { "body": { /* JSON Schema the agent inferred */ } },
  "output": { "status": 201, "body": "$row" },
  "tables": { "reads": [], "writes": ["todos"] },
  "op_id":  14,
  "ddl":    ["CREATE TABLE todos (id INTEGER PRIMARY KEY AUTOINCREMENT, …)"]
}

// response: a refusal
{ "outcome": "refuse", "reason": "ambiguous", "message": "…", "same_as": "todos" }
```

In TUD this is a new agent mode with a new terminal tool, `return_plan`, next to the existing
`return_query` and `reply`. The agent keeps its current tools for looking at the schema and
changing it. Before accepting a plan, TUD checks that each statement prepares against the
schema and binds only the names it was given. It does not run the statements with real values,
so the store itself needs no parameter binding.

The `same_as` field is how model 1's concern about duplicate concepts is handled: the agent sees
the whole catalog and can say that `customers` is the existing `users`.

### 7.4 How TLB serves from the file

TLB opens the database with `rusqlite` (the same bundled SQLite that TUD uses), on blocking
threads behind Axum.

- **Connections.** One write connection and a small pool of read-only ones. A contract whose
  steps only read uses the pool.
- **WAL mode.** TLB switches the file to write-ahead logging so reads continue while something
  else writes. The setting is stored in the file, so TUD picks it up. TUD's snapshots use
  `VACUUM INTO`, which works in this mode, but TUD has not been run against a WAL database and
  this needs checking.
- **Transactions.** The steps of one call run in one transaction, so the call commits or rolls
  back as a whole.
- **Statement cache.** Each connection keeps its prepared statements, so a hit does not parse
  SQL again.
- **Guard.** An authorizer on every TLB connection allows only `SELECT`, `INSERT`, `UPDATE` and
  `DELETE` on user tables. Everything else is denied: any access to `_tud_*`, all schema
  changes, `ATTACH`, pragmas and transaction control. It is stricter than TUD's guard because a
  served statement never has a reason to change the schema.
- **Write gate.** TUD holds a write transaction for as long as its agent works, so a served
  write during a compilation would wait and then fail as busy. TLB holds served writes at a
  gate while a compilation is running and releases them when it ends, with a wait limit that
  turns into a 503. Reads are not held. This only happens in explore mode. It also closes the
  window in which undoing a failed compilation could discard a row written meanwhile.

### 7.5 The seam in the code

Two traits, because the two jobs now have different owners:

```rust
/// Compiling: TUD. Absent in frozen mode.
#[async_trait]
pub trait Compiler: Send + Sync {
    async fn prepare(&self, brief: Brief) -> Result<Prepared, CompileError>;
    async fn undo(&self, op_id: i64) -> Result<(), CompileError>;
    async fn status(&self) -> Result<CompilerStatus, CompileError>;
}

/// Serving: TLB's own connections to the file.
#[async_trait]
pub trait Store: Send + Sync {
    async fn execute(&self, call: Execution) -> Result<StepResults, StoreError>;
    async fn check(&self, steps: &[Step]) -> Result<StatementInfo, StoreError>;
    async fn schema_hash(&self, tables: &[String]) -> Result<String, StoreError>;
}
```

`HttpTud` implements `Compiler`, and `SqliteStore` implements `Store`. A canned `Compiler` that
returns fixed plans makes TLB testable without a model. If undo for served writes is wanted
later, a second `Store` that sends `execute` to TUD can replace `SqliteStore` without touching
the executor.

`check` prepares the statements and reports what the verifier needs: parameter names, whether
each statement only reads, and the tables and columns it touches, taken from the authorizer.

### 7.6 Keeping contracts and schema in step

A contract records a fingerprint of the tables it uses. TLB computes it from the tables'
definitions in `sqlite_schema`. It doesn't have to equal TUD's own fingerprint, only to change
when the layout does.

- SQLite keeps a schema version number that changes on every schema change. TLB reads it at the
  start of each call, which is cheap, and recomputes fingerprints only when it has moved.
- A contract whose tables changed is marked `stale` and its test is run again. If the test
  passes, the fingerprint is updated. If not, the contract is recompiled as an extension.
- This also covers a person changing the schema directly with `tud`.
- In frozen mode TUD is not running and TLB's guard denies schema changes, so the schema can't
  move under the contracts.

## 8. Compiling a contract

### 8.1 What goes into the brief

| Input | Source | Trust |
|---|---|---|
| Method, path, inferred path template | The request | Untrusted |
| Sample query and body | The request | Untrusted. Sent as quoted data, never as instructions. |
| Intent and return-type hints | Headers | Untrusted |
| Entity, owner column, allowed roles | `policy.toml` | Trusted |
| Server-side rules for this entity or route | `app.md` | Trusted |
| Existing contracts on related tables | Registry | Trusted |

The schema itself is not in the brief. TUD's agent reads it with its own tools.

Request bodies are a prompt-injection channel, as models 2 and 3 both point out. The defence
doesn't depend on the model resisting: whatever the agent returns passes through the verifier
below, which is fixed code that reads only the trusted inputs.

### 8.2 Verification

```mermaid
flowchart LR
    plan["Plan from TUD"] --> s1["Gate 1: Shape<br/>every :name is declared,<br/>statements prepare cleanly,<br/>read-only steps are read-only"]
    s1 --> s2["Gate 2: Tables<br/>only tables the policy<br/>allows for this route"]
    s2 --> s3["Gate 3: Ownership<br/>owned tables are filtered<br/>or stamped with :auth_user"]
    s3 --> s4["Gate 4: Schema change<br/>additive only, unless<br/>the route is new"]
    s4 --> s5["Gate 5: Test<br/>replay the sample,<br/>then as another user"]
    s5 --> s6["Gate 6: Compatibility<br/>previous version's<br/>test still passes"]
    s6 --> ok["Register"]
    s1 & s2 & s3 & s4 & s5 & s6 -. "fail" .-> undo["Undo the TUD operation,<br/>refuse with a reason"]
```

| Gate | Catches |
|---|---|
| 1. Shape | Malformed plans, values spliced into SQL, a `GET` that writes. |
| 2. Tables | `GET /users?include=password_hash`: the column is marked private in the policy. |
| 3. Ownership | A list endpoint that returns every user's rows. |
| 4. Schema change | A request that causes a column to be dropped or retyped. |
| 5. Test | Plans that look right and aren't. The second run, as a different user, must not see or change the first user's row. |
| 6. Compatibility | Extensions that break existing callers. |

Gate 3 inspects SQL, which is weaker than enforcing ownership in the store. A stronger form is
described under [open questions](#14-open-questions).

The generated test is kept next to the contract and becomes part of the project's test suite,
as model 3 proposes.

As built (phase 2), gate 3 only looks for `:auth_user`; the real check is gate 5, which doesn't
read the SQL at all. The sample request is run for a caller who owns nothing, on the writer,
inside transactions that are rolled back. The rows that caller doesn't own must be unchanged
afterwards, and the answer must be the same with those rows deleted. That holds for a list, a
single row and a count alike, and a plan can't pass it by naming the parameter without using
it. Gate 2 uses what SQLite's authorizer reports while each statement is prepared (every table
and column read or written), not a reading of the SQL text. Gate 6 waits for phase 3, which is
when contracts start to change.

### 8.3 Refusing

The compiler has three ways to say no, and each tells the developer what to do next.

| Refusal | Example | Response |
|---|---|---|
| Probably a typo | `/todoss` when `/todos` exists | 404 with `did_you_mean`. Sending `TLB-Create: true` overrides it. |
| Not enough to go on | `GET /orders` with no table, no hint and no rule | 422 `needs_rule`, with the hint or rule that would unblock it. |
| Not allowed | `POST /make-me-admin`, or any write to a table the policy protects | 403 `forbidden`. Nothing is compiled and the attempt is logged. |

## 9. Policy and rules

A request shows the shape of the data. It doesn't show who may see it or what must happen on
the server. Those come from two files written by a person. TLB never edits them.

### 9.1 `policy.toml`: who may do what

```toml
[defaults]
new_entities = "owned"           # owned | shared-read | deny
owner_column = "owner_id"

[entity.todos]
owner = "owner_id"               # rows belong to the caller who created them

[entity.users]
owner = "id"
private = ["password_hash", "email_verified_token"]   # never selectable by a contract
create = "deny"                  # signup goes through a hand-written route

[entity.products]
read = "public"
write = "role:admin"

[routes]
deny = ["/admin/**", "/**/make-*-admin"]
```

The policy engine is deterministic. It is consulted three times: before compiling (may this
route exist?), during verification (does the plan respect the entity rules?) and on every
execution (may this caller use this contract, and what are the `auth_` parameters?).

With `new_entities = "owned"`, a table nobody declared is private to each caller by default.
A developer has to write a line to make data shared.

Callers are identified by a JWT signed with a shared secret (HS256, `TLB_TOKEN_SECRET`): `sub`
is bound as `:auth_user` and `role` as `:auth_role`. TLB checks tokens and doesn't issue them.
A contract records who it was compiled for (`auth: user`, `public` or `role:admin`), and the
policy is consulted again on every call, so tightening the policy closes contracts that
already exist. A role stands above ownership: `write = "role:admin"` lets an admin change any
row.

### 9.2 `app.md`: what must happen

Plain language, read by the compiler as trusted context. It carries the "invisible logic" all
three documents worry about.

```markdown
# Shop

- The price of an order line is always taken from the product, never from the request.
- An order can be refunded once, and only while its status is "paid". Refunding sets the
  status to "refunded" and records the amount.
- A todo's `done_at` is set by the server when `done` becomes true.
```

Rules that a contract relied on are quoted in its `provenance`, so a reviewer can see why the
SQL looks the way it does. When `app.md` changes, contracts that quoted the changed lines are
flagged for recompilation.

Side effects outside the database (sending an email, charging a card) are out of scope for the
declarative tier. They wait for [section 12](#12-logic-beyond-sql).

### 9.3 Threats and where they stop

| Threat | Stopped by |
|---|---|
| Attacker invents an endpoint (`GET /users/passwords`) | Frozen mode in production. In explore mode: private columns and route denies in the policy. |
| Reading other users' rows | Ownership gate at compile time, `auth_user` bound by the gateway at run time, two-user test. |
| Prompt injection through a request body | The sample is passed as data. The verifier ignores the model's reasoning and checks only the plan. |
| SQL injection | Values are always bound, never spliced. The shape gate rejects statements that contain literals from the sample. |
| A compilation that damages the schema | Additive-only gate, and `undo` of the TUD operation on any failure. |
| Runaway model spend from repeated misses | Single flight per route, a per-caller compile rate limit, and a negative cache of refused routes. |
| Touching TUD's own tables | TUD's guard while compiling, TLB's guard while serving. |

## 10. Modes

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Explore
    Explore --> Frozen: tlb freeze
    Frozen --> Explore: tlb thaw (never in production)

    state Explore {
        [*] --> Serving
        Serving --> Compiling: miss
        Compiling --> Serving: registered or refused
    }
    state Frozen {
        [*] --> ServingOnly
        ServingOnly --> ServingOnly: miss is a 404
    }
```

| | Explore | Frozen |
|---|---|---|
| Miss | Compiles | 404 |
| Unknown field | Extends the contract | 422 |
| Model credentials | Required | Not present on the machine |
| TUD | Running, for `prepare` and `undo` | Not running |
| Schema | Can change | Fixed |
| Typical place | A developer's machine, CI | Staging, production |

Frozen is a start-up setting of the process, not a request header. A production deployment is
started frozen with the registry from git, the database file, no TUD process and no model key,
so there is no path from a request to a compilation.

### Pre-warming

Three ways to compile before a person is waiting, in the order they should be built:

1. **Replay.** `tlb warm requests.http` sends a file of sample requests. Simple, and useful as
   a regression suite.
2. **Run the frontend's tests** against TLB in explore mode. Every call the tests make becomes
   a contract.
3. **Scan the frontend source** for calls made through the SDK, which carry their types.

## 11. The registry on disk

```text
my-app/
├── tlb/
│   ├── policy.toml              # written by a person
│   ├── app.md                   # written by a person
│   ├── contracts/
│   │   ├── todos.create.yaml
│   │   ├── todos.list.yaml
│   │   ├── todos.update.yaml
│   │   └── orders.refund.yaml
│   ├── tests/
│   │   └── todos.create.test.yaml
│   ├── openapi.yaml             # generated from the contracts
│   └── usage.jsonl              # per-contract counts and timings (not committed)
├── my-app.sqlite                # the TUD database
└── .tud/                        # TUD's own configuration and snapshots
```

- Contracts are small, stable text files, so a pull request shows exactly what a day of
  frontend work added to the backend.
- `openapi.yaml` is rebuilt from the contracts on every change. Frontend type generation can
  run from it, which closes the loop: the frontend defines the API, and the API then types the
  frontend.
- `usage.jsonl` feeds two things: `tud optimise`, which already tunes indexes from real
  queries, and a report of contracts nobody calls any more.
- **Eject.** `tlb eject` turns the registry into a static Axum project with one handler per
  contract and the schema as plain migrations. This is model 3's use for generated Rust, and
  it means choosing TLB is not a one-way decision.

## 12. Logic beyond SQL

Some endpoints need branching, calls to other services or computations that are awkward in SQL.
All three documents agree on what to do, and models 2 and 3 agree on the tool: an embedded
JavaScript engine, because models write JavaScript well and a script only sees what the host
hands it.

This tier is deliberately not in the first versions. It is designed in now so that adding it
changes nothing else:

- A step gains a second form, `script:` instead of `sql:`.
- A script gets a narrow host API: `db.run(stepName, params)` for statements declared in the
  same contract, `auth`, `input`, and an allow-listed `fetch` for side effects.
- Memory and time limits apply per call.
- The same verifier runs, and scripts can only execute SQL that passed the gates.

`rquickjs` is the first candidate. Model 2 notes that its state on Windows with MSVC is
unverified, so that needs a spike before any commitment. WASM stays in reserve for the case
where untrusted tenants share a process.

A useful sign that this tier is needed is a rising count of `needs_rule` refusals whose rule
exists but can't be expressed in SQL.

As built (phase 4): `rquickjs` builds and runs on Windows with MSVC, so it is the engine. A
script step is the body of a function given `input`, `auth`, `db.run(step, values)` and
`fail(status, code, message)`. Statements marked `run: called` are the only ones a script can
run; they are prepared under the guard and reported to the verifier like any step, and their
`:auth_` parameters are bound by the gateway whatever the script passes. A run is one
transaction with a 2 second and 16 MB limit, and the stranger test of
[8.2](#82-verification) runs the script as well. Two things are left out: `fetch`, because a
side effect inside a transaction that verification replays needs its own design, and scripts
written by the compiler, because TUD's `prepare` returns statements only.

`tlb eject` writes one handler per contract into a plain Axum project with the schema as a
migration. The policy is evaluated once and written into each handler. Scripts are not
translated: the handler keeps the script as a comment and answers 501.

## 13. Build order

| Phase | In TUD | In TLB | Proves |
|---|---|---|---|
| **0** | Nothing | `SqliteStore` with its guard, hand-written contracts as files, the executor, a catch-all Axum route. | A stored statement serves requests from a TUD database with no model and no TUD process. Also whether TUD is happy with a WAL file. |
| **1** | `prepare` and the `return_plan` tool. | Compiler front end, `HttpTud`, explore mode, the write gate. A todo frontend that calls endpoints that don't exist. | The core loop, and how good the inference is from bare requests. |
| **2** | | Policy engine, sessions, verifier gates, generated tests, "did you mean", frozen mode. | That it is safe to leave running. |
| **3** | | Extension and conflict rules, versions, OpenAPI output, hints and the SDK, pre-warming, usage log. | That an API can evolve without breaking its callers. |
| **4** | Optional: `execute`, if undo for served writes is wanted. | Script steps, `tlb eject`. | Logic beyond SQL, and the exit path. |

Phase 0 needs no change to TUD and no model, so it can start at once. Phase 1 is the prototype
that models 2 and 3 both describe. It answers the two questions that
decide whether the idea is worth more work: how often the compiler guesses right from a bare
request, and how the first-call wait feels in practice.

## 14. Open questions

1. **Enforcing ownership in the store.** Gate 3 reads SQL to check for an owner filter. A
   stronger design has contracts reach owned tables only through views such as
   `SELECT * FROM todos WHERE owner_id = tlb_user()`. TLB would register `tlb_user()` on its
   own connections, and its guard would deny direct reads of the base table. SQLite's
   authorizer reports which view an access comes through, so this looks feasible, and serving
   from TLB's own connections puts it fully in TLB's hands. It is untested, writes need a
   separate answer, and such a view would not work from the `tud` command line, where the
   function doesn't exist.
2. **Undo for served writes.** Rows written through contracts are outside TUD's journal
   ([7.2](#72-the-split-tud-compiles-tlb-serves)). If that turns out to matter, the options
   are a TUD `execute` command that TLB routes writes through, or a lighter log in TLB of
   statements and parameters. Related: TUD could be taught to undo a schema change without
   restoring a whole snapshot, so that an old compilation can be reverted without losing later
   rows.
3. **Writes during a compilation.** SQLite has one writer, and a compilation holds a write
   transaction while the agent works, so the write gate makes served writes wait for seconds in
   explore mode. If that is too slow with several developers on one instance, TUD could split a
   compilation into a model phase that holds no lock and a short transaction for the schema
   change.
4. **Auth itself.** This design assumes callers arrive authenticated. Signup, login and
   sessions are sensitive enough that they should probably be hand-written routes that TLB
   ships with, not compiled ones.
5. **Multi-step actions.** `POST /orders/42/refund` needs a guard ("only if paid") and two
   writes. A step list with `expect` checks may cover it, or this may be the first case that
   needs scripts.
6. **Pagination and list conventions.** One convention (`limit`, `cursor`, `sort`) should be
   fixed up front so every list contract looks the same.
7. **Two agents or one.** This design has TUD's agent do all the reasoning. If contract-level
   judgement (naming, REST conventions) turns out to need a different prompt from data-level
   judgement, a thin TLB-side step before `prepare` is the fallback.
8. **Real-time and files.** Subscriptions and uploads are not covered here.
