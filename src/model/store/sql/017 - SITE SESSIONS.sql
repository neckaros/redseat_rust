-- A site's session, one per domain: the cookies a browser got by passing the site's
-- anti-bot check (JSON list of cookies) and that browser's exact user agent. `stored`
-- is when the server stored it (ms).
CREATE TABLE SiteSessions (
  domain TEXT PRIMARY KEY,
  user_agent TEXT NOT NULL,
  cookies TEXT NOT NULL,
  stored INTEGER NOT NULL
);
