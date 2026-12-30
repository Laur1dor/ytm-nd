# Installation and recovery

[Русский](SETUP.md) · [Project](../README.en.md) · [Validation](VALIDATION.md)

Use one writer per state directory and library. Before migration, take a coherent backup of the database, state, M3U and audio. Keep the existing checkpoints, ID mappings and recovery journals. Test on a separate copy first.

## Modes

| Goal | Settings |
|---|---|
| Maintain an album from an existing Main playlist | Leave both like switches off. A public playlist can use `YT_API_KEY` |
| New Music likes to Main | Owner OAuth and `LIKES_TO_MAIN=true` |
| Also include new musical YouTube likes in Main | Additionally set `YOUTUBE_LIKES_TO_MAIN=true` |
| Make qualifying likes visible in Music | Opt in to [YouTube to Music](#youtube-to-music) |
| Preview changes | Add `--dry-run` to a supported mode |

Set `PLAYLIST_URL` to an ordinary account-owned playlist. Set new additions to appear first in YouTube. The initial Music scan requires an overlap with Main and considers the entries above the newest shared item. To start today, first add the newest liked Music item to Main manually. The first regular YouTube scan and first Music bridge scan only establish their respective boundaries. Keep global YouTube history import disabled.

## Native service

Use Linux, a Rust compiler compatible with `Cargo.toml`, Cargo, CA certificates and timezone data. You can build for the target on a workstation. Audio integration tests also require FFmpeg and ffprobe.

```sh
cargo build --release --locked --bins
sudo install -m755 target/release/ytm-sync target/release/ytm-authorize /usr/local/bin/
sudo install -d -m700 /etc/ytm-sync /home/ytm-sync/data /var/lib/ytm-inbox
sudo test -e /etc/ytm-sync/service.env || sudo install -m600 .env.example /etc/ytm-sync/service.env
```

Edit `/etc/ytm-sync/service.env` and adjust [ReadWritePaths](../deploy/ytm-sync.service) if the directories change. Keep credentials, cookies, state, playlist URLs and logs out of source control.

1. Check `findmnt -T /mnt/Music` and verify the actual remote volume before creating the `.ytm_share_ok` marker and `YTM` subdirectory on that volume. With `REQUIRE_SHARE=true` the service requires both a network filesystem and the marker. Set it to false only for deliberate local storage.
2. Keep `CONFIG_DIR` on local storage with locking and atomic renames. Use separate private configuration and inbox directories. Keep secrets in files with mode `0600`.
3. For OAuth, enable YouTube Data API v3 and use a [TV and limited-input client](https://developers.google.com/identity/protocols/oauth2/limited-input-device) for the playlist owner. Supply top-level `client_id` and `client_secret` strings in `CONFIG_DIR/oauth_client.json`, or set `YTM_OAUTH_CLIENT_ID` and `YTM_OAUTH_CLIENT_SECRET`. The client requests the broad YouTube scope. Review the account and requested permission before approval.
4. For a fresh installation only, run `CONFIG_DIR=/home/ytm-sync/data ytm-authorize --device` in a private interactive shell as the service owner with the writer stopped. Follow the Google prompt. The helper creates `oauth.json` and refuses to replace an existing grant. Back up an invalid grant privately before replacing it. The daemon refreshes access automatically while the refresh grant remains valid.

Run the following as the service administrator. Only source a trusted, shell-compatible env file with appropriate quoting. At runtime systemd reads it directly.

```sh
set -a
. /etc/ytm-sync/service.env
set +a
/usr/local/bin/ytm-sync --main
/usr/local/bin/ytm-sync --dry-run
# If managing likes
/usr/local/bin/ytm-sync --likes --dry-run
```

Check the owner, playlist order and counts. An existing correctly tagged collection can optionally run `--snapshot` followed by `--index` to seed the cache. Indexing stops if the existing tags, map or M3U need changes. Skip indexing on a new collection.

```sh
install -m644 deploy/ytm-sync.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now ytm-sync.service
systemctl is-active ytm-sync
/usr/local/bin/ytm-sync --status
journalctl -u ytm-sync --since '15 minutes ago' --no-pager
```

Status appears after the first cycle. Quiet idle cycles are normal. Logs may contain IDs and local paths.

## YouTube to Music

This optional integration uses a changeable, unofficial Music web interface and requires a separate valid session for the same channel. Enable the two like switches and set `enabled` to true and `channel_handle` to the exact account menu handle in `music_bridge.json`. A private `music_browser.json` contains the self-hosting operator's own authorized Music `cookie` header and optionally `x-goog-authuser` and `user-agent`. Protect these files like passwords.

Check `ytm-sync --check-music` and `ytm-sync --likes --dry-run`. Previews consume read quota. The bridge processes Main first. A specific new musical rating already set by the user and missing from Music may be temporarily removed and restored. A recovery record is saved before the change. Preserve `music_bridge_pending.json` until the restore is confirmed. If the Music session expires, renew the same account session and repeat the check. A mismatched recording or ambiguous response requires investigation.

Preserve `likes_checkpoint.json`, `youtube_likes_checkpoint.json` and `music_likes_checkpoint.json`. Each holds up to 50 recent IDs and a time boundary based on [playlistItems.snippet.publishedAt](https://developers.google.com/youtube/data/reference/rest/v3/playlistItems). A missing overlap stops the affected transfer.

## Audio and state

Supply authorized complete recordings in `MUSIC_INBOX`, named with their exact 11-character video ID, for example `AAAAAAAAAAA.opus`. Formats include Opus, Ogg Vorbis, FLAC, M4A and MP3. Publish by atomic rename after closing the file. The service validates format, available identity tags and duplicate claims. Without embedded identity tags, correct naming is essential. The original remains in the inbox. The service copies it into `MUSIC_ROOT/MUSIC_SUBDIR` and maintains the common album, album artist, track numbers and relative M3U. There is no transcoding or title matching.

The default `INBOX_MIN_KBPS=100` keeps lossy files below 100 kbps or with unknown audio bitrate in the inbox. Their IDs stay pending while other eligible files proceed. Set it to zero to disable the threshold. This check applies to new inbox imports only. FLAC, ALAC and existing library files are exempt. Bitrate alone cannot establish source quality.

`idmap.tsv` maps IDs to relative paths separated by a tab. `replacements.tsv` records explicitly approved alternatives. `unavailable.txt` excludes one ID per line from the outstanding report. Empty Main, interrupted pagination, a shrink of over 10% or a previously known missing file require investigation.

Keep `intake.pending.json`, `tag-copy.pending.json` and `opus-renumber.pending.json` after a crash. Resume with the same files and configuration. If identity or contents changed outside the process, inspect the conflict on a copy. Opus renumbering can update digits and the page checksum in place after verification. The fallback uses a temporary copy. Leave room for incoming files and at least the largest recording that may need rewriting.

## Operations

| Command | Effect |
|---|---|
| `--status` | Reports the last cycle, failure phase and deadline. Exits unsuccessfully if the status is missing, failed or over 120 seconds late |
| `--probe` | Read heads only. Exit 10 means work is pending |
| `--likes --signal-added` | Runs actual like processing. Exit 10 means at least one Main insert, including partial success |
| `--main` | Read Main without saving |
| `--snapshot` | Persist a complete Main snapshot without editing music or playlists |
| `--offline --dry-run` | Compare the local library with the snapshot without Google or writes. Add `--audit` to read embedded IDs |
| `--offline` | Write local changes based on the saved snapshot. Check freshness first |
| `--index` | Verify existing tags and write only the cache |
| No arguments | Run a full reconciliation. `--daemon` repeats |

After a successful library check, `--status` also prints the last reconciliation time (`library_at`), unique Main IDs (`main_ids`), local tracks including retained extras (`local_tracks`), excluded missing IDs (`unavailable`) and other missing IDs (`pending`). A successful Google probe can coexist with pending audio.

`/run/ytm-sync/status.json` reports counters since startup, Unix timestamps and the last duration. `LIKES_PROBE_SECONDS` defaults to 60 with a minimum of 30. `INTERVAL_SECONDS` defaults to 3600 with a minimum of 300. Changes to the inbox directory or `inventory.request` bring reconciliation forward. When Main is unavailable the daemon only previews the last good snapshot.

HTTPS uses the direct route by default. `routes.json` optionally contains one or two routes, such as `["socks5h://127.0.0.1:1080","direct"]` for an existing local transport. Transient reads have two retries after 2 and 8 seconds, or 0 and 2 seconds when switching routes. Ambiguous writes are not blindly retried. `recent-inserts.json` reserves an ID for five minutes. Cycle backoff is capped at 15 minutes. A daily quota failure pauses Data API work until 00:02 in Los Angeles, persisted in `youtube_quota.json`. The [optional transport unit](../deploy/ytm-egress.service) requires a separately provisioned executable and private configuration. Loopback in a container belongs to that container.

## Compose, Navidrome and rollback

Prepare `service.env` from `.env.example`, owner-only `./data` and `./inbox` directories and the existing `MUSIC_HOST_PATH`, default `/mnt/Music`. Container paths are `/config`, `/inbox` and `/music`. Do not share a live library between a Compose writer and systemd.

```sh
docker compose config -q
docker compose build
# New OAuth setup only
docker compose run --rm --entrypoint /usr/local/bin/ytm-authorize ytm-sync --device
docker compose run --rm ytm-sync --dry-run
docker compose up -d
docker compose exec ytm-sync ytm-sync --status
```

An explicitly set `RCLONE_REMOTE` enables `rclone copy` of the music subdirectory without destination deletions. Use `INCLUDE_RCLONE=true` for the container build or install rclone on the host. Store the private configuration in `CONFIG_DIR/rclone.conf`. Verify the destination first.

Run [Navidrome](../deploy/navidrome.compose.yaml) separately from its own data directory. Back up SQLite consistently before upgrades, bind music read-only and restrict port 4533 to trusted clients. Run an initial scan from the admin panel and verify both album and imported playlist. See the [optional large-album build](../tools/navidrome/README.md).

For rollback, stop only the writer, resolve pending rating or tag recovery, preserve current state and restore the previous executable with compatible configuration. Preview before resuming. Keep current checkpoints. Downgrading across a database migration requires a matching database backup.
