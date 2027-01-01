# Backup downloads

`GET /backups/:id/medias/db` downloads the latest database backup.
Library backups default to `library.rslibrary`, a Redseat restore package
containing library settings followed by the SQLite database.

Add `?sqlite=true` to download just the database as `database.sqlite`
(`application/vnd.sqlite3`). If the URL already has a token query parameter,
append `&sqlite=true`. Omitting the parameter or using `sqlite=false` preserves
the default download format.

The SQLite option also works for server database backups, which already contain
plain SQLite. It is ignored for media files other than `db`. Downloads use the
existing backup permissions and decryption. SQLite extraction streams the result
and does not support byte ranges or change the stored backup.

Use the `.rslibrary` package when importing a library back into Redseat; the SQLite
download does not include the library settings required by that importer.

The package of a library encrypted by its clients carries its keyring, see
`docs/LIBRARIES.md` "The keyring of a library". The one of a library the server protects
carries its key (`docs/LIBRARIES.md` "Protection by the server"): give the backup a password
when it goes to the same storage as the files. The package is sent again when the settings
of the library or its key change, not only its database.

# When the protection of a library is turned on or off

A backup has the files of a library as they are stored, and its package has the key to read
them. During a change both kinds of files are read with that key. Once the change is done
they no longer are, so the next backup sends all the files of the library again
(`forget_backup_versions`): a change of protection costs one full backup. A backup during
which a change ends is made again right after, as are the files sent while it changed.

# Version retention

After each run, a backup keeps the newest `maxVersions` content versions of each
media and `maxDatabaseVersions` of the `db` and `config` files, and removes the
older ones from the storage and from the database.

A version whose file is already gone from the storage (deleted by hand, or a
provider plugin answering 404) is dropped from the database like any other. A
version that can't be removed for another reason is logged and kept, so the next
run retries it; it never fails the backup.
