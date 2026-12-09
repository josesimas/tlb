# Demo script: the todo frontend

A walk through [examples/todo-frontend](../examples/todo-frontend) for a group of developers:
a page that was written before any backend existed for it, and gets one by being used. It takes
about 20 minutes. Each act says what to do, what the audience sees and the one thing to point
at.

This is the browser companion to [DEMO.md](DEMO.md), which tells the same story with `curl`
and goes further (policy, tokens, scripts, eject). Either stands alone. If you give both, give
this one first: it is the friendlier of the two.

| Act | Shows | Model calls | Minutes |
|---|---|---|---|
| 1 | A page with no backend | 0 | 2 |
| 2 | The page loads, and two endpoints appear | 2 | 3 |
| 3 | Using the page builds the rest | 5 | 5 |
| 4 | Two people, two lists | 0 | 2 |
| 5 | Change one line of the page | 1 | 4 |
| 6 | Freeze it | 0 | 4 |

The timings and outputs shown are from a rehearsal. A model writes the tables and the SQL, so
the seconds, and details such as which call arrives as an extension, vary from run to run.

## Before the audience arrives

1. Build `tud` and `tlb` and put them on the `PATH` (`cargo install --path .` in each
   repository). Give TUD a model: `tud tui`, once.
2. In `examples/todo-frontend`, run `npm install`.
3. Open three terminals and a browser, side by side, with large fonts:
   - **A** runs TUD, **B** runs TLB (its log is worth watching), **C** runs the page's dev
     server. Have `examples/todo-frontend/src/api.ts` open in an editor.
4. In A and B, in a new empty folder:

   ```bash
   mkdir todo-data && cd todo-data
   export TUD_TOKEN=any-long-secret-for-the-demo
   ```

5. In A only, create the database, and leave TUD stopped for now:

   ```bash
   tud init 'todo lists'
   ```

Rehearse once the same day. If a first call fails on stage, the page shows the backend's
error in a red box; read it aloud and try again.

## Opening (1 minute)

> Usually a page like this waits for a backend: a table, a migration, five handlers. Here the
> page was written first. It says what it needs, and the backend comes into existence when
> the page asks. A model does that once per endpoint. After that, the model isn't involved.

## Act 1: A page with no backend

Show `src/api.ts` in the editor. Scroll to the five functions at the bottom and stop on one:

```ts
add(title: string): Promise<Todo> {
  return this.call<Todo>("POST", "/todos", { title }, { intent: "add a todo, not done yet", returns: TODO });
}
```

> This is everything the page knows about its backend: a method and a path it made up, a
> sentence saying what it wants, and the shape it expects back. Nobody agreed any of this
> with a backend team. There are five of these.

In C, start the page, and open http://localhost:5173:

```bash
npm run dev
```

A red box: **The backend can't be reached. Is TLB running?**

**The point:** it really is just a page. There is nothing behind it yet.

## Act 2: The page loads, and two endpoints appear

In A, then B:

```bash
tud serve
```

```bash
tlb serve --explore --dev-auth
```

Point at B's log: **serving 0 contract(s)**. An empty database and a backend with no endpoints.

Reload the page. A notice appears while it waits:

> Compiling GET /todos: the backend is writing this endpoint…

After a few seconds the page settles on "No todos yet." Point at the panel at the bottom,
**What the backend did**:

```text
200  GET /todos/summary   todos.summary@1   compiled   3.8 s
200  GET /todos           todos.list@1      compiled   7.5 s
```

Reload once more. The same two calls, now in about 5 ms each and without the tag.

**The point:** the page asked for a list and a summary, and got a table and two endpoints.
The seconds were the model writing them, once. The milliseconds are what every call costs
from now on, with no model involved.

## Act 3: Using the page builds the rest

Do each of these once, slowly, and let the panel catch up before the next. Each first use
takes a few seconds and adds a line tagged **compiled**; B's log names it.

1. Type `buy milk` and press Enter. Then add `walk the dog`: the second one is instant.
2. Tick `buy milk`.
3. Double-click `walk the dog`, change it to `walk the cat`, press Enter.
4. Click **Done**, then **Open**.
5. Delete `walk the cat`.

The panel, read from the bottom up, is the story of the last two minutes:

```text
204  DELETE /todos/2        todos.delete@1     compiled   3.1 s
200  GET /todos?done=true   todos.list@1.1     compiled   3.6 s
200  PATCH /todos/2         todos.update@1.1   compiled   3.4 s
200  PATCH /todos/1         todos.update@1     compiled   3.9 s
201  POST /todos            todos.create@1                58 ms
201  POST /todos            todos.create@1     compiled   4.7 s
```

Stop on the `@1.1` lines.

> Ticking the box sent only `done`, so the update endpoint was made for `done`. Renaming sent
> `title`, which it had never seen. It didn't fail, and it didn't make a second endpoint: the
> same contract was extended, and became 1.1. The filter did the same to the list.

**The point:** an extension is only accepted if nothing an existing caller relies on changed.
Every input is still taken with the same type, nothing became required, every field it
answered with is still there, and the request the contract was first made for is run again.

## Act 4: Two people, two lists

Add one more todo so Alice has something. Then change **Signed in as** to Bob.

Bob sees "No todos yet." Add a todo as Bob, switch back to Alice: hers are there, his is not.

**The point:** nothing in the page asked for that, and nobody wrote a rule. A new table is
private to each caller by default, and that isn't left to the model's good sense: before a
contract is accepted, TLB reruns the request as a stranger who owns nothing and checks that
nobody else's rows changed or leaked into the answer. (`--dev-auth` takes the page's word for
who is calling. That is for a developer's machine; in production it is a signed token.)

## Act 5: Change one line of the page

> A week later the product owner wants a note on each todo. Watch what the backend developer
> has to do.

In the editor, in `add` in `src/api.ts`, send one more field:

```ts
return this.call<Todo>("POST", "/todos", { title, note: "added from the page" }, { ... });
```

Save. The page reloads itself. Add a todo, `post the cards`.

```text
201  POST /todos   todos.create@1.1   compiled   6.7 s
```

In a spare terminal, in `todo-data`, show what happened behind it:

```bash
grep -n "note" tlb/contracts/todos.create.yaml
```

```text
13:      note:
25:  sql: INSERT INTO todos (owner_id, title, note, ...) VALUES (:auth_user, :title, :note, ...) RETURNING id, title, done, created_at, note
43:    - ALTER TABLE todos ADD COLUMN note TEXT
```

**The point:** one line changed in the frontend. The table gained a column, the endpoint
accepts and returns it, and the list and summary kept working because they were rechecked
against the new table. The backend developer did nothing, and can read exactly what was done.

Undo the edit in the editor and save, so the page is as it was.

## Act 6: Freeze it

Show what an afternoon of clicking left behind:

```bash
ls tlb/contracts tlb/tests
tlb test
```

```text
todos.create.yaml  todos.delete.yaml  todos.list.yaml  todos.summary.yaml  todos.update.yaml
tlb: 7 of 7 test(s) passed; 0 contract(s) have no test
```

(The count depends on how many extensions your run made: each revision keeps its own test.)

> This folder is the backend. It goes in git and gets reviewed like any other change. The
> tests are the very requests the page made, kept so they can be replayed.

Now take the model away. Stop TUD in A and TLB in B, and in B start TLB without `--explore`:

```bash
tlb serve --dev-auth
```

Reload the page and use it: add, tick, filter, delete. Everything works, in milliseconds.

Then make the same kind of edit as in act 5, with a field the backend has never seen:

```ts
{ title, colour: "red" }
```

Save, and add a todo. A red box, instantly:

> The input doesn't fit this endpoint.

```text
422  POST /todos   invalid_input: The input doesn't fit this endpoint.   5 ms
```

**The point:** this is production. Without `--explore` nothing is ever compiled or extended:
an unknown field is a 422 and an unknown route a 404, and there is no path from a request to
a model because there is no model. Whatever varied between runs varied at a developer's desk
and was reviewed as a diff.

Undo the edit.

## Closing (1 minute)

> Three things. The frontend led: it asked for what it needed, in its own code, and never
> waited. The model was a compiler, not a runtime: it worked once per endpoint and left a
> file you can read. And what you ship is the frozen version, where the model is gone and
> the contracts are fixed. Where to go from here: the SDK is one file, `sdk/tlb.ts`, and the
> longer demo covers who may do what, logic beyond SQL, and how to leave.

## Questions that usually come up

| Question | Short answer |
|---|---|
| Do the hints slow every call down? | No. `intent` and `returns` are only read on the call that compiles. Leave them in the code. |
| What if two developers' pages ask for different things? | Additions are merged as extensions. A known field sent with another type is a 409 conflict and left to a person. |
| Can the page be run with no model at all? | Yes: `tlb serve --dir examples/todo --dev-auth` serves hand-written contracts that cover every call the page makes. |
| Why is there no CORS setup? | The dev server passes `/api` on to TLB, so the browser talks to one origin. |
| How do I get types for the answers? | `tlb/openapi.yaml` is rewritten whenever a contract changes; generate types from it. Here they are written by hand in `api.ts`. |
| What about real sign-in? | TLB checks signed tokens; it doesn't issue them. Pass `token` to `createClient` instead of the dev header. |
