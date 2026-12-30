# Web UI for large albums

Optional changes for [Navidrome v0.66.0](https://github.com/navidrome/navidrome/tree/759695ae53a36c004b48eb7ba3ddc2b87765c092), based on upstream commit `759695ae53a36c004b48eb7ba3ddc2b87765c092`. [large-albums.patch](large-albums.patch) is a separate modification of Navidrome under its [GPLv3 license](https://github.com/navidrome/navidrome/blob/v0.66.0/LICENSE). The Rust sync service works with the stock server too.

- For single-disc albums over 100 tracks, render 50 rows per page. Page controls appear above and below the table. The search field filters title, artist and track number across the whole album without server round trips. Disc subtitles and multi-disc playback retain the original table.
- Keep the complete ordered album for Play All, queue operations and row playback. The table shows a subset. Page controls do not reorder the library or change media IDs.
- Combine simultaneous identical requests for an album song list within a single login. Only an unmodified GET can share an active request. Results and errors are discarded when it settles.
- The provided build enables `VITE_FAVOURITES_HOME=true`. A listener without an explicit default view starts at favourite albums if the feature is available. Administrators keep the upstream default. **Settings → Personal → Default View** takes precedence. Favourites depend on the signed-in listener. This changes the browser, independent of Amperfy's own home screen.

## Build on a workstation

The helper expects a local upstream Git clone with tag `v0.66.0`, Bash, Node 24, npm, Go 1.27, Zig 0.15.2, `file`, `shasum` and standard Unix utilities. The output is a Linux amd64 executable for the musl-based image in [navidrome.compose.yaml](../../deploy/navidrome.compose.yaml). Keep the source, compiler versions and image revision together.

```sh
git clone --branch v0.66.0 --depth 1 https://github.com/navidrome/navidrome.git /path/to/clean-checkout
tools/navidrome/build.sh /path/to/clean-checkout /absolute/path/to/new/navidrome
```

The script checks the exact upstream commit, works in a temporary archive, uses the pinned dependency files, checks the patch, runs the upstream UI tests and verifies the Go module cache. Put package caches on the workstation. The executable contains the web UI. No additional proxy or background service is needed.

## Deploy and undo

1. Test the build on an isolated database copy, with music read-only. Check first, second and last pages, search, favourite albums, the login and an ordinary small album. Confirm the full queue and compare the IDs across pages. Keep the unmodified image locally.
2. With no active streams, take a coherent database backup. Verify the SHA-256 on both systems. Install the tested executable at `/opt/navidrome-local/0.66.0-pages3/navidrome`, mode `0755`, outside the data volume.
3. Put [navidrome.pages.yaml](../../deploy/navidrome.pages.yaml) next to the stock `compose.yaml` as `compose.override.yaml`. Preserve any previous overrides. Review `docker compose config` and verify music and the executable are mounted read-only. Apply with `docker compose up -d --no-deps --pull never navidrome`.
4. Verify `/ping`, `/app/` and `docker exec navidrome /app/navidrome --version`. The expected version includes `759695ae-pages3`. Reopen the web tab to pick up the new UI.
5. To revert only this patch, move the override aside and reapply the same stock Compose configuration. Retain the current database. Remove the binary override before any future upstream upgrade. Rebase the patch and repeat the tests before enabling it with another release.

The UI still fetches full album metadata to preserve queue operations. Rendering fewer rows addresses main-thread work and DOM size. It does not impose a hard memory cap on the browser.
