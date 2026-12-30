# YTM Sync

[Русский](README.md) · [Setup](docs/SETUP.en.md) · [Validation](docs/VALIDATION.md) · [Privacy](docs/privacy.md)

YTM Sync keeps an account-owned playlist and a single ordered Navidrome album in sync. The Rust service uses outbound HTTPS and has no listening port.

```text
YouTube Music likes (LM) ───┐
New musical likes (LL) ─────┴─→ Main → local snapshot of exact video IDs
                                                  ↓
Your recordings → read-only inbox → tagged album + relative M3U → Navidrome
```

## What happens after a like

1. With like processing enabled, the daemon checks the head of each selected list once a minute. It normally uses one or two requests on an idle cycle and reconciles the complete Main list once an hour.
2. Before inserting, it checks playlist ownership and existing IDs. It adds the oldest missing recording first and checks the first position after each insert. Set Main to put new additions first.
3. A confirmed insert triggers an immediate library check. The service imports finished, authorized local files with exact IDs. Playlist metadata alone cannot supply audio. See `missing.json` for outstanding IDs.
4. Album tags, track numbers and a relative M3U follow Main order. Local extras remain at the end. Removing a like does not remove a Main entry or a local file.

Like processing is opt-in. The first regular YouTube scan establishes a checkpoint. Only subsequent musical likes qualify. A separate, optional Music session can temporarily remove and restore a specific new rating to make it visible in Music. Read the [recovery instructions](docs/SETUP.en.md#youtube-to-music) before enabling this.

## Get started

```sh
cargo build --release --locked --bins
cp -n .env.example service.env
chmod 600 service.env
```

Configure your paths and account following [Setup](docs/SETUP.en.md). Preview with `ytm-sync --dry-run` before enabling writes. Use `ytm-sync --status` to check a running daemon without network access.

Choose [systemd](deploy/ytm-sync.service) or [Docker Compose](compose.yaml). Run one writer at a time. Optional components include a [Navidrome configuration](deploy/navidrome.compose.yaml), [large album web UI](tools/navidrome/README.md), [station artwork tools](tools/radio/README.md) and an [Amperfy patch](tools/amperfy/README.md) for two favorite albums on Home, offline storage checks and station covers.

The YTM Sync code is licensed under MIT. The separate Navidrome and Amperfy patches retain their upstream licenses.
