# Server tools

The programs the server downloads and runs: FFmpeg (with FFprobe), yt-dlp and gallery-dl.
The server's admins see their versions and update them from an app.

## Where the code is

| Part | Location |
| --- | --- |
| Versions, updates under way, access rule | `src/model/server_tools.rs` |
| Routes | `src/routes/server_tools.rs` |
| FFmpeg: download and swap | `VideoCommandBuilder::{download_in, update_in}` in `crates/redseat-video/src/lib.rs` |
| yt-dlp | `YydlContext::{initialize, update_now}` in `src/tools/video_tools/ytdl.rs` |
| gallery-dl and its list of sites | `binary::{initialize, update_now}` in `crates/redseat-gallery-dl/src/binary.rs` |
| Asking a program its version | `version_line` in `crates/redseat-process/src/lib.rs` |
| Types (`ServerTool`, `ServerToolId`, `ServerToolError`) | `domain::server_tool` of the shared crate `rs-plugin-common-interfaces` |

## Where they are, and when they are downloaded

| Program | Place | By itself |
| --- | --- | --- |
| FFmpeg, FFprobe | beside the server's executable | only when missing, at start: never updated by itself |
| yt-dlp | the `tools` folder of the server's folder | when missing or a week old |
| gallery-dl | the same | when missing or a week old (`docs/GALLERY_DL.md`) |

FFmpeg is the newest release of FFmpeg-Builds (evermeet.cx on macOS), never its `master`
build. A Docker container made again starts without FFmpeg, and downloads the newest.

## Routes

Both need the Admin role on the server: the share link of a file has none
(`docs/MEDIA_FILES.md` "Share link of a file").

- `GET /tools`: the programs, in the order above, each a `ServerTool`: `id` (`ffmpeg`,
  `ytDlp`, `galleryDl`), `version` (as the program says it; absent when it is not
  installed or doesn't run), `installed` (when its file was put in place, ms),
  `updating`, and `error`, why the last update failed. gallery-dl is left out where it
  has no executable (`binary::supported`). A version is asked once per file (its date and
  size).
- `POST /tools/:id/update`: starts the update to the newest version, whatever the one
  installed, and answers at once the `ServerTool`, `updating`. One under way goes on, no
  other starts. Another id is a 404.

There is no event: an app reads `GET /tools` again while one is `updating`. Updates and
their errors are kept in memory only.

`error` is a kind the apps word, the details go to the server's log: `download`, `run`
(the new version doesn't run here), `install` (the file could not be put in place),
`busy` (yt-dlp or gallery-dl still running after 5 minutes).

## An update never stops what runs

The new version is downloaded beside the old one and must tell its version first; a
failure keeps the old one.

- **FFmpeg** is swapped at once, also while videos are converted: what runs ends with the
  old one. `FFMPEG_LOCK` is only tried for the swap, never waited for: a conversion holds
  it for hours, and thumbnails would wait behind the update. On Windows a running file
  can't be replaced but can be renamed: the old one becomes `ffmpeg.exe.<id>.replaced`,
  removed at once when nothing runs it, else at the next update or start of the server
  (`remove_replaced_binaries`). What the server learned of the old FFmpeg (NVENC,
  `libvmaf`) is looked at again (`KnownOfFfmpeg`): a newer one may ask a newer driver.
- **yt-dlp and gallery-dl** are one-file executables that read their own file while they
  run: they are swapped once none runs. The lock is tried every second for 5 minutes, so
  new runs start meanwhile, then the update gives up (`busy`). It gives up the same way
  when a weekly update is itself waiting for a long run.
  Their version is asked with that lock too, never waited for: while one is replaced (or
  about to be), `version` is absent unless it is already known.
- gallery-dl's list of sites is downloaded again after the executable. A failure of the
  list alone is only logged: the one there is still used, and refreshed weekly.
