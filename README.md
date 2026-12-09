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

Two optional headers help the first call: `TLB-Intent` (a sentence on what the call should do)
and `TLB-Returns` (the JSON Schema of the response expected). Plain-language rules for the
server side go in `tlb/app.md`.

## What isn't there yet

- **Sign-in.** `--dev-auth` trusts the `TLB-Dev-User` header as the caller, which is only fit for
  a machine nobody else can reach. Without it nobody is signed in.
- **Policy.** Every new table is private to the caller who writes to it; there is no way yet to
  say otherwise, or to protect a route or a column.
- **Changing a contract.** A field the first call didn't send is refused afterwards; contracts
  are not extended or versioned yet.

These are phases 2 and 3 of the build order in the design.
