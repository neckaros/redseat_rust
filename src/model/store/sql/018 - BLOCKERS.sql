-- What only a person can do before some of the server's work goes on (an anti-bot
-- check on a site, a sign-in), one per need (`need_key`: `verify:<domain>`,
-- `signIn:<plugin>`), with the work waiting on it. `need` is the need as JSON, `waiting`
-- the waiting work as JSON (what people see of each, and what runs it again), `opened`
-- when it was first met (ms).
CREATE TABLE Blockers (
  id TEXT PRIMARY KEY,
  need_key TEXT NOT NULL UNIQUE,
  need TEXT NOT NULL,
  opened INTEGER NOT NULL,
  waiting TEXT NOT NULL
);
