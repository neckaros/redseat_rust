-- The keys of a library encrypted by its clients, as its clients gave them (base64url).
ALTER TABLE Libraries ADD COLUMN keyring TEXT;
