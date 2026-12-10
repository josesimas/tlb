# TLB

The living backend: a backend for web applications with no predefined API. A client calls the
endpoint it needs, and the endpoint comes into existence behind it. The data lives in a
TUD database, and TUD's agent does the designing.

The design is in [docs/DESIGN.md](docs/DESIGN.md).

## Trying it

Build `tlb` (`cargo build`) and `tud`, and set up a model for TUD (`tud tui`). Then, in an empty
folder:

```console
$ export TUD_TOKEN=some-long-secret
$ tud init 'todo lists'
$ tud serve &
$ tlb serve --explore --dev-auth
tlb: exploring: a request with no contract is compiled by TUD at http://127.0.0.1:7883 (database Todo-Lists-nizwn)
tlb: serving 0 contract(s) from .\Todo-Lists-nizwn.sqlite at http://127.0.0.1:7884
```

Call an endpoint that doesn't exist. The first call takes a few seconds while TUD's agent creates
the table and writes the SQL; every later call is served from the contract it left behind, with
no model involved:

```console
$ curl -H 'TLB-Dev-User: 7' -d '{"title": "buy milk"}' http://127.0.0.1:7884/todos
{"created_at":"2026-12-04T14:12:48Z","done":false,"id":1,"title":"buy milk"}
$ curl -H 'TLB-Dev-User: 7' http://127.0.0.1:7884/todos
[{"created_at":"2026-12-04T14:12:48Z","done":false,"id":1,"title":"buy milk"}]
$ ls tlb/contracts
todos.create.yaml  todos.list.yaml
```

Each contract is a small file: the input it accepts as JSON Schema, the SQL it runs with named
parameters, and the shape of the answer. [examples/todo](examples/todo) has a set written by hand.

Without `--explore`, TLB is frozen: it serves the contracts in `tlb/contracts` from the SQLite
file, needs neither TUD nor a model, and answers 404 to anything else. `tlb check` checks the
contracts against the database without serving.

`TUD_TOKEN` is a secret you make up. `tud serve` can change the schema and spends your model
login, so it only answers callers that send the token; TLB reads the same variable and sends it.
It only has to be the same on both sides (`--tud-token` passes it to TLB instead). Started
without one, `tud serve` makes one up and prints it. A frozen TLB never calls TUD and needs none.

### Several apps on one machine

An app is one folder: its SQLite file and its `tlb/` contracts. Each gets its own `tud` and
`tlb`, and the pairs only need different ports. The first can keep the defaults (7883 and
7884); a second, in its own folder:

```console
$ tud serve --port 7893 &
$ tlb serve --explore --dev-auth --port 7894 --tud http://127.0.0.1:7893
```

Point each `tlb` at the `tud` that serves the same database: another app's TUD would compile
against the wrong tables. The pairs can share a `TUD_TOKEN` or each have their own. Frozen apps
need no TUD, so in production it is one `tlb serve --port N` per app.

### Who is calling

`--dev-auth` trusts the `TLB-Dev-User` header (and `TLB-Dev-Role`), which is only fit for a
machine nobody else can reach. For anything else, set `TLB_TOKEN_SECRET` to a secret of 32
characters or more and have whatever signs your users in give them a JWT signed with it (HS256):
`sub` is who they are, `role` their role if any, `exp` when it stops working. Clients send it as
`Authorization: Bearer <token>`. `tlb token --sub 7 --role admin` prints one to try things with.

### Who may do what

`tlb/policy.toml` is written by a person and applied by fixed code: before a route is compiled,
while its plan is checked, and on every call. Without the file, every table is private to the
caller who writes to it.

```toml
[defaults]
new_entities = "owned"           # owned | shared-read | deny
owner_column = "owner_id"

[entity.todos]
owner = "owner_id"               # rows belong to the caller who created them

[entity.products]
private = ["cost"]               # no contract may read or write it
read = "public"                  # public | user | owner | role:<name> | deny
write = "role:admin"

[routes]
deny = ["/admin/**"]
```

### What a plan has to pass

A plan from the model becomes a contract only if its values are bound and not written into the
SQL, it stays within the tables and columns the policy allows, it changes the schema only by
adding to it, and it passes the stranger test: the same request is run for a caller who owns
nothing, inside a transaction that is rolled back, and must neither change a row of anyone
else's nor get an answer that depends on one. The request is kept in `tlb/tests`, and `tlb test`
runs every contract's test again without keeping anything.

A path a letter or two away from a known one (`/todoss`) is answered 404 with `did_you_mean`
and nothing is compiled; `TLB-Create: true` says the name is meant. A refusal is remembered for
a minute, and one caller may start 30 compilations a minute.

### When the frontend changes

While exploring, a request that sends a field its contract has never heard of extends the
contract: `POST /todos` with a new `due`, or `GET /todos?done=false`. The contract keeps its id
and version and gains a revision (`todos.create@1.1`). An extension is refused unless everything
the contract's callers rely on is still there: every input it took, with the same type and
nothing newly required; every field it answered with; and every request it was made for, which
are run again. Other contracts on a table that grew are checked the same way.

A known field sent as another type (`done: "archived"` where it is true or false) is a 409
`contract_conflict`: that is changed by a person, by editing the contract and its `version`. A
missing required field or a bad value stays a 422. Frozen, nothing is ever extended.

### Around the contracts

- `tlb/openapi.yaml` describes the contracts and is rewritten whenever one changes; `tlb openapi`
  writes it on demand. Frontend types can be generated from it.
- `tlb warm requests.http` sends a file of sample requests to a running TLB, so endpoints are
  compiled before anyone waits for them. The file doubles as a record of what the frontend calls.
- `tlb/usage.jsonl` gets a line per call (route, status and time; never what was sent), and
  `tlb usage` says which contracts are called, how fast, and which never are. `--no-usage` turns
  it off. Don't commit it.
- [sdk/tlb.ts](sdk/tlb.ts) is a small fetch client that sends the hints and the token and turns
  error answers into a `TlbError` with its code.
  [examples/todo-frontend](examples/todo-frontend) is a todo page built on it, with a panel
  that shows which calls were compiled.

### Logic beyond SQL

A step can be a script instead of a statement: the body of a JavaScript function, for a guard
between two writes or a decision SQL is awkward at. [examples/shop](examples/shop) refunds an
order only if it was paid:

```yaml
steps:
  - name: order
    run: called            # runs only when the script asks, with the values it gives
    expect: optional
    sql: SELECT id, total, status FROM orders WHERE id = :id AND owner_id = :auth_user
  # ... mark_refunded and add_refund, also `run: called`
  - name: refund
    script: |
      const order = db.run("order", { id: input.id });
      if (!order) fail(404, "not_found", "Nothing matches.");
      if (order.status !== "paid") fail(409, "not_paid", "Only a paid order can be refunded.");
      db.run("mark_refunded", { id: order.id });
      return db.run("add_refund", { order_id: order.id, amount: order.total, reason: input.reason });
```

A script gets `input` (already checked against the schemas), `auth` (`user` and `role`),
`db.run` for the statements of its own contract and `fail(status, code, message)`. It can reach
nothing else: no files, no network, no other SQL. The statements are checked like any others,
the caller they bind is the gateway's and not the script's to say, the whole call is one
transaction that is undone if the script refuses or throws, and a run gets 2 seconds and 16 MB.
The stranger test runs scripts too. Scripts are written by a person: the compiler writes only
statements, and a contract with a script is not extended by a request.

### Leaving

`tlb eject <folder>` writes the contracts out as an ordinary Axum project: one handler per
contract with its SQL and input schemas in plain sight, a small support module, and the schema
as a migration. The result needs neither TLB nor TUD nor a model, and answers the same requests
the same way. The policy is applied once, at eject time, and becomes the first line of each
handler. A script isn't translated: its handler holds the script as a comment and answers 501
until it is written in Rust.

### Hints

Two optional headers help the first call: `TLB-Intent` (a sentence on what the call should do)
and `TLB-Returns` (the JSON Schema of the response expected). Plain-language rules for the
server side go in `tlb/app.md`.

## What isn't there yet

- **Signing in.** TLB checks tokens; it doesn't issue them, and has no users table of its own.
- **Ownership through another table.** A row is someone's only by a column of its own table. An
  order line that belongs to a caller through its order isn't understood yet.
- **Two versions side by side.** A contract that has to break its callers is edited by hand;
  the old and the new version aren't served together.
- **Answers that grow by a hint.** A `TLB-Returns` that asks for more than a contract answers
  with doesn't extend it: hints are only read when something is compiled.
- **Types from types.** The SDK takes the expected response as a JSON Schema; it doesn't derive
  one from a TypeScript type.
- **Scripts from the compiler.** TUD's `prepare` returns statements only, so a script is always
  written by hand. Scripts also have no `fetch`: they can't call other services yet.
- **Undo for served writes.** Rows written through contracts are outside TUD's journal.
