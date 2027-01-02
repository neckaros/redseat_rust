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

# Encrypted backups

A backup with a `password` has its files encrypted in the second version of the format
(`docs/FORMAT_V2.md` of `redseat-crypto`, `src/model/backup_crypt.rs`). Without one they are
copied as the library stores them.

**The password.** `POST /backups` and `PATCH /backups/:id` take one. For the backup of a
library, `"encrypt": true` is enough: the server makes the password (32 letters and digits)
and its answer has it. A backup that already has a password keeps it. For a server backup
(no `library`), `encrypt` without a `password` is refused (400): once the server is lost, its
password has to be somewhere else, so the app proposes one to keep in a password manager.
The passwords of the backups are in the database of the server, in clear, and an admin of
the server reads them on `/backups`. They are also in the server backup, so its password is
the one to keep. Once encrypted, a backup stays so: an empty `password`, or `encrypt` set to
false, changes nothing.

**What an app should say**, from what `GET /backups` and `GET /libraries` already give:
- the backup of a library is encrypted and there is no server backup: its password is lost
  with the server unless it is copied;
- a library the server protects has a backup without a password in the storage of its own
  files: that storage then has the key beside what it opens, as the package carries it.

**The key.** One random key for each password a backup had, made the first time it is needed
(`Backups_Keys`), with the 106 bytes that open it from the password; each file carries them.
A restored backup may have several for one password: all are kept, the last one is used.
The files name their key (`Backups_Files.key`), so those sent with a former password are
still read. Removing a backup removes its keys and the list of its files, which stay in their
storage: note its password first to read them later.

**What each file says it is**, before the file itself once decrypted (`BackupFileInfos`, in
JSON): a media with all the library knew of it, the package of a library, the database or the
configuration of the server; the backup and library it belongs to, its dates, its size and
its `sourcehash`. The names in the storage are random: the list of the files of a
backup can be made again from the files and the password alone.

**Files sent again.** When a media is unchanged and its latest file in the backup isn't
encrypted with the key the backup has now (it is of the first version, had another password
or none), the next backup sends it again, after everything that is new and after the
database. **The first backup of a server that had encrypted backups in the first version
sends all of them again**, which takes long for a large one; stopped, it goes on at the next
run. The former file of each is removed as soon as the new one is sent, and the same database or
configuration at the end of the run: it is then no longer there in clear or with its former
key.
The package of the library is sent once more after them when it changed meanwhile, as they may
be stored with a key it got since. Former versions with another content stay until newer ones take their place ("Version
retention"). The files of the first version are read until then (`Backups_Files.iv`), with
the password their backup has.

# Restore

`src/model/restore.rs`. A lost server comes back from the place of its own backup (the one
without a `library`) and its password: its database and settings, with the keys of the
libraries, the passwords of the other backups, the sign-ins and the plugins. Each library is
then restored from its own backup. A library can also be restored alone, from the place and
the password of its backup. All of it is for the admins of the server.

**From a place.** `POST /backups/restore`, on a new server for the backup of a server:

```json
{ "source": "PluginProvider", "plugin": "<plugin id>", "credentials": "<credential id>",
  "path": "<folder>", "password": "...", "copy": false }
```

`source`, `plugin`, `credentials` and `path` are as in `POST /backups`. The answer (202) is a
`RestoreStatus`; the rest goes on in the background, told by the `restores` event
(`docs/SSE.md`) and by `GET /backups/restore`, which lists the restores made since the server
started. The files say what the place has:

- **a server**: its newest database and configuration are prepared beside those in use, then
  the server starts again with them (`restarting`). Nothing changes when it fails before.
  When they can't take their place at that start (a folder it can't write in), the server
  stops and says so in its log: it never runs with a part of them, and the next start goes on.
  Refused when this server has libraries (`alreadyThere`), and when the backup is of a newer
  version of the server (`newerServer`). What the server had is kept as
  `dbs/before-restore-database.db` and `before-restore-*` in its folder, until another
  restore. It takes the id, the token and the cloud address of the lost one; its port, domain
  and addresses stay those of this machine, and direct HTTPS asks a new certificate. The admin who asked stays
  an admin. Plugins are files a backup doesn't have: each is copied from the same plugin
  here, or downloaded again from its `repo`; the others are logged, to add again.
- **a library**: it is added with its former id, its settings and keys, and its backup, as a
  library to restore. Refused when it is on this server (`alreadyThere`). The admin who asked
  has it. The backup has no schedule: set one.

With `"copy": true` the lost server isn't lost: the restored one keeps its own registration,
and its backups have no schedule, so they don't write over those of the server that runs.

The other failures (`RestoreStatus.failure`): `wrongPassword` (the files are of an encrypted
backup this password doesn't open), `nothingFound`, `files` (below) and `other` (`error` says
what).

**A library.** A library to restore has `toRestore` (`ServerLibraryForRead`). It is known
with its settings but has no database yet, so its medias can't be read. When its folder isn't
the same on this machine, change it first (`PATCH /libraries/:id`); a folder that isn't an
absolute path here is refused (400). `POST /libraries/:id/restore` (202) then:

1. reads the files of its encrypted backups the server doesn't know: its list is as old as
   the last backup of the server;
2. takes its database from the newest package. Its keys are those the server saved, or those
   of the package when it was sent later;
3. brings back the file of each media that isn't in the library. Those that are there stay as
   they are. The version the database knows is taken first, then the newest: the media
   then has the hash and size of that one. A file the
   library reads as the backup has it is copied. Another one, as the protection or the key
   of the library changed since, is read with the key the backup has in its own package (or
   the one the server had before the restore) and written as the library writes its files.
   One that no key opens is logged, and an older version taken.

`missing` counts the medias whose file is nowhere. Files that couldn't be read or written end
the restore as `failed` (`files`): asked again, it only does what is left. So it does for a
restore stopped by `DELETE /libraries/:id/restore`, and by itself after the server starts
again. `toRestore` goes away once it is done. Until then the backups of the library don't
run, its protection doesn't change, and its files aren't converted. While the restore runs,
the library takes no new file and can't be removed (`RestoreInProgress`): stop it first.
`DELETE` on a restore that doesn't run takes the library as it is, without the files left;
it is refused (400) for a library that has no database yet. A restore is refused (400) while
a backup of the library runs.

It also works on a library in use that lost files, and a library without any backup starts
empty.

**What doesn't come back**:
- the files of a backup without a password don't say what they are: only those in the list of
  the server backup are known. A server backup without a password, or whose files are of the
  first version, isn't restored this way;
- pictures the library made or found (posters, faces) aren't in the backups; the thumbnails
  of medias are made again when they are asked;
- what changed since the last backup of each. The server backup is best made after those of
  the libraries, and made again after the password of one changed;
- several backups in the same folder: give each its own.

A storage has to list its files: a folder of the server, or a provider plugin with
`list_path` (`docs/PLUGINS.md` "Provider plugins").

The libraries to restore are in `Libraries_Restores`. A new setting of a library or of the
server that only makes sense on one machine is to be put back in `staging.rs`.

# When the protection of a library is turned on or off

A backup has the files of a library as they are stored, and its package has the key to read
them. During a change both kinds of files are read with that key. Once the change is done
they no longer are, so the next backup sends all the files of the library again
(`forget_backup_versions`): a change of protection costs one full backup. A backup during
which a change ends is made again right after, as are the files sent while it changed.

# Version retention

After each run, a backup keeps the newest `maxVersions` content versions of each
media and `maxDatabaseVersions` of the `db` and `config` files, and removes the
older ones from the storage and from the database. Those of medias sent
again with another key go one by one, as it may be the whole backup, and only while the
package sent by the run has the key of the library: what is left always opens with the
package beside it.

A version whose file is already gone from the storage (deleted by hand, or a
provider plugin answering 404) is dropped from the database like any other. A
version that can't be removed for another reason is logged and kept, so the next
run retries it; it never fails the backup.
