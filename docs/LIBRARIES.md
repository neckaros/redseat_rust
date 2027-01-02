# Library updates

`PATCH /libraries/:id` changes a library. It needs the Admin role on the library
and returns the library as it is after the change. Fields left out of the body
(`name`, `source`, `root`, `credentials`, `plugin`, `settings`) are not changed.
The body is `ServerLibraryForUpdate`, and the encryption calls give
`LibraryEncryptionStatus`: all in `domain::library` of
the shared crate `rs-plugin-common-interfaces`, with `ServerLibraryForAdd`.

## Settings

`settings` is merged into the stored settings, as a JSON Merge Patch (RFC 7396).
Send only what changes:

| In the body | Effect |
|-------------|--------|
| setting left out | kept as it is |
| setting with a value | replaced by that value |
| setting set to `null` | cleared |

```
PATCH /libraries/{libraryId}
{ "settings": { "maxStreams": 3, "epgUrl": null } }
```

sets `maxStreams`, clears `epgUrl` and keeps every other setting. A list such as
`mapProgress` is replaced as a whole, not merged item by item.

Leaving a setting out no longer clears it: send `null` for that. Sending back the
whole settings object still works, but it writes every setting it holds, so a
change made elsewhere in the meantime is overwritten. Two requests that change
different settings are both kept.

### Available settings

| Setting | Type | Notes |
|---------|------|-------|
| `faceThreshold` | number | Above 0 and at most 1 |
| `ignoreGroups` | boolean | |
| `preductionModel` | string | |
| `embeddings` | boolean | See `EMBEDDINGS.md` |
| `embeddingsPaused` | boolean | Read-only, see below |
| `mapProgress` | `{ from, to }[]` | |
| `dataPath` | string | |
| `epgUrl` | string | IPTV |
| `maxStreams` | integer | IPTV, at least 1 |

`embeddingsPaused` belongs to the server. It changes only through
`POST /libraries/:id/medias/embeddings/pause` and `.../resume`; a value sent in
`settings` is ignored, whatever it is.

### Errors

| Status | When |
|--------|------|
| `422` | A setting the server does not know (a typo such as `maxStream`), or a value of the wrong type. The body names the setting. |
| `400` | A value out of range, with the reason in `error.value.message`. Only the settings present in the request are checked. |

Nothing is changed when a request is refused.

## The keyring of a library (`keyring`)

A library its clients encrypt (`crypt`) has a keyring once it uses the second version of
the format (redseat-crypto, `docs/FORMAT_V2.md`): its keys, encrypted with its passphrase,
in base64url without padding. Every user who can read the library gets it with the library
(`GET /libraries`, `GET /libraries/:id`, the `library` event), and opens it with the
passphrase. The server can't; it reads only its library, its revision and the id of the
current key, to check what clients send (`docs/MEDIA_FILES.md` "Libraries with a keyring").

`PUT /libraries/:id/keyring` with `{ "keyring": "..." }` (Admin role on the library) sets
the first one, or the one that follows: a new passphrase, or new keys. It answers the
library, and sends the `library` event.

| Status | When |
|--------|------|
| `409 CHANGED_SINCE_READ` | It isn't the one after the stored one (its revision, plus one): another device changed it first. Read the library again, and make the change from its keyring. |
| `400 INVALID_ENCRYPTION` | Not a keyring, or one of another library. |
| `400` | The library isn't `crypt`, or the server encrypts it with a password. |

A copy is kept with the files, `.keyring-<library id>.rsk` at the root of a library in a
folder (with the library's images for a plugin's storage), so that they can still be opened
without the server. `GET /libraries/:id/clean` leaves it. It is removed with the files, when the library is deleted with its
content.

A new library is created without a keyring (`400` with one): a keyring names its library,
whose id isn't known yet. The `.rslibrary` backup of a library has its keyring. Restored,
the library has a new id: its clients read its files with the former keyring, and set one
of its own before they write: until then the server takes nothing new
(`400 INVALID_ENCRYPTION`, `WrongObject`).

## Protection by the server (`passwordProtected`)

The server can encrypt the files of a library itself, to hide them from the storage they
are on (`docs/MEDIA_FILES.md` "Libraries protected by the server"). It makes the key and
keeps it: nobody is asked for anything. All the calls need the Admin role on the library.

| Call | Effect |
|------|--------|
| `PUT /libraries/:id/encryption` | Protects the library: all its files are encrypted. The body is ignored: older apps send a password, which isn't used. |
| `DELETE /libraries/:id/encryption` | The opposite: all its files are decrypted. |
| `GET /libraries/:id/encryption` | `LibraryEncryptionStatus`: how far a change is. |
| `GET /libraries/:id/encryption/key` | `{ "recoveryKey": "..." }`, never cached: the key as text, to keep apart. With it the files can be opened without the server (`docs/FORMAT_V2.md` of redseat-crypto). `404` when the library isn't protected. |

The first two answer `202`. What is written from then on is as asked; the files and images
already there are converted one by one in the background, and the library stays usable: both
kinds are read until none is left (`docs/MEDIA_FILES.md` "Conversion of the files",
`library-status` events in `docs/SSE.md`). It goes on after a restart of the server. Asked
again meanwhile, a change is tried again at once; asked the other way, it goes back. They
answer `400` when the library is already so, is `crypt` or is virtual. To change the key,
stop the protection and, once it is done, start it again.

The `phase` of the status is `running`, `failed` when files couldn't be converted
(`lastError`: the change is tried again a day later, the library being used meanwhile),
`completed` for a change that ended since the server started, or `idle`. During a change
`targetPasswordProtected` says what was asked, and `processedItems` of `totalItems` how far
it is. A library created with a `password` is protected from the start, with a key
of its own.

The key is in the database of the server (`Libraries.password`, as JSON: `masterKey`, the
recovery key; `password`, the one its files were encrypted with by earlier servers;
`converted`, once no such file is left; `change`, `on` or `off` while the protection is being
turned on or off) and in the `.rslibrary` backup of the library (`docs/BACKUPS.md` "Encrypted backups"): a
library restored from it reads its files. A library protected by an earlier server gets
its key when the server starts (`give_library_keys`).

Earlier servers closed a library while they changed its protection, and kept what was done
in a table of their own (`library_encryption_jobs`). A library left in the middle of it
stays closed, and the log says so: only that server can finish it.

## A library to restore (`toRestore`)

A library that comes from a backup and isn't whole yet has `toRestore` (true, left out
otherwise) where `signIn` is given. It may have no database: its medias can't be read, its
settings can be changed (its folder above all). `POST /libraries/:id/restore` restores it
and `DELETE` stops it, or takes the library as it is when none runs. While one runs, the
library takes no new file and can't be removed. See `docs/BACKUPS.md` "Restore".

## Plugins to sign in again (`signIn`)

A library as `GET /libraries`, `GET /libraries/:id`, the answers of `POST /libraries`
and `PATCH /libraries/:id` and the `library` event give it (`ServerLibraryForRead`)
lists in `signIn` the plugins of the library whose
credential a plugin refused (it answered 401, see `docs/PLUGINS.md` "A refused
credential"):

```json
"signIn": [{ "plugin": "<plugin id>", "name": "Site", "since": 1765000000000 }]
```

It is left out when there is none. Every user who can read the library sees it, so
a client can tell them that an admin has to sign in again; it carries nothing of the
credential. The plugins of a library are those enabled for it (the plugin's
`libraries`, with the plugin's credential) and the plugin storing its files (the
library's `plugin`, with the library's `credentials`), each listed once. The server
keeps the list in memory (`LibrarySignIns`, `src/model/credentials.rs`) and reads
it again when a credential is refused, changed or removed, when a plugin is added,
changed or removed, and when a library is added, changed or removed; each library
whose list changed gets a `library` event (`updated`).
