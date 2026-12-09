# Todo frontend

A small todo page written before any backend existed for it. It uses the SDK in
[sdk/tlb.ts](../../sdk/tlb.ts) and nothing else: no framework, two dev dependencies (Vite and
TypeScript).

Everything the page asks of a backend is in [src/api.ts](src/api.ts): five calls, each naming
the endpoint it wants, a sentence of intent, and the shape it expects back. Run against TLB in
explore mode, the first use of each call compiles its endpoint; the panel at the bottom of the
page shows every call, which contract answered it, how long it took, and which ones were
compiled.

## Run it

Three terminals. TUD needs a model (`tud tui`, once).

```bash
mkdir todo-data && cd todo-data
export TUD_TOKEN=any-long-secret
tud init 'todo lists'
tud serve
```

```bash
cd todo-data
export TUD_TOKEN=any-long-secret
tlb serve --explore --dev-auth
```

```bash
cd examples/todo-frontend
npm install
npm run dev
```

Open http://localhost:5173. The first load takes a few seconds twice over, while the list and
the summary are compiled; after that each call takes a few milliseconds. Adding, ticking,
renaming (double-click a title), filtering and deleting each compile or extend an endpoint the
first time they are used. Switch between Alice and Bob to see that each has their own todos.

The dev server passes `/api` on to TLB at `http://127.0.0.1:7884`; set `TLB_URL` to point it
elsewhere. To run without a model, start TLB on the hand-written contracts instead
(`tlb serve --dir examples/todo --dev-auth`, see the main README): those cover every call the
page makes, so nothing is compiled.

`--dev-auth` takes the page's word for who is calling, which is only for a developer's
machine. With real tokens, pass `token` to `createClient` instead of the header.
