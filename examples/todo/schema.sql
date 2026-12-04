-- The table the example contracts use. In a real application TUD's agent creates it; here it
-- is made by hand so the example needs no model:
--
--   tud init 'todo lists'            (in this folder)
--   sqlite3 <name>.sqlite < schema.sql
--   tlb serve --dev-auth
CREATE TABLE IF NOT EXISTS todos (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    title TEXT NOT NULL,
    done INTEGER NOT NULL DEFAULT 0,
    owner_id INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
