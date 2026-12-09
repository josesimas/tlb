import { Api, TlbError, USERS, type Record, type Todo } from "./api.ts";

type Filter = "all" | "open" | "done";

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const list = $<HTMLUListElement>("todos");
const empty = $<HTMLParagraphElement>("empty");
const summary = $<HTMLParagraphElement>("summary");
const notice = $<HTMLParagraphElement>("notice");
const calls = $<HTMLOListElement>("calls");
const form = $<HTMLFormElement>("add");
const title = $<HTMLInputElement>("title");
const users = $<HTMLSelectElement>("user");
const filters = [...document.querySelectorAll<HTMLButtonElement>("#filters button")];

let filter: Filter = "all";
let user = localStorage.getItem("user") ?? USERS[0].id;
let api = connect();

function connect(): Api {
  return new Api(user, show, (call) => {
    notice.hidden = call === null;
    notice.className = "notice";
    notice.textContent = call ? `Compiling ${call}: the backend is writing this endpoint…` : "";
  });
}

/** Adds a call to the record of what the backend did. */
function show(record: Record) {
  const item = document.createElement("li");
  const what = document.createElement("code");
  what.textContent = `${record.method} ${record.path}`;
  const status = document.createElement("span");
  status.className = record.status >= 400 || record.status === 0 ? "status bad" : "status";
  status.textContent = record.status ? String(record.status) : "failed";
  const by = document.createElement("span");
  by.className = "by";
  by.textContent = record.contract ?? record.error ?? "";
  const took = document.createElement("span");
  took.className = "took";
  took.textContent = record.ms >= 1000 ? `${(record.ms / 1000).toFixed(1)} s` : `${Math.round(record.ms)} ms`;
  item.append(status, what, by);
  if (record.compiled) {
    const tag = document.createElement("span");
    tag.className = "tag compiled";
    tag.textContent = "compiled";
    item.append(tag);
  }
  item.append(took);
  calls.prepend(item);
  while (calls.children.length > 30) calls.lastElementChild?.remove();
}

/** Says what went wrong, in the backend's own words. */
function complain(e: unknown) {
  notice.hidden = false;
  notice.className = "notice bad";
  // An answer that isn't one of TLB's own errors came from the proxy: nothing is behind it.
  if (e instanceof TlbError && e.code !== "unknown") {
    const meant = e.didYouMean ? ` Did you mean ${e.didYouMean}?` : "";
    notice.textContent = `${e.message}${meant}`;
  } else {
    notice.textContent = "The backend can't be reached. Is TLB running?";
  }
}

let latest = 0;

async function refresh() {
  // A refresh that was overtaken by a newer one (a filter clicked while a compile was still
  // running) doesn't get to draw over it.
  const mine = ++latest;
  try {
    // One after the other: on a new backend each of these is compiled, one at a time.
    const todos = await api.list(filter);
    if (mine !== latest) return;
    render(todos);
    const counts = await api.summary();
    if (mine !== latest) return;
    summary.textContent = counts.total === 0 ? "No todos yet." : `${counts.total - counts.done} open · ${counts.done} done`;
  } catch (e) {
    if (mine === latest) complain(e);
  }
}

function render(todos: Todo[]) {
  list.replaceChildren(...todos.map(row));
  empty.hidden = todos.length > 0;
}

function row(todo: Todo): HTMLLIElement {
  const item = document.createElement("li");
  item.className = todo.done ? "done" : "";

  const check = document.createElement("input");
  check.type = "checkbox";
  check.checked = todo.done;
  check.setAttribute("aria-label", `Done: ${todo.title}`);
  check.addEventListener("change", () => change(() => api.update(todo.id, { done: check.checked })));

  const text = document.createElement("span");
  text.className = "title";
  text.textContent = todo.title;
  text.title = "Double-click to rename";
  text.addEventListener("dblclick", () => rename(todo, text));

  const remove = document.createElement("button");
  remove.type = "button";
  remove.className = "remove";
  remove.textContent = "Delete";
  remove.setAttribute("aria-label", `Delete: ${todo.title}`);
  remove.addEventListener("click", () => change(() => api.remove(todo.id)));

  item.append(check, text, remove);
  return item;
}

/** Swaps the title for a field; Enter keeps the new one, Escape the old. */
function rename(todo: Todo, text: HTMLSpanElement) {
  const field = document.createElement("input");
  field.className = "rename";
  field.value = todo.title;
  field.maxLength = 200;
  field.setAttribute("aria-label", `Rename: ${todo.title}`);
  let settled = false;
  const settle = (keep: boolean) => {
    if (settled) return;
    settled = true;
    const next = field.value.trim();
    if (keep && next && next !== todo.title) {
      void change(() => api.update(todo.id, { title: next }));
    } else {
      field.replaceWith(text);
    }
  };
  field.addEventListener("keydown", (e) => {
    if (e.key === "Enter") settle(true);
    if (e.key === "Escape") settle(false);
  });
  field.addEventListener("blur", () => settle(true));
  text.replaceWith(field);
  field.select();
}

/** Makes a change, then shows the list as the backend now has it. */
async function change(work: () => Promise<unknown>) {
  try {
    await work();
  } catch (e) {
    complain(e);
    return;
  }
  await refresh();
}

form.addEventListener("submit", async (e) => {
  e.preventDefault();
  const text = title.value.trim();
  if (!text) return;
  title.value = "";
  await change(() => api.add(text));
  title.focus();
});

for (const button of filters) {
  button.addEventListener("click", () => {
    filter = button.dataset.filter as Filter;
    for (const other of filters) other.setAttribute("aria-pressed", String(other === button));
    void refresh();
  });
}

for (const { id, name } of USERS) users.add(new Option(name, id, false, id === user));
users.addEventListener("change", () => {
  user = users.value;
  localStorage.setItem("user", user);
  api = connect();
  void refresh();
});

void refresh();
