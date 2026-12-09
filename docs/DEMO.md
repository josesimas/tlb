# Demo script

A walk through TLB for a group of developers, from one `curl` to a scripted endpoint and the
exit. It takes about 35 minutes. Each act says what to type, what comes back and the one thing
to point at. Acts 1 to 6 build on each other; 7 to 9 stand alone and can be dropped if time
runs short.

| Act | Shows | Model calls | Minutes |
|---|---|---|---|
| 1 | An endpoint that didn't exist a moment ago | 1 | 4 |
| 2 | A whole resource, and whose rows are whose | 4 | 5 |
| 3 | Saying what you mean with a hint | 1 | 2 |
| 4 | What is refused without asking a model | 0 | 3 |
| 5 | The frontend changes its mind | 2 | 5 |
| 6 | Who may do what: a policy and real tokens | 2 | 5 |
| 7 | What is left on disk, and production | 0 | 4 |
| 8 | Logic that SQL can't say | 0 | 4 |
| 9 | Leaving | 0 | 3 |

The output shown is from a rehearsal. A model writes the tables and the SQL, so column names
and the order of fields will differ a little from run to run. Say so up front: it is part of
the point, and act 7 shows why it stops mattering.

## Before the audience arrives

1. Build both and put them on the `PATH`: `cargo install --path .` in this repository and in
   TUD's. TUD has to be recent enough to have `prepare`.
2. Give TUD a model: `tud tui`, once.
3. Have `curl` and a POSIX shell (Git Bash on Windows; the JSON quoting below doesn't survive
   PowerShell). `sqlite3` is needed for act 8 only.
4. Act 9 compiles a new Rust project, which takes a minute or two the first time. Run the act
   once beforehand and keep the `target` folder, or show the generated code and skip the run.
5. Open three terminals side by side and make the font large:
   - **A** runs TUD, **B** runs TLB (its log is worth watching), **C** is where you type.
6. In all three:

   ```bash
   mkdir demo && cd demo
   export TUD_TOKEN=any-long-secret-for-the-demo
   U=http://127.0.0.1:7884
   ```

Rehearse once the same day. If a first call fails on stage, read the error aloud and send it
again: the errors are written to be read, and a refusal is a feature you would have shown in
act 4 anyway.

## Opening (1 minute)

> Normally the frontend waits for the backend: someone designs a table, writes a migration,
> writes a handler, and then the form can be wired up. This turns it around. The frontend
> calls the endpoint it needs, and the endpoint comes into existence behind the call. A model
> does that work once, as a compiler. After that the model is out of the picture: what
> serves the second call is a small file with SQL in it.

## Act 1: An endpoint that didn't exist a moment ago

Terminal A, then B:

```bash
tud init 'a small shop with todo lists'
tud serve
```

```bash
tlb serve --explore --dev-auth
```

Point at B's log: **serving 0 contract(s)**. There is a database with no tables and a backend
with no endpoints.

Terminal C. `TLB-Dev-User: 7` stands in for a signed-in user until act 6.

```bash
curl -H 'TLB-Dev-User: 7' -d '{"title": "buy milk"}' $U/todos
```

Wait for it; this is the model working, about 5 to 8 seconds.

```json
{"created_at":"2026-12-09 10:53:25","done":false,"id":1,"title":"buy milk"}
```

> Nobody defined `todos`. It worked out a table from one request: an id, a `done` flag we
> never sent, a timestamp, and an owner.

Send another, and point at how long it takes:

```bash
curl -w '\n%{time_total}s\n' -H 'TLB-Dev-User: 7' -d '{"title": "walk the dog"}' $U/todos
```

About 2 ms. No model was involved. Show what answered it:

```bash
cat tlb/contracts/todos.create.yaml
```

```yaml
id: todos.create
match:
  method: POST
  path: /todos
auth: user
input:
  body:
    additionalProperties: false
    properties:
      title: { minLength: 1, type: string }
    required: [title]
    type: object
steps:
- name: todo
  sql: INSERT INTO todos (owner_id, title) VALUES (:auth_user, :title) RETURNING id, title, done, created_at
  expect: one
output:
  status: 201
  body: $todo
```

**The point:** this file is the endpoint. A JSON Schema for the input, one SQL statement with
bound parameters, the shape of the answer. The model wrote it; from here on fixed code runs
it. It can be read in a pull request.

## Act 2: A whole resource, and whose rows are whose

Each of these is a first call, so each takes a few seconds once. Watch B's log name them.

```bash
curl -H 'TLB-Dev-User: 7' $U/todos
curl -H 'TLB-Dev-User: 7' $U/todos/1
curl -H 'TLB-Dev-User: 7' -X PATCH -d '{"done": true}' $U/todos/1
curl -H 'TLB-Dev-User: 7' -X DELETE $U/todos/2
```

```text
tlb: compiled GET /todos as todos.list@1
tlb: compiled GET /todos/{id} as todos.get@1
tlb: compiled PATCH /todos/{id} as todos.update@1
tlb: compiled DELETE /todos/{id} as todos.delete@1
```

> It read `/todos/1` as `/todos/{id}`, and each new endpoint was told about the ones already
> there, so the list and the single todo have the same fields.

Now be someone else:

```bash
curl -H 'TLB-Dev-User: 8' $U/todos
curl -H 'TLB-Dev-User: 8' -X PATCH -d '{"done": true}' $U/todos/1
```

```json
[]
{"error":{"code":"not_found","message":"Nothing matches."}}
```

**The point:** user 8 can't see or change user 7's rows, and nobody asked for that. A new
table is private to each caller by default. That isn't left to the model's good sense: before
a contract is accepted, TLB reruns the request as a stranger who owns nothing and checks that
nothing of anyone else's changed and that the answer doesn't depend on anyone else's rows. A
plan that fails is thrown away and its schema change undone. (Act 6 changes the default.)

## Act 3: Saying what you mean with a hint

A bare `GET /todos/summary` doesn't say what a summary is. One header does:

```bash
curl -H 'TLB-Dev-User: 7' \
     -H 'TLB-Intent: how many of my todos are done and how many are open' \
     $U/todos/summary
```

```json
{"done":1,"open":0,"total":1}
```

**The point:** hints are only read on the call that compiles. Leave them in the frontend code;
on every later call they cost nothing. The SDK in `sdk/tlb.ts` sends them for you, along with
`TLB-Returns`, a JSON Schema of the response you expect.

## Act 4: What is refused without asking a model

Four requests, all answered in a millisecond or two, none of them reaching the model:

```bash
curl -H 'TLB-Dev-User: 7' $U/todoss
curl -H 'TLB-Dev-User: 7' -d '{"title": ""}' $U/todos
curl -d '{"title": "x"}' $U/todos
curl -H 'TLB-Dev-User: 7' -d '{"title": 5}' $U/todos
```

```json
{"error":{"code":"unknown_route","did_you_mean":"/todos","message":"No endpoint GET /todoss."}}
{"error":{"code":"invalid_input","details":[{"at":"/title","in":"body","message":"\"\" is shorter than 1 character"}], ...}}
{"error":{"code":"unauthenticated","message":"This endpoint needs a signed-in caller."}}
{"error":{"code":"contract_conflict","message":"todos.create@1 takes title as string, and this sends it as integer. Callers rely on that, ..."}}
```

Take them one at a time:

- A typo doesn't become a table. (`TLB-Create: true` says a name is meant.)
- The schema the model wrote is enforced on every call.
- No caller, no call.
- A known field with another type is a conflict, not a reason to change the contract. Someone
  relies on `title` being text.

## Act 5: The frontend changes its mind

> A week later the form gets a due date. Nobody tells the backend.

```bash
curl -i -H 'TLB-Dev-User: 7' -d '{"title": "post cards", "due": "2026-12-24"}' $U/todos
```

A few seconds, then, among the headers:

```text
tlb-contract: todos.create@1.1
tlb-compiled: true

{"created_at":"...","done":false,"due":"2026-12-24","id":3,"title":"post cards"}
```

The contract kept its name and gained a revision; the table gained a column. Now the old
frontend, still deployed somewhere:

```bash
curl -H 'TLB-Dev-User: 7' -d '{"title": "old client"}' $U/todos
```

```json
{"created_at":"...","done":false,"due":null,"id":4,"title":"old client"}
```

A filter is an extension too:

```bash
curl -H 'TLB-Dev-User: 7' "$U/todos?done=false"
```

**The point:** an extension is only accepted if nothing its callers rely on changed. Every
input it took is still taken with the same type, nothing became required, every field it
answered with is still there, and the very requests the contract was first made for are run
again. Other contracts on the same table are rechecked as well. Additions are safe; anything
else is refused and left to a person.

## Act 6: Who may do what

Until now everything was private to its owner and the caller was a header anyone can set. Stop
TLB in terminal B (Ctrl-C). In C, write a policy:

```bash
cat > tlb/policy.toml <<'EOF'
[entity.todos]
owner = "owner_id"

[entity.products]
read = "public"
write = "role:admin"

[routes]
deny = ["/admin/**"]
EOF
```

In B and in C, set a signing secret; in B start TLB again, this time without `--dev-auth`:

```bash
export TLB_TOKEN_SECRET=demo-secret-that-is-at-least-32-chars
tlb serve --explore
```

In C, make two tokens the way a sign-in service would:

```bash
ALICE=$(tlb token --sub 7)
ADMIN=$(tlb token --sub 1 --role admin)
```

Alice can't create a product, and the model is never asked:

```bash
curl -H "Authorization: Bearer $ALICE" -d '{"name": "lamp", "price": 40}' $U/products
```

```json
{"error":{"code":"forbidden","message":"This endpoint is for callers with the role admin."}}
```

An admin can, and then anyone may read, signed in or not:

```bash
curl -H "Authorization: Bearer $ADMIN" -d '{"name": "lamp", "price": 40}' $U/products
curl -H "Authorization: Bearer $ALICE" $U/products
curl $U/products
```

Two more refusals, both instant:

```bash
curl -H "Authorization: Bearer $ADMIN" $U/admin/users
curl -H "Authorization: Bearer ${ALICE}x" $U/todos
```

```json
{"error":{"code":"forbidden","message":"The policy doesn't allow this."}}
{"error":{"code":"unauthenticated","message":"The token isn't accepted: its signature is wrong."}}
```

**The point:** a request shows the shape of the data. It can't show who may see it. That
comes from a file a person writes and TLB never edits, and it is applied by fixed code three
times: before compiling, while checking the plan, and on every call. A client can't talk the
model into an admin endpoint, because the model isn't the one deciding.

## Act 7: What is left on disk, and production

Stop TLB (B) and TUD (A). In C:

```bash
ls tlb tlb/contracts tlb/tests
```

```text
tlb:            contracts  openapi.yaml  policy.toml  tests  usage.jsonl
tlb/contracts:  products.create.yaml  products.list.yaml  todos.create.yaml  todos.delete.yaml  ...
tlb/tests:      todos.create.test.yaml  todos.create.r1.test.yaml  ...
```

> This folder is the backend. It goes in git. A day of frontend work shows up as a diff of
> small files.

```bash
tlb test
tlb usage
```

`tlb test` replays the request each contract was made for, and the stranger check, keeping
nothing. `tlb usage` shows which contracts are called, how fast, and which never are.
`tlb/openapi.yaml` is rewritten whenever a contract changes; frontend types can be generated
from it, which closes the loop.

Now production. TUD is stopped; there is no model on this machine as far as TLB knows:

```bash
tlb serve
```

```bash
curl -H "Authorization: Bearer $ALICE" $U/todos/summary
curl -H "Authorization: Bearer $ALICE" $U/notes
curl -H "Authorization: Bearer $ALICE" -d '{"title": "x", "priority": 1}' $U/todos
```

```json
{"done":1,"open":2,"total":3}
{"error":{"code":"unknown_route","message":"No endpoint GET /notes."}}
{"error":{"code":"invalid_input", ...}}
```

**The point:** without `--explore` nothing is ever compiled or extended. An unknown route is a
404 and an unknown field is a 422. There is no path from a request to a model, because there
is no model. The variation between runs you saw earlier happened once, at development time,
and was reviewed as a diff.

Stop TLB.

## Act 8: Logic that SQL can't say

> A refund needs a guard between two writes: only a paid order, mark it refunded, record the
> refund. A list of statements can't say "only if".

This uses the hand-written example in the repository. Adjust the path to where it is:

```bash
mkdir ../shop && cp -r /path/to/tlb/examples/shop/tlb ../shop/
sqlite3 ../shop/shop.sqlite < /path/to/tlb/examples/shop/schema.sql
cat ../shop/tlb/contracts/orders.refund.yaml
```

Show the end of the file:

```yaml
  - name: refund
    script: |
      const order = db.run("order", { id: input.id });
      if (!order) fail(404, "not_found", "Nothing matches.");
      if (order.status === "refunded") fail(409, "already_refunded", "This order was refunded before.");
      if (order.status !== "paid") fail(409, "not_paid", "Only a paid order can be refunded.");
      db.run("mark_refunded", { id: order.id });
      return db.run("add_refund", { order_id: order.id, amount: order.total, reason: input.reason });
```

In B:

```bash
tlb serve --dir ../shop --dev-auth
```

In C:

```bash
curl -H 'TLB-Dev-User: 7' -d '{"item": "lamp", "total": 40}' $U/orders
curl -H 'TLB-Dev-User: 7' -X POST $U/orders/1/refund
curl -H 'TLB-Dev-User: 7' -X POST $U/orders/1/pay
curl -H 'TLB-Dev-User: 8' -X POST $U/orders/1/refund
curl -H 'TLB-Dev-User: 7' -d '{"reason": "arrived broken"}' $U/orders/1/refund
curl -H 'TLB-Dev-User: 7' -X POST $U/orders/1/refund
```

```json
{"id":1,"item":"lamp","status":"open","total":40.0}
{"error":{"code":"not_paid","message":"Only a paid order can be refunded."}}
{"id":1,"item":"lamp","status":"paid","total":40.0}
{"error":{"code":"not_found","message":"Nothing matches."}}
{"amount":40,"created_at":"...","id":1,"order_id":1,"reason":"arrived broken"}
{"error":{"code":"already_refunded","message":"This order was refunded before."}}
```

**The point:** the script decides, but it can only run the statements declared in its own
contract, and those are checked like any others. It has no files, no network and no other SQL.
It can't say who the caller is: `:auth_user` is bound by the gateway whatever the script
passes. The whole call is one transaction, undone if the script refuses or throws, with a
limit of 2 seconds and 16 MB.

Be straight about one thing: scripts are written by hand. The model writes statements only.

Stop TLB.

## Act 9: Leaving

> The fair question about anything like this is what happens when you outgrow it.

From the `demo` folder:

```bash
tlb eject ../ejected
ls ../ejected ../ejected/src/handlers
cat ../ejected/src/handlers/todos_update.rs
```

```rust
const TODO: &str = r#"UPDATE todos SET ... WHERE id = :id AND owner_id = :auth_user RETURNING ..."#;

pub fn handle(app: &App, call: &Call) -> Result<Reply, Failure> {
    let caller = call.caller()?;
    let mut p = INPUT.check(call)?;
    p.caller(caller);
    app.write(|tx| {
        let s_todo = tx.one("todo", TODO, &mut p, &[("done", Kind::Boolean)])?;
        Ok(Reply::new(200, s_todo))
    })
}
```

An ordinary Axum project: one handler per contract, the schema as a migration, the policy
written into the first line of each handler. If you pre-built it, run it against the same
database and send a request you sent before:

```bash
cd ../ejected
DATABASE=$(ls ../demo/*.sqlite) PORT=8080 TOKEN_SECRET=$TLB_TOKEN_SECRET cargo run
```

```bash
curl -H "Authorization: Bearer $ALICE" http://127.0.0.1:8080/todos/summary
```

**The point:** the same answer, from a project that has never heard of TLB, TUD or a model.
Choosing this is not a one-way decision. (A scripted contract isn't translated: its handler
keeps the script as a comment and answers 501 until someone writes it in Rust.)

## Closing (1 minute)

> Three things to take away. The model is a compiler here, not a runtime: it works once per
> endpoint, at development time, and what it produces is a file you can read. What is safe is
> decided by fixed code and a policy a person wrote, not by the model. And the result is
> yours: it lives in git, it runs frozen with no model anywhere near it, and you can eject it.

## Questions that usually come up

| Question | Short answer |
|---|---|
| What if the model writes bad SQL? | It has to prepare against the real database, bind every value, stay inside the tables the policy allows, change the schema only by adding to it, and pass the stranger test. Otherwise it is refused and its schema change undone. |
| Can a client inject SQL through a request? | Values are always bound. A plan that has a request's value written into its SQL is refused. |
| Can a client get the model to do something it shouldn't? | The request is passed to the model as data, and what the model returns goes through the same gates whatever it was told. The policy is never the model's to interpret. |
| What does a first call cost? | One model run of a few seconds. A refusal is remembered for a minute and a caller gets 30 compilations a minute. `tlb warm requests.http` compiles a file of sample requests ahead of time. |
| Where does the data live? | In one SQLite file that TUD also understands. TLB serves from its own connections to it. |
| What isn't there? | Sign-up and login (TLB checks tokens, it doesn't issue them), ownership through another table, two major versions side by side, `fetch` in scripts, and scripts written by the model. The README lists them. |
