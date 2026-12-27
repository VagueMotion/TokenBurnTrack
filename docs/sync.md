# Synchronization between PCs

The app can combine the usage of several PCs through
[TokenBurnTrack Server](https://github.com/VagueMotion/TokenBurnTrack-server), a small sync
server that you run yourself. Each PC sends what it read from its own logs and gets the data of
the others. Every PC keeps its full local database and works without the server.

Nothing is sent until you connect. [Privacy](../README.md#-privacy) lists what is sent. The
server does not encrypt its data, so whoever runs it can read it.

## Set up the server

You need a TokenBurnTrack Server newer than 0.3.0 and Docker on an x86-64 Linux machine that your
PCs can reach. Save this as `compose.yaml`, with your own setup code of at least 8 characters:

```yaml
services:
  tokenburntrack-server:
    image: ghcr.io/vaguemotion/tokenburntrack-server:latest
    container_name: tokenburntrack-server
    restart: unless-stopped
    ports:
      - "12847:12847"
    environment:
      SETUP_CODE: change-this-code
    volumes:
      - data:/data

volumes:
  data:
```

Run `docker compose up -d` and open `https://<server>:12847`. The browser warns about the
certificate, because the server made it itself. Continue only if its SHA-256 fingerprint is the
one that `docker logs tokenburntrack-server` prints. Then create your login with the setup code.
A server has one login, which all your PCs share. The web page also lists the connected
devices and can log them out.

Servers up to 0.3.0 speak plain HTTP, so your password and data can be read on the way. See
[Updating](#updating).

The database, the certificate and its key are in the `data` volume. The
[server README](https://github.com/VagueMotion/TokenBurnTrack-server#readme) covers the other
settings, the API and building from source.

## Connect a PC

On each PC, open *Settings → Synchronization*, enter the server address
(`https://<server>:12847`), username, password and a device name, and connect.

If the server made its own certificate, the app shows the certificate's SHA-256 fingerprint
before it sends anything. Compare it with the one in the server's log, and click
*Trust and connect* only if both are the same. If the server later shows another certificate
that is not from a public authority, synchronization stops with an error. Disconnect and connect
again only if you know that the certificate was replaced. Otherwise someone may be intercepting
the connection.

Give every PC a different device name. The server treats two PCs with the same name as one
device, and each login logs the other one out.

The first synchronization sends the whole history of this PC. After that, the interval
decides when the app synchronizes:

- **With each collection** (default): every time the app has read the logs.
- **Every N minutes**: 5 to 1440 minutes, stored as `server_sync_interval_minutes`.

*Sync with server now* does it at once. *Sync now* in the title bar reads the logs. If the
server cannot be reached, the data stays on this PC and is sent later.

`tbt-daemon` never synchronizes. What it collected is sent the next time the app does.

Costs are calculated on each PC with its own prices, so they can differ between PCs. Add
your own price overrides on every PC.

## Full sync

*Full sync* sends and gets everything again. Nothing is counted twice, except in the cases
under [Known limits](#known-limits). Run it:

- on every PC after you restored the server from a backup;
- after you changed `privacy` from `off` to another level, because messages of other PCs
  were not stored while it was `off`;
- if records were skipped, best after updating the app and the server.

## Updating

Servers after 0.3.0 use HTTPS. For this change, update the app on every PC first, because older
apps cannot connect to a server that made its own certificate. Then follow the
[upgrade steps of the server](https://github.com/VagueMotion/TokenBurnTrack-server#upgrade-from-030-or-older).

For other updates, update the server first, then the app on every PC. The app does not
synchronize with a server that is too old: it shows an error and changes nothing.

```sh
docker compose pull && docker compose up -d
```

## Login and disconnecting

The login is stored in `sync_account.json` in the data directory. It holds the server
address, username, device name, a token and the fingerprint of the certificate you trusted, but
no password. Treat the file like a password: the token gives access to the synchronized data.

*Disconnect* removes the token. Data already on the server stays there, and data from other
PCs stays in the local database. If the server cannot be reached, also log out this PC on
the server's web page. Lowering `privacy` does not remove what was already sent either.

## Known limits

- **Do not copy the data directory to another PC** that you also keep using. Both PCs would
  count as the same one, and each would miss Goose usage of the other.
- **Goose:** if you delete `tbt.sqlite` and synchronize again, Goose usage that this PC sent
  before is counted twice, because it looks like the usage of another PC.
- **Zed, Hermes Agent and Grok Build:** usage of a session is never added up across PCs.
  - If you copied their data folder to another PC and continued the same session on both, each
    of the two PCs shows its own usage of that session, and other PCs show only the larger one.
  - If you delete `tbt.sqlite`, usage that is read again can get the time of that reading, also
    on the other PCs.
  - A session with more than 16 MiB of usage data is skipped.
  - In rare cases a turn that a forked Grok Build session shares with its original is missing on
    another PC. A full sync on that PC brings it back.
- **Message previews:** after you raised `privacy` from `metadata_only` to
  `truncated_preview`, messages that were already synchronized stay without a preview on the
  other PCs.
- **Projects:** when a folder is later grouped into its git repository, calls that were
  already sent keep the old project path on the other PCs.
- **Session titles** can differ between two PCs that both read the same session.
