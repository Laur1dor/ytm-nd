---
title: YTM Sync Privacy Policy
---

# YTM Sync privacy policy

Updated 30 December 2026.

YTM Sync is operated by the person who installs it. There is no central account database, advertising, sale of user data or analytics service in YTM Sync.

## Access and operations

The optional Google device grant requests the YouTube scope. The service uses it to read the selected account's playlist entries and liked lists, verify playlist ownership and add new matching IDs to the destination playlist. It does not remove destination entries when a like disappears. A public playlist can be read with a configured API key without enabling like processing.

The optional YouTube Music bridge uses the operator's separate Music browser session. It checks the expected channel and current rating. For a newly liked musical ID missing from Music it can temporarily remove and restore the like. An interrupted operation can leave the rating unset until recovery succeeds. The operator can disable the bridge after resolving any pending restoration. The service does not enable account-wide history import.

## Storage and transfers

The installation stores OAuth client credentials, tokens, optional Music session headers, playlist IDs, recent checkpoints, addition times, recovery journals, local paths and tag information on the operator's systems. Logs may contain recording IDs or local paths. The optional runtime status contains counters and timing information.

Google and YouTube receive the authentication and metadata requests needed to perform the selected operations. An explicitly configured network transport can observe connection metadata. Local recordings are read from the operator's library or inbox. If the operator enables a separate file mirror, that destination receives a copy of the configured music subdirectory. Library servers, backups, transport services and playback clients are controlled separately by the operator.

## Retention and revocation

The operator decides retention of files, logs and backups. State remains until replaced or removed by the operator. To stop ongoing access, stop the service, revoke its grant in [Google Account connections](https://myaccount.google.com/connections), invalidate the separate Music session if used and remove stored credentials and copies. Review recovery journals before deleting them. Deleting a checkpoint can change which entries qualify on the next run. Revocation does not undo prior playlist changes.

Contact the operator shown on the Google consent screen. For software issues use the [project issue tracker](https://github.com/Laur1dor/ytm-nd/issues) and exclude credentials, private URLs and unredacted logs.
