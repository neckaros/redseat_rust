-- A credential's login and password are optional (a cookies or token credential has
-- no login): their columns accept NULL. SQLite can't drop NOT NULL, so the table is
-- rebuilt, every value kept as it is.
CREATE TABLE Credentials_new (
  id   TEXT PRIMARY KEY,
  name TEXT    NOT NULL,
  source TEXT    NOT NULL,
  type TEXT    NOT NULL,
  login TEXT,
  password TEXT,
  preferences TEXT    NOT NULL,
  user_ref TEXT,
  refreshtoken TEXT,
  expires INTEGER,
  refused INTEGER,
  refused_reason TEXT
);
INSERT INTO Credentials_new (id, name, source, type, login, password, preferences, user_ref, refreshtoken, expires, refused, refused_reason)
  SELECT id, name, source, type, login, password, preferences, user_ref, refreshtoken, expires, refused, refused_reason FROM Credentials;
DROP TABLE Credentials;
ALTER TABLE Credentials_new RENAME TO Credentials;
