# The Living Backend
Model: qwen/qwen3.8-27b
Created: 12/4/2026, 9:53:25 AM
Exported from: LM Studio 0.4.26+4

### User
I want to create a kind of an universal backend for web applications. The idea is that there isn't a defined API but it is created as the client applications call it. The API has a brain behind it (an LLM agent). Explore this idea

### Assistant
The user wants me to explore a fascinating architectural concept: a universal backend where the API isn't predefined but is dynamically created on-the-fly by an LLM agent based on what clients actually request. Let me think deeply about this.

This is essentially: "What if instead of a fixed REST/GraphQL API, you just have an endpoint and you describe what you need, and an AI constructs the response (and potentially the schema, data model, business logic) in real-time?"

Let me explore this from multiple angles:

1. **The core concept**: No fixed API contract. Client sends a natural-language or structured intent. LLM agent interprets, then either:
   - Queries existing data stores and shapes the response
   - Dynamically generates code/logic to fulfill the request
   - Creates new endpoints/schemas on the fly
   - Composes existing microservices into a new pipeline

2. **Architecture considerations**:
   - What does the "brain" actually do?
   - State management (the API "remembers" what was created)
   - Data layer - what's the source of truth?
   - The client-server contract becomes... what?
   - Versioning, consistency, idempotency

3. **Interesting tensions**:
   - Determinism vs. creativity
   - Security (dynamic code generation)
   - Performance (LLM latency vs. cached/generated endpoints)
   - Who is the "client"? The client needs some way to communicate
   - The API evolves - how do you test, how do you version?
   - This is essentially a "natural language API" or "intent-based API"

4. **Existing patterns this connects to**:
   - GraphQL (flexible queries) but taken further
   - gRPC with service mesh
   - Intent-based networking
   - LLM function calling / tool use
   - The "universal API" concept from various AI startups
   - Database abstraction layers
   - Serverless functions generated on demand

5. **The "created as the client calls it" part is key**: This implies:
   - First call to "get all users who have made purchases" → the system creates that endpoint
   - Second call might be different → new endpoint
   - But there's also evolution: "get all users" was called before, now "get all users with X" → extend?
   - The API surface grows organically from usage patterns

6. **Deep philosophical questions**:
   - Is the API the LLM itself? Or does the LLM generate an API?
   - Where's the line between "the LLM is the backend" vs "the LLM designs the backend"?
   - If the LLM interprets each request fresh, is there really a "backend" or is it just a very sophisticated query engine?
   - The "brain" implies persistence of understanding - it remembers what the system does, what data exists, what conventions have been established

7. **Practical concerns**:
   - Cost: every request going through an LLM is expensive
   - Latency: LLM calls add 1-10 seconds
   - Consistency: will the same request get the same response?
   - Security: prompt injection, data access
   - The "universal" claim: how universal can it really be?

8. **Possible architecture**:
   - Layer 1: Intent parsing (LLM)
   - Layer 2: Schema/data model management (what exists, what can be created)
   - Layer 3: Execution engine (query databases, call services, generate code)
   - Layer 4: Response shaping
   - Cache layer: once an "endpoint" is created and validated, it becomes a real endpoint (code-generated)
   - The LLM is the "designer" but not the "executor" for repeated calls

Let me structure this as a thorough exploration that's engaging and goes deep. I'll use a conversational but structured tone. This is a creative/architectural exploration so I should be thorough but also excited about the possibilities while being honest about challenges.

# The Living Backend: An API That Grows From Demand

This is a genuinely exciting idea, and I think the interesting part isn't the "LLM behind it" framing—it's what you're actually describing underneath: **a backend whose interface is an emergent property of its consumers, mediated by an intelligent agent that holds the shared mental model of the system.**

Let me unpack this from several angles.

---

## What You're Actually Proposing

Traditional architecture:

```
[Design phase]  →  fixed API contract  →  [Implementation]  →  [Clients consume]
```

What you're describing inverts this:

```
[Client says "I need X"]  →  [Agent interprets, designs, implements]  →  [Client gets X]
                                    ↕
                        [Agent holds a living model of
                         what the system *is* and *can do*]
```

The API isn't a document someone wrote. It's a **conversational surface** that the agent maintains in memory. Every client interaction either:
- maps to something the system already "knows how to do," or
- prompts the agent to *extend the system's capabilities* and remember the new capability.

The key word you used is **brain**, not "gateway" or "proxy." That distinction matters. A gateway routes. A brain *decides, designs, remembers, and evolves.*

---

## The Core Tension: Two Very Different Systems Hiding in One Idea

I think there are two distinct (but complementary) systems embedded in your concept, and conflating them is where the design gets tricky:

### System A: The Interpreter (stateless, per-request)
The LLM reads the client's intent and translates it into an action. This is the "function calling" / "tool use" pattern. The LLM sees a request like:

&gt; *"Give me the top 10 customers by revenue for Q3, broken down by region, with a 12-month trend line"*

And it decides: "I need to query the `orders` table, join with `customers`, aggregate, then shape this into a response." It generates the query, the transformation logic, the response schema—**in the moment, for this request only.**

This is essentially a **natural-language query planner with code generation.**

### System B: The Architect (stateful, persistent)
Over time, the agent notices patterns. "Top 10 customers by revenue" was requested four times this week. "Users with a specific tag" was requested 30 times. The agent doesn't just re-derive this logic every time—it **solidifies** frequently-requested capabilities into stable, fast, testable endpoints.

This is where the "brain" really lives. It's a system that:
- Maintains a **registry of what the API currently offers**
- Tracks **usage patterns and frequencies**
- Decides when to **promote an ad-hoc interpretation into a first-class endpoint**
- Manages **schema evolution** (the "users" resource gained a `tier` field because someone asked for it, and the agent decided that was a persistent change vs. a one-off)
- Holds the **invariant model** of the domain: what entities exist, what relationships are valid, what business rules apply

The truly novel part of your idea is System B. System A is basically what every LLM API gateway is doing now.

---

## A Possible Architecture

```
Client
  │
  │  (natural language, structured intent, or conventional request)
  ▼
┌──────────────────────────────────────────────┐
│              THE AGENT (Brain)               │
│                                              │
│  ┌────────────┐  ┌───────────────────────┐  │
│  │  Intent    │  │  Domain Model /       │  │
│  │  Parser    │  │  Capability Registry  │  │
│  │  (LLM)     │  │  (persistent state)   │  │
│  └─────┬──────┘  └───────────┬───────────┘  │
│        │                     │              │
│  ┌─────▼─────────────────────▼───────────┐  │
│  │         Orchestration Layer            │  │
│  │  "Do I know how to do this yet?"       │  │
│  │  "Can I compose existing parts?"       │  │
│  │  "Do I need to create something new?"  │  │
│  └─────┬──────────┬──────────┬───────────┘  │
│        │          │          │              │
└────────┼──────────┼──────────┼──────────────┘
         │          │          │
    ┌────▼───┐ ┌───▼────┐ ┌──▼─────────────┐
    │Cache/  │ │Ad-hoc  │ │ Code Generator │
    │Solidified│ │Query   │ │ (for new caps) │
    │Endpoints│ │Builder │ │                │
    └────┬───┘ └───┬────┘ └──┬─────────────┘
         │         │         │
    ┌────▼─────────▼─────────▼─────┐
    │        Execution Layer        │
    │  DBs, services, files, APIs  │
    └──────────────────────────────┘
```

The critical insight: **the agent's primary job is not to answer every request. Its job is to maintain the system's capability surface.** Once a capability is solidified, the agent steps back and the request is handled by generated code or a query plan—fast, deterministic, cheap. The LLM is a **compiler and architect, not an interpreter running on every request.**

---

## The "Created as the Client Calls It" Mechanic

This is the most interesting part. Let me trace what happens over time:

**Day 1.** Client A says: *"I need to store user accounts."*
Agent: Creates a `users` collection with `id`, `email`, `name`. Defines CRUD. Responds. The capability registry now has `users`.

**Day 3.** Client B says: *"I need to track orders, and each order belongs to a user."*
Agent: Creates `orders`. Adds `user_id` foreign key to `orders`. Now the agent's domain model has a `users → orders` relationship. It might also *proactively* think: "clients will probably want to fetch a user with their orders." It adds that as a convenience query.

**Day 10.** Client A says: *"I need a field on users for their loyalty tier."*
Agent: Migrations. Adds `tier` to `users`. Updates the domain model. Existing queries that return users now include `tier`. The agent decides this is a **persistent schema change**, not a one-off projection.

**Day 30.** Client C says: *"Show me a dashboard with monthly revenue, active user count, and top 5 products by sales."*
Agent: Composes existing capabilities. No new schema needed. Generates the aggregation queries. **But** it notices this is a complex multi-query operation. It might solidify it as a `/dashboard/overview` endpoint so next time it's a single fast call instead of a 3-second LLM orchestration.

The API is **growing organically from the union of all client needs**, mediated by an agent that understands the domain coherently. No two clients get a different "system." The agent is the single source of truth about what the system is.

---

## The Hard Problems (And Why They Matter)

### 1. Determinism vs. the LLM's Nature
If the LLM interprets each request, you get non-deterministic behavior. Same request, slightly different phrasing, different result. This is catastrophic for a backend.

**Mitigation:** The agent must **canonicalize** intents. "Get the users" and "list all user accounts" map to the same internal operation. The LLM's output should be a **structured action plan** (typed, validated) rather than free-form. Once the action plan is generated and validated, execution is deterministic.

### 2. Security Is Now a First-Order Problem
A traditional API has a fixed surface. You can audit it, rate-limit it, scope permissions. A dynamic API means:
- The LLM is generating access patterns to your data. Prompt injection is now an **arbitrary code execution** vector.
- "Delete all records where X" could be a legitimate request or a catastrophic one. Who decides?
- The agent has **system-level access** by design. It's not a sandboxed function.

**Mitigation:** The agent operates within a **policy engine**. It can *propose* operations, but destructive or high-scope operations require validation against rules. The LLM generates the *what*; a separate, deterministic layer enforces the *whether*. Think of it as: the LLM is the product manager, not the sysadmin.

### 3. The Consistency Problem
If the agent creates a `users` schema on Day 1 and a `customers` schema on Day 15 (because a different client used different vocabulary), the system now has **conceptual duplication**. The agent needs to recognize these as the same concept and unify them. Or decide they're different. This is an **ontology management** problem.

**Mitigation:** The domain model / capability registry should maintain a **canonical entity graph**. When a new concept is introduced, the agent checks: "Is this the same as something I already know?" This is where the "brain" metaphor is really apt—it needs to reason about the *semantics* of the system, not just the mechanics.

### 4. Performance and Cost
If every novel request hits the LLM, you have 1-10 second latencies and per-token costs. At scale, this is brutal.

**Mitigation:** The solidification layer is not optional, it's the core value proposition. The system should aggressively:
- Cache interpreted intents (intent fingerprint → action plan)
- Solidify high-frequency patterns into generated code
- Pre-generate common query shapes
- Use a small/fast model for routing ("which capability does this map to?") and reserve the large model for genuinely novel requests

The LLM should be the **exception path**, not the happy path.

### 5. Who Is the Client?
This is a deceptively deep question. If the client is a human typing natural language, the UX is a chatbot with database access. If the client is a frontend app, it needs **some** structured contract to build against, or it's just an untyped blob.

I think the answer is: **the API surface has two faces.**
- **Face 1 (for humans / exploration):** Natural language. "Show me..."
- **Face 2 (for applications / production):** Once the agent has solidified a capability, it exposes a conventional, typed, documented endpoint. The frontend developer doesn't talk to the LLM. They call `GET /api/v2/users?tier=gold&sort=created_at`. The LLM *created* that endpoint, but the client *consumes* it conventionally.

This is the resolution: **the API is created conversationally but consumed conventionally.**

---

## What This Actually Looks Like in Practice

Imagine you're building a project management tool. You don't write an OpenAPI spec. You don't design a database schema in Figma. You just... start talking to the system:

&gt; "I need tasks. They have a title, a description, and they can be assigned to people."
&gt; "People can be on teams."
&gt; "Tasks can have subtasks, and a task is done when all its subtasks are done."
&gt; "I need to see a Gantt view of the project timeline."
&gt; "Add a concept of 'milestones'—a milestone is a task with a deadline that other tasks depend on."

The agent builds all of this. The schemas, the relationships, the business logic (the "all subtasks done" rule), the Gantt query, the milestone dependency graph. And it **remembers**. Three weeks later, you say:

&gt; "Can tasks also have a priority level? And show me all high-priority tasks that are overdue."

It extends the schema, adds the query, and now `priority` is a first-class field on tasks.

Meanwhile, the frontend developer has been building against the typed endpoints the agent has been solidifying. They never knew or cared that an LLM made the API. To them, it's a well-designed REST API that just... always has the endpoint they need, and it appeared before they asked.

---

## Where This Breaks Down / Where It Doesn't

**Where it's powerful:**
- Rapid prototyping and internal tools (the "I don't know exactly what I need yet" phase)
- Multi-tenant SaaS where different tenants need different views of the same data
- Data-heavy applications where the query surface is combinatorial (analytics, reporting)
- Systems where the domain is genuinely fluid (research tools, experimental pipelines)

**Where it's fragile:**
- High-throughput, latency-critical systems (you don't want the "brain" in the hot path)
- Systems with complex invariants (financial ledgers, distributed consensus) where the agent's "creative" schema evolution could violate business rules
- Teams that need strict API governance, versioning, and contract testing (this is a cultural problem, not a technical one)

**The honest assessment:** I think this is less a "universal backend" and more a **sophisticated, self-extending data and service layer** with an AI architect on top. The "universal" part is aspirational. In practice, the agent will be most powerful in domains where the data model is **relational and queryable** (CRUD + joins + aggregations) and least powerful in domains that require **complex state machines, real-time streams, or distributed transactions**—things where the "shape" of the API is deeply tied to the execution semantics, not just the data.

---

## The Deepest Question

The thing I find most interesting philosophically: **in this system, where is the "application"?**

In traditional software, the backend *is* the application. It has its logic, its state, its rules. In your system, the application is a **projection** that the agent constructs from a domain model, shaped by the specific client's needs. The same backend serves a mobile app, a data scientist's notebook, and a reporting dashboard—each getting a different "API" from the same underlying system.

The agent doesn't serve *an* API. It serves **the system's understanding of itself, filtered and shaped through the lens of each client's intent.**

That's a fundamentally different kind of backend. And I think the name "brain" is exactly right, because that's what it's doing: it holds the model, it reasons about requests, it evolves its own capabilities, and it decides what to expose.

It's less "API" and more **a mind with a body**, where the body (the actual data stores, the computed results) is separate but the mind decides what the body does.

---

Want to go deeper on any of these threads? The security model, the solidification mechanics, the client-facing contract, the domain model management—I could pull on any of these and see what falls out.

### User
In practical terms what options do I have in terms of the implementation language? Ideally it would be a Rust/Axium project but since it would need dynamic code I am not sure.

### Assistant
The user is asking about practical implementation language choices for this "living backend" system. They're leaning toward Rust/Axum but are concerned about the dynamic code generation aspect. Let me think through this carefully.

Key requirements for the implementation:
1. An LLM agent that interprets requests
2. Dynamic code generation / execution (creating new endpoints, queries, logic on the fly)
3. A solid, fast execution layer for "solidified" endpoints
4. State management (domain model, capability registry)
5. Data storage
6. Performance (the solidified path needs to be fast)

The tension: Rust is amazing for the execution layer but terrible for dynamic code generation/execution in the traditional sense. You can't just eval code at runtime in Rust.

Let me think through the options:

**Option 1: Rust/Axum as the core, with a dynamic layer**
- Rust handles: the HTTP server, routing, the solidified endpoints (generated at compile time or loaded as shared objects), the data layer, the performance-critical path
- Dynamic layer: The LLM agent could be a separate service (Python/Node) that communicates with the Rust core via gRPC or similar
- Code generation: Rust can generate code and compile it at runtime (but this is complex), OR it can use a scripting engine (Lua, WASM, etc.)
- The "generated endpoints" could be:
  - WASM modules (WASM in Rust is excellent)
  - Lua scripts (mlua crate)
  - Pre-compiled query plans stored in a database
  - Actually generated Rust code compiled at build time (not truly dynamic)
  - A query DSL that the Rust engine interprets (like a mini database query language)

**Option 2: Rust core + WASM sandbox**
- This is actually really compelling. The LLM agent generates WASM modules that get loaded into the Rust runtime. WASM is:
  - Sandboxed (great for security)
  - Portable
  - Fast (near-native)
  - Well-supported in Rust (wasmtime, wasmer)
  - The LLM can generate WASM via intermediate representations
  - You can compile WASM at runtime from source
- The agent generates a WASM module that implements the new capability
- The Rust runtime loads and executes it
- This gives you the "dynamic code" property while staying in the Rust ecosystem

**Option 3: Rust core + embedded scripting**
- Lua (mlua), JavaScript (via V8/QuickJS bindings like `rquickjs`), or Python (pyo3)
- The LLM generates a Lua/JS/Python script that implements the transformation
- The Rust core executes it
- Less "true" code generation but practical
- V8 in Rust is possible (deno_core, v8 crate) but heavy
- QuickJS (rquickjs) is lighter
- Lua is the lightest and very fast

**Option 4: Rust core + query plan / DSL approach**
- Instead of generating actual code, the LLM generates a **structured query plan** (JSON, or a typed Rust struct)
- The Rust execution engine is an **interpreter** for this query plan
- This is how many databases work: SQL → parse → query plan → execute
- The "dynamic code" is actually a dynamic *plan*
- Much safer, easier to validate, easier to cache
- The plan can include: source tables, joins, filters, aggregations, projections, transformations
- For truly novel logic, fall back to a scripting sandbox (WASM/Lua)

**Option 5: Polyglot - Rust execution + Python/TS agent**
- The LLM agent (the "brain") runs in Python or TypeScript where LLM SDKs are mature
- It communicates with the Rust/Axum execution core via gRPC, HTTP, or shared memory
- The agent sends "action plans" to the Rust core
- The Rust core executes them deterministically
- For code generation: the agent generates code (Python, SQL, or a DSL) and the Rust core interprets it
- This is the most pragmatic approach for a team

**Option 6: Full Rust with a custom IR/DSL**
- Design a custom intermediate representation for "what the system can do"
- The LLM generates this IR (constrained, typed)
- The Rust engine interprets the IR
- For things the IR can't express, fall back to WASM
- This is the most "Rust-native" approach
- Think of it like: the LLM is the compiler frontend, Rust is the backend

Let me also think about:
- The LLM interaction layer (calling LLM APIs)
- State management (the capability registry, domain model)
- Data storage (what databases)
- The "solidification" mechanism (when does a dynamic thing become static?)

I think the most honest answer is:

The Rust/Axum core is the right call for the execution layer. But the "dynamic code" problem has a spectrum of solutions, and the right answer depends on how "dynamic" you truly need to be. Most of the time, "dynamic" means "dynamic query plan," not "arbitrary code execution." For the truly novel cases, WASM or an embedded scripting language is the answer.

The LLM agent itself is probably better as a separate process (Python or even Rust with reqwest to call the LLM API), communicating with the core via a well-defined internal protocol.

Let me structure this as a practical exploration of the options, with tradeoffs, and a concrete recommendation.

# Implementation Language: Rust Core, But What About the "Dynamic" Part?

Your instinct is right to be uneasy. Let me separate the problem into layers, because "dynamic code" is doing a lot of work in that phrase and different layers need different solutions.

---

## The Layers That Actually Exist

When you decompose the system, the "dynamic code" problem isn't monolithic. You really have four distinct runtime responsibilities:

| Layer | What it does | Frequency | Needs to be dynamic? |
|---|---|---|---|
| **Agent / Brain** | Interprets intent, maintains domain model, decides what to do | Every novel request | Yes (LLM calls) |
| **Planner** | Translates intent into a concrete action (query plan, operation graph) | Every request until solidified | Semi — structured output, not free code |
| **Executor** | Runs the action against data stores, services | Every request | No — this should be fast and deterministic |
| **Solidifier** | Detects repeated patterns, generates stable endpoints | Rare, async | Yes — this *is* code generation |

The key realization: **you don't need arbitrary dynamic code execution on the hot path.** You need a *structured plan interpreter* on the hot path, and *real code generation* on a cold, async path.

That changes the language question a lot.

---

## The Rust/Axum Core: What It Handles Well

Rust + Axum is a strong choice for:

- **The HTTP server and routing layer.** Fast, no GC pauses, you control the connection lifecycle.
- **The executor.** Once a request is reduced to a concrete operation ("query table X, join Y, filter by Z, aggregate, shape into W"), this is a data pipeline. Rust is ideal. You're doing typed transforms over query results.
- **The data layer.** `sqlx` for Postgres, `tokio-postgres` for raw connections, whatever. Connection pooling, transaction management, all in Rust.
- **The capability registry / domain model.** A persisted, versioned registry of what the system can do. In Rust this is a typed structure backed by a database. You define your `Capability`, `Schema`, `Relationship` types and it's all checked.
- **The policy / security layer.** Deterministic, fast, no surprises. You want this in a language where you can *prove* certain invariants hold.

So the **80% steady-state path** (a solidified endpoint handling a request) is pure Rust. No dynamic code. No scripting engine. Just a typed query plan being executed. This is the path your production traffic lives on.

---

## The "Dynamic" Part: Your Real Options

This is where it gets interesting. Let me lay out the actual options, roughly in order from "most Rust-native" to "most pragmatic."

### Option A: Structured Query Plan + Rust Interpreter (No "Code" at All)

The LLM doesn't generate code. It generates a **typed operation plan** — a JSON or protobuf message describing what to do:

```rust
struct ActionPlan {
    steps: Vec&lt;Step&gt;,
    response_shape: ResponseSchema,
}

enum Step {
    Query { source: TableRef, select: Vec&lt;Field&gt;, filter: Predicate, join: Vec&lt;Join&gt; },
    Transform { input: FieldRef, function: TransformFn, args: Vec&lt;Value&gt; },
    Aggregate { group_by: Vec&lt;FieldRef&gt;, functions: Vec&lt;AggFn&gt; },
    ExternalCall { service: String, method: String, body: Value },
    Compose { left: FieldRef, right: FieldRef, op: ComposeOp },
    // ...
}
```

The Rust executor is an **interpreter** for this plan. It's a match statement over the enum. It's fast, type-safe, serializable, cacheable, and auditable.

The LLM's job is to produce this structured output (constrained decoding / function calling), not to write code. You validate the plan against the domain model before executing it.

**This handles maybe 85-90% of what you'll actually need.** "Get me all orders joined with customers, filtered by date range, grouped by region, sorted by revenue." That's a query plan. That's not code. That's a data structure.

**When it breaks down:** You need genuinely novel logic that doesn't fit the `Step` enum. A custom business rule. A transformation that's too weird to express in your DSL.

### Option B: WASM Sandbox for the Weird Cases

For the 10% of requests that need logic your plan interpreter can't express, the agent generates a **WASM module**. The Rust core loads and executes it via `wasmtime` or `wasmer`.

Why WASM specifically:

- **Sandboxed by construction.** The module can't touch the filesystem, network, or your Rust process memory unless you explicitly give it capabilities via WASI or host imports. This is your security boundary for untrusted (LLM-generated) code.
- **Fast.** Near-native execution. You're not paying the 10x penalty of an interpreted language.
- **First-class in Rust.** `wasmtime` is a Rust project. The integration is native. You load a `Vec&lt;u8&gt;`, you call a function, you get a result.
- **The LLM can generate it.** Not directly (LLMs are bad at writing raw WASM bytes), but it can generate **Rust or C code targeting `wasm32-wasip1`**, which you compile at build time. Or it can generate a higher-level IR you lower to WASM.
- **Loadable at runtime.** You don't need to recompile your Rust binary. A new WASM module is just a new file (or a new row in your capability registry).

The flow for a novel request:

```
Client: "I need to calculate a custom churn score per user
         based on login frequency, purchase velocity, and
         support ticket sentiment"

Agent:   This doesn't fit my standard query plan. I'll generate
         a custom transform function.

         → Writes Rust targeting wasm32
         → Compiles to .wasm (via a build step)
         → Registers the WASM module in the capability registry
         → The executor now knows: "for churn_score, call
           module `churn_calc.wasm`, function `compute`"

Next time: the request hits the fast path. Rust loads the WASM
module (or keeps it in memory) and calls it. No LLM involved.
```

### Option C: Embedded Scripting (Lua / QuickJS)

If WASM feels too heavyweight, you embed a small scripting language:

- **`mlua`** (Lua) — tiny, fast, trivially embeddable. The LLM generates a Lua function. The Rust core calls it via FFI. Security is a soft boundary (Lua can't do much damage, but it's not a hardware sandbox).
- **`rquickjs`** (QuickJS) — embeds the JS engine from Qemu. The LLM generates a JS function. Heavier than Lua, more familiar to the LLM (JS training data is enormous), but you're adding a non-trivial dependency.

The LLM is significantly better at generating Lua or JS than it is at generating Rust or WASM. This is a real practical advantage. You're trading some sandboxing strength for generation quality.

For a backend you trust your LLM output on (you validate it, you run it in a sandbox), Lua is the lowest-friction option. One `mlua` dependency, and you can eval a script in a few lines of Rust.

### Option D: Separate Agent Process (Python/TS) + Rust Core

The most pragmatic polyglot split:

```
┌─────────────────────────┐
│  Agent Service          │   Python (or TS)
│  - LLM API calls        │   Where the LLM SDKs are mature,
│  - Domain model mgmt    │   where prompt engineering tooling
│  - Plan generation      │   lives, where you iterate fast
│  - Code gen (for solidify)│
│  - Usage analytics      │
└────────────┬────────────┘
             │  gRPC / internal HTTP
             │  (ActionPlan messages)
┌────────────▼────────────┐
│  Core Service           │   Rust / Axum
│  - HTTP API             │
│  - Plan interpreter     │
│  - Data access (sqlx)   │
│  - WASM/script sandbox  │
│  - Capability registry  │
│  - Policy engine        │
└─────────────────────────┘
```

The agent is the **brain** — it thinks, plans, generates. The core is the **body** — it executes, serves, stores. They communicate via a typed protocol (protobuf over gRPC, or even just JSON over a local socket).

This lets you use Python for the LLM orchestration (where `langchain`, `openai` SDK, `anthropic` SDK, etc. are first-class) while keeping the execution path in Rust. The agent generates an `ActionPlan`, sends it to the core, the core executes it. For the rare code-gen case, the agent writes a script, the core runs it in its sandbox.

The overhead of the inter-process call is ~0.1ms on localhost. You're not paying for it on the hot path because solidified requests go straight to the core and never touch the agent.

---

## The Solidification Mechanism (The Real Code Gen)

This is the part that's actually "code generation" in the traditional sense, and it's **async, cold, and rare.** A request pattern has been seen 50 times. The agent decides to solidify it.

Here you have the most freedom because it's not on the hot path:

- **Generate a Rust handler function.** The agent writes a Rust function, you compile it (via `cargo` in a subprocess or via `cranelift`/`wasmtime` compilation), and you hot-swap it into the router. This is the most "Rust-native" approach. Compilation takes seconds, but this happens at 3 AM in a background job.
- **Generate a WASM module.** Same as above but lighter. No full Rust compilation.
- **Generate a query plan and just... store it.** No code gen at all. The "solidified endpoint" is just a pre-built `ActionPlan` with a nice URL. The executor runs it the same way. This is the simplest approach and handles most cases.

My honest recommendation: **start with "store a pre-built ActionPlan."** That's your solidification. No code generation. A "solidified endpoint" is just a named, versioned, cached query plan. You only need real code generation when the transform logic genuinely doesn't fit your plan DSL, and by then you'll know exactly what shape that gap takes.

---

## Concrete Stack Recommendation

If I were building this today, starting from your Rust/Axum instinct:

```
Core service:        Rust, Axum, tokio
Data access:         sqlx (Postgres)
Plan execution:      Native Rust interpreter over ActionPlan enum
Script sandbox:      mlua (Lua) for the 10% novel cases
                    (add wasmtime later if you need harder sandboxing)
Capability registry:  Postgres table, accessed via sqlx
Domain model:        Typed Rust structs, persisted as JSONB in Postgres

Agent service:       Python 3.12 (or Rust with reqwest if you want mono-language)
LLM calls:           OpenAI / Anthropic / local via their SDKs
Plan generation:     Structured output (JSON schema constrained)
Code generation:     Lua functions (for the sandbox)
                    or Rust→WASM (for the solidifier, later)
Inter-service:       gRPC (tonic) or plain HTTP + JSON

The LLM never touches your data directly.
It produces ActionPlans. The Rust core executes them.
```

The mono-language (all Rust) version is possible and I'd do it if the team is small and you want to minimize operational complexity. You can call LLM APIs fine from Rust with `reqwest`. The only thing you lose is the Python ML ecosystem, and for a system like this, you don't really need it. The LLM is a remote API call, not a local model.

---

## The One Thing I'd Push Back On

The temptation with this architecture is to make the LLM the **central bottleneck** — every request goes through it. Don't. The LLM should be:

1. **Consulted** when a request is novel (no matching capability in the registry)
2. **Consulted** asynchronously for solidification decisions
3. **Consulted** for schema evolution ("should this be a persistent field or a projection?")

And it should **not** be:
- In the path for any request that maps to a known capability
- Generating code on the hot path
- The thing that parses the request when a structured endpoint already exists

The LLM is the **architect and planner**, not the **operator**. The operator is your Rust interpreter. This is the difference between a system that's fast and a system that's a chatbot with a database behind it.

---

Does the ActionPlan interpreter approach feel like it would cover the "dynamic" needs you have in mind, or are you imagining a use case where the system genuinely needs to generate and execute arbitrary logic per-request? Because that changes the calculus significantly.
