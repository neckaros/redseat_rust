-- A plugin refused the credential (it answered 401): when (ms since epoch) and
-- the plugin's message. Cleared when the credential is changed.
ALTER TABLE Credentials ADD COLUMN refused INTEGER;
ALTER TABLE Credentials ADD COLUMN refused_reason TEXT;
