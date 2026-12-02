# Media files and range requests

`GET /libraries/:libraryid/medias/:id` serves a media's file (`routes/medias.rs::handler_get_file`, `model/medias.rs::library_file`). Query: `raw` (the file as stored), `unsupportedMime` (photos browsers cannot show, HEIC, RAW..., converted to JPEG with their colour profile), `page` (archives and albums).

## Ranges

`Range: bytes=start-end`, `bytes=start-` and `bytes=-count` (the last bytes) are answered `206` with `Content-Range` and the length of the part. A range outside the file is `416`. Without `Range`, the whole file is `200`. The path provider resolves ranges with `RangeDefinition::resolve`.

## Client-encrypted libraries (`crypt`)

Files are stored as `[312-byte header][encrypted thumbnail][encrypted data]` (redseat-crypto, AES-256-CBC with the media's IV). `media.size` is the size of the encrypted data.

- **Without `raw`**: the server serves the encrypted data only, after the header and thumbnail. A range addresses that data: `bytes=0-15` is its first block, and `Content-Range` is relative to it (`bytes 0-15/<media.size>`). Clients decrypt it themselves.
- **With `raw=true`**: the file as stored, header included; a range addresses the whole file.

Ranges let a player stream and seek encrypted data. CBC decrypts any block on its own: plaintext block `i` is `AES-decrypt(C[i]) XOR C[i-1]`, and `C[-1]` is the media's IV. To read plaintext bytes `a..b`, fetch from the block before the one holding `a` (or block 0) through the block holding `b`, then decrypt with the first fetched block as the IV. Only the last block of the data carries the PKCS#7 padding.

## Password-encrypted libraries (CTR)

Files are `[16-byte nonce][AES-256-CTR data]`, decrypted by the server. Ranges address the plaintext; the server shifts them past the nonce and answers in plaintext coordinates.
