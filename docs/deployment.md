# Deployment guide

This guide walks through deploying Dunder alongside an existing `lnd` node, either with the published Docker image or directly from source under `systemd`.

Dunder holds a macaroon for an `lnd` node with funds in it and a SQLite database recording who is owed a channel (and, if the Lightning Box custodial inbox is enabled, users' custodial balances). Follow the isolation, file-permission, reverse-proxy, and backup steps carefully.

The commands below use files from this repository (`deploy/`, `config.example.json`), so have a checkout of it on the machine, at the commit or release you deploy.

## What you need

- **lnd v0.21 or later** (tested against `v0.21.8-beta`), running on the **same host** as Dunder. Keeping Dunder and `lnd` on the same host keeps their clocks in step (wallet signatures are accepted within ±30 seconds) and avoids silent network drops on the HTLC interceptor stream (see [docs/design.md](design.md)).
- **Confirmed on-chain funds in lnd's `default` wallet account across several UTXOs.** Channel opens spend only confirmed coins (`min_confs = 1`, `spend_unconfirmed = false`), so change from one channel open cannot fund the next until it confirms. Dunder also requires confirmed balance above `lnd`'s anchor reserve plus 10,000 sat per uncommitted or in-flight channel open.
- **A domain name with HTTPS** terminated by a reverse proxy (Caddy, nginx, etc.). Dunder itself serves plain HTTP and refuses every `/admin/api/` request that did not arrive over HTTPS through a trusted proxy.

## 1. Configure lnd

### `lnd.conf` settings

Dunder checks what it can at startup and refuses to start with a clear error if a required setting is missing.

**Required:**

- `store-final-htlc-resolutions=true` — checked at startup (`GetInfo.store_final_htlc_resolutions`); without it, Dunder cannot confirm via `LookupHtlcResolution` that every payment part is final before opening a channel.
- `protocol.option-scid-alias=true` and `protocol.zero-conf=true` — required when `channel.zeroConf` is `true`; checked at startup (feature bits 46/47 and 50/51).
- `protocol.simple-taproot-chans=true` — required when `channel.taproot` is `true`; checked at startup (staging feature bits 180/181). If `channel.taproot` is `false`, leave anchor channels enabled (do **not** set `protocol.no-anchors=true`; Dunder checks feature bits 22/23).

**Leave off:**

- `gc-canceled-invoices-on-startup` and `gc-canceled-invoices-on-the-fly` — Dunder reads cancelled invoices from `lnd` to confirm the payer was refunded before marking an LSP request `cancelled`. If `lnd` deletes a cancelled hold invoice while a request is `settling`, Dunder leaves it `settling` until an admin resolves it via `cancel-settling`.
  - The Lightning Box custodial inbox does not need them either. Anyone can ask for a custodial invoice, and each request creates one in `lnd`; once such an invoice has expired and `lnd` has cancelled it, Dunder deletes that one invoice itself (`DeleteCanceledInvoice`), so they do not pile up and the LSP's cancelled hold invoices stay where they are.
- `requireinterceptor` — with this enabled, `lnd` stalls or fails every forward whenever Dunder is stopped, including payments to wallets' channels; without it, `lnd` forwards normally while Dunder is down.

**Never delete `lnd`'s payment history while the custodial inbox is in use:**

- Never run `lncli deletepayments` (or otherwise clear `lnd`'s payment records) for as long as the Lightning Box custodial inbox is in use — including for withdrawals that are already `paid`. Dunder relies on `lnd`'s payment history to resolve any payout whose answer was lost (`TrackPaymentV2`), and recovery from a restored database relies on `lnd`'s complete payment history to know what was paid out after the backup was taken. A payout deleted from `lnd` and missing from a restored database leaves no record anywhere and would be paid a second time (see [docs/lightning-box.md](lightning-box.md#withdrawals)).

**Other lnd notes:**

- Leave `max-cltv-expiry` at its default (`2016` blocks) when the Lightning Box custodial inbox is in use. Dunder accepts withdrawal invoices with a final CLTV delta of up to 300 blocks; an `lnd` whose limit is not above 303 refuses to pay such an invoice before it records the payment, and the withdrawal then waits for an admin as `unknown`.
- Leave `max-commit-fee-rate-anchors` at its default (`10` sat/vB). If you raise it, raise `receive.extraChannelCapacitySat` as well (`281` sat per sat/vB plus `2,000` sat; see [docs/design.md](design.md)).
- Dunder trusts exactly the certificate in `lnd.tlsCertPath` and no other; it does not check the name in it against `lnd.grpcAddress`. So `lnd`'s certificate needs no extra names (`tlsextraip`, `tlsextradomain`) for Dunder, whatever address Dunder reaches it at. When `lnd` renews its certificate, copy the new `tls.cert` to Dunder and restart Dunder.
- If Dunder connects to `lnd` at an address other than `127.0.0.1` (a Docker bridge address, a container name), `lnd` must listen there: add an `rpclisten` line for that interface.
- Leave `grpc.client-ping-min-wait` at its default (`5s`). Do not raise it to `20s` or more, and do not set it to `0` (which `lnd` reads as five minutes). Dunder sends an HTTP/2 keepalive ping after 20 seconds without traffic on a connection that has a call or stream open, and closes and replaces a connection whose ping is not answered within 10 seconds; `lnd` closes a connection that pings more often than `grpc.client-ping-min-wait` allows. `grpc.client-allow-ping-without-stream` can stay off: Dunder does not ping a connection that has nothing open, except that a call starting on a connection that has been quiet for 20 seconds sends its ping first, which `lnd` tolerates unless several calls in a row went unanswered.

### Bake a restricted macaroon

Never give Dunder `admin.macaroon`. Bake a restricted macaroon containing only the 19 RPC URIs listed in [deploy/lnd-macaroon-permissions.txt](../deploy/lnd-macaroon-permissions.txt) (the same file verified by the end-to-end test suite). Because every entry is a single RPC URI rather than a broad `entity:action` pair, `lnd` refuses calls Dunder never makes, including `SendCoins`, `SendPaymentV2`, and `CloseChannel`.

```sh
# A new directory that only your user can enter; nothing is baked if it cannot be made.
bake_dir="$(mktemp -d)" && (umask 077 && lncli bakemacaroon \
  --save_to="$bake_dir/dunder.macaroon" \
  $(grep -Ev '^[[:space:]]*(#|$)' deploy/lnd-macaroon-permissions.txt))
```

If you enable the Lightning Box custodial inbox (`lightningBox.custodial.enabled: true`), bake the macaroon from **both** [deploy/lnd-macaroon-permissions.txt](../deploy/lnd-macaroon-permissions.txt) and [deploy/lnd-macaroon-permissions-custodial.txt](../deploy/lnd-macaroon-permissions-custodial.txt) (which adds `uri:/lnrpc.Lightning/AddInvoice` for receiving custodial payments, `uri:/lnrpc.Lightning/DeleteCanceledInvoice` for removing its own expired invoices, and `uri:/lnrpc.Lightning/DecodePayReq`, `uri:/routerrpc.Router/SendPaymentV2` and `uri:/routerrpc.Router/TrackPaymentV2` for withdrawals):

```sh
bake_dir="$(mktemp -d)" && (umask 077 && lncli bakemacaroon \
  --save_to="$bake_dir/dunder.macaroon" \
  $(grep -hEv '^[[:space:]]*(#|$)' \
    deploy/lnd-macaroon-permissions.txt \
    deploy/lnd-macaroon-permissions-custodial.txt))
```

Keep the custodial permissions on the macaroon for as long as any custodial balance, unfinished custodial payment, or unfinished withdrawal remains in the database, even after switching `lightningBox.custodial.enabled` off. Nodes that do not use the custodial inbox should keep baking from `deploy/lnd-macaroon-permissions.txt` alone so their macaroon cannot send payments.

To run the read-only custodial audit command (`dunder box audit`, see [Restoring a backup with the Lightning Box custodial inbox](#restoring-a-backup-with-the-lightning-box-custodial-inbox)), bake a separate read-only macaroon on demand from [deploy/lnd-macaroon-permissions-audit.txt](../deploy/lnd-macaroon-permissions-audit.txt) (`GetInfo`, `ListInvoices`, `ListPayments`, `LookupHtlcResolution`) and pass it via `--macaroon`:

```sh
audit_dir="$(mktemp -d)" && (umask 077 && lncli bakemacaroon \
  --save_to="$audit_dir/audit.macaroon" \
  $(grep -Ev '^[[:space:]]*(#|$)' deploy/lnd-macaroon-permissions-audit.txt))
```

Never pass the audit macaroon to the running Dunder daemon (Dunder does not need `ListPayments`). `$audit_dir` belongs to you and no other user can enter it, the `dunder` user included, so the audit does not read the macaroon from there: step 4 of the restore procedure copies it into a directory of the user the audit runs as. Delete both once the audit is finished.

Bake into a new private directory, as above, and never straight onto the place Dunder reads it from: `lncli` writes the file with the permissions the shell's `umask` leaves (on most systems readable by every user of the machine), and when the file already exists it keeps that file's old permissions, whatever the `umask`. The private directory and the `umask 077` each keep the new file private on their own. From there, `install` puts it in place with the owner and mode you name, replacing an older file instead of writing into it; the commands are in [Running with Docker](#4-running-with-docker) and [Running without Docker](#5-running-without-docker-systemd), and they end by deleting `$bake_dir`. Bake the whole list, also when `nodePolicy.rejectPublicToPublicForwards` is off: it is the list the end-to-end tests run with.

Treat `dunder.macaroon` as a secret: anyone who holds it can settle hold invoices and open channels with pushed amounts from your node (and, with the custodial permissions included, create invoices and send Lightning payments via `SendPaymentV2`). Store it readable only by the Dunder user:

- **Without Docker (`systemd`):** `/etc/dunder/dunder.macaroon`, owned by `root:dunder`, mode `0440`.
- **With Docker:** a host file owned by `65532:65532` (mode `0400`) or `root:65532` (mode `0440`), bind-mounted read-only (`:ro`) into the container.

## 2. Write the configuration file

Start from [config.example.json](../config.example.json). Every section is summarised in [README.md](../README.md#configuration); Dunder validates the whole file at startup and rejects unknown keys so typos cannot go unnoticed.

**Settings you must set for your node:**

- `listenAddr`: bind to `127.0.0.1:8080` when running behind a reverse proxy on the same host, or `0.0.0.0:8080` inside a private Docker network (never publish port `8080` directly to the internet).
- `publicDomain`: canonical public HTTPS URL, e.g. `"https://dunder.example.com"` (lower-case, no trailing slash, no explicit `:443`). With an `http://` URL, Dunder logs a warning and disables `/admin/api/`.
- `databasePath`: path to the SQLite file (e.g. `"/var/lib/dunder/dunder.db"`). Relative paths resolve against the config file's directory.
- `lnd.grpcAddress`, `lnd.tlsCertPath`, `lnd.macaroonPath`, `lnd.publicNodeAddress`: how Dunder connects to `lnd` and the `host:port` advertised to wallets in `/api/v1/info`.
- `limits.trustedProxies`: IP address(es) or CIDR(s) of your reverse proxy (e.g. `["127.0.0.1"]` for a local proxy, `["172.30.0.2"]` with [deploy/compose.yaml](../deploy/compose.yaml), or Docker's bridge address with `docker run -p`; see [Running with Docker](#4-running-with-docker)).
- `dashboard` (optional): set `"dashboard": { "dir": "/usr/share/dunder/dashboard" }` to serve the web dashboard at `/admin/`. Omit it to disable the static dashboard.
- `lightningBox` (optional): Lightning Addresses (`enabled`, optional bare lower-case `domain` defaulting to the host of `publicDomain`, `reservedAliases`, `maxConnections`, default `10000`, range `1..=100000`, and optional `custodial`). Omit it or set `"enabled": false` to leave all Lightning Box routes off (`404`); Dunder refuses to start with `lightningBox` switched off while the database holds custodial balances, unfinished custodial payments (`unpaid`, `settled`, or `review`), or unfinished withdrawals (`reserved`, `sent`, or `unknown`).

**Settings that guard funds (review before going live):**

- `channel.openingEnabled`: master on/off switch for accepting requests, settling payments, and opening channels. The admin dashboard's runtime pause switch can pause channel opening, but can never turn it on when `channel.openingEnabled` is `false`.
- `onChainFee.maxFeeSat`, `onChainFee.maxFeeRateSatPerVbyte` (at least `2`; channel opens use `lnd`'s estimate plus 1 sat/vB), and `onChainFee.userFeePercent` (`0`–`100`).
- `receive`: `enabled`, `maxPaymentSat`, `minPaymentFeeMultiplier` (at least `2`), and `extraChannelCapacitySat` (at least `10000` sat). `maxPaymentSat + extraChannelCapacitySat` must stay within `[20000, 16777215]` sat.
- `purchase`: `enabled`, `minChannelCapacitySat` (at least `20000`), `maxChannelCapacitySat` (at most `16777215`), `baseFeeSat`, and `feeRatePpm`. The numbers in `config.example.json` are placeholders; set your own pricing before enabling `purchase`.
- `invoice`: `expirySecs`, `finalCltvDelta`, `maxHoldSecs`, and `minHtlcExpiryBlocks` (at least `19`; `lnd` auto-cancels held HTLCs 18 blocks before expiry).
- `limits`: `maxUnpaidRequestsPerPubkey`, `signedRequestsPerPubkeyPerMinute`, and `requestsPerIpPerMinute`.
- `nodePolicy.rejectPublicToPublicForwards`: whether to register the HTLC interceptor that rejects forwards between two public channels.
- `lightningBox.custodial` (optional; absent or `"enabled": false` keeps the custodial inbox off): `withdrawalsEnabled` (default `true`; set to `false` to refuse new withdrawals and stop sending payouts, especially before starting Dunder on a restored database), `maxPaymentSat`, `maxBalanceSat`, and `maxTotalBalanceSat` (`0 < maxPaymentSat <= maxBalanceSat <= maxTotalBalanceSat`, msat within `2^53 - 1`), `maxUnpaidInvoicesPerUser` (default `20`), `invoicesPerIpPerMinute` (default `10`), and `invoiceExpirySecs` (default `600`, range `60..=86400`). Remember these bound new invoices (an overpayment or concurrent paid invoices can push a balance above `maxBalanceSat` or `maxTotalBalanceSat`; see [docs/lightning-box.md](lightning-box.md)). Keep `lightningBox.enabled` on while winding down custodial balances; switch `lightningBox.custodial.enabled` to `false` to stop accepting new custodial payments while still crediting payments already made and letting users withdraw existing balances.

## 3. Reverse proxy

**Dunder's HTTP port must not be reachable from the network except through your reverse proxy.**

- With [deploy/compose.yaml](../deploy/compose.yaml), Dunder publishes no host ports and is reachable only by Caddy over the private `internal` Docker network.
- With `systemd`, or `docker run` on the host's network, bind `listenAddr` to `127.0.0.1:8080` so nothing outside the machine can connect directly to Dunder.
- With `docker run` on Docker's bridge network, publish the port on the loopback address only (`-p 127.0.0.1:8080:8080`).

What Dunder requires from the reverse proxy (see [docs/admin-api.md](admin-api.md#reverse-proxy-requirement)):

1. **Terminate HTTPS** for `publicDomain` and forward requests to Dunder over plain HTTP.
2. **Set `X-Forwarded-Proto: https` itself** on every HTTPS request and never pass through a client-supplied value. Every `/admin/api/` request (including `GET /admin/api/login` from admin Lightning wallets) is refused with `403 HTTPS_REQUIRED` unless the direct TCP peer is in `limits.trustedProxies` and sends a single `X-Forwarded-Proto: https` header.
3. **Set `X-Forwarded-For`** with the client's IP address. When the direct TCP peer is in `limits.trustedProxies`, Dunder inspects `X-Forwarded-For` from right to left and rate-limits by the rightmost entry that is not itself a trusted proxy (IPv6 bucketed by `/64`).
4. **If Lightning Box is enabled:**
   - **Pass WebSocket upgrades** on `/api/v1/box/connect` (`Upgrade` and `Connection` headers, and a read timeout above Dunder's 70-second idle timeout so Dunder's 30-second pings keep connections open).
   - **Route `/.well-known/lnurlp/` on `lightningBox.domain` to Dunder.** If `lightningBox.domain` is the same host as `publicDomain`, the existing proxy rule already covers it; if it is a separate domain, add a site block for that domain forwarding `/.well-known/lnurlp/` to Dunder (with `X-Forwarded-For` set).
   - **Raise open-file (`NOFILE`) limits** on both Dunder and the reverse proxy for `lightningBox.maxConnections`. A connected wallet holds one socket in Dunder and two in the proxy (one to the wallet, one to Dunder). The default `maxConnections` is `10000`; `deploy/dunder.service`, `deploy/compose.yaml`, and the `docker run` command below give Dunder `16384` open files and `deploy/compose.yaml` gives Caddy `32768`, which covers the default with headroom. Raise both if you increase `maxConnections`, the proxy's to more than twice that number. With nginx, also raise `worker_rlimit_nofile` and `events { worker_connections ...; }` (its default `worker_connections` is much lower than `20000`).

What breaks if proxy settings are wrong:

- **Proxy IP missing from `limits.trustedProxies`**: every `/admin/api/` request fails with `403 HTTPS_REQUIRED`; Dunder ignores `X-Forwarded-For` and rate-limits all traffic under the proxy's own IP; and Dunder's 16-concurrent-connections-per-peer limit applies to the proxy itself.
- **`X-Forwarded-Proto` missing, duplicated, or not `https`**: every `/admin/api/` request fails with `403 HTTPS_REQUIRED`.
- **`X-Forwarded-For` missing or malformed from a trusted proxy**: Dunder falls back to the proxy's own IP, putting all users in one rate-limit bucket.

Both examples below are for **one** proxy that takes connections straight from the internet. With a CDN or a second proxy in front, the proxy next to Dunder sees the CDN's address, not the client's, and with these examples every wallet behind the CDN would share one rate limit. In that case let the proxy accept connections only from the CDN, and then it depends on how the CDN reports the client's address (its documentation says):

- **The CDN writes the address it saw into `X-Forwarded-For` itself**, appending it to whatever the client sent or replacing that. Have the proxy append the address it sees in turn (nginx: `$proxy_add_x_forwarded_for`; Caddy: `trusted_proxies` with the CDN's ranges), and add the CDN's address ranges to `limits.trustedProxies`. Dunder takes the rightmost address in `X-Forwarded-For` that is not a trusted proxy, which is then the one the CDN wrote. Caddy with `trusted_proxies` also passes on the `X-Forwarded-Proto` the CDN sent: if the CDN does not set that header from the client's own connection, set it in the proxy (`header_up X-Forwarded-Proto https` on a site that is reached over HTTPS only), or every `/admin/api/` request can be refused with `403 HTTPS_REQUIRED`.
- **The CDN passes a client's `X-Forwarded-For` through unchanged, or reports the address only in a header of its own.** Do not trust the CDN's ranges then: the rightmost address that is not a trusted proxy would be one the client chose, and a client could pick a new one for every request. Have the proxy set `X-Forwarded-For` to the value of the CDN's own header instead (nginx: `proxy_set_header X-Forwarded-For $http_<header name>;`), and keep only the proxy in `limits.trustedProxies`.

### Caddy example

Caddy automatically obtains TLS certificates, sets `X-Forwarded-Proto` and `X-Forwarded-For`, passes WebSocket upgrades automatically, and strips untrusted client-supplied `X-Forwarded-*` headers by default (do not configure Caddy's `trusted_proxies` unless another proxy sits in front of Caddy).

For [deploy/compose.yaml](../deploy/compose.yaml) (proxy to container `dunder:8080`):

```caddyfile
dunder.example.com {
    reverse_proxy dunder:8080
}
```

If `lightningBox.domain` differs from `publicDomain` (for example `pay.example.com`), forward `/.well-known/lnurlp/*` on that domain to Dunder as well:

```caddyfile
pay.example.com {
    handle /.well-known/lnurlp/* {
        reverse_proxy dunder:8080
    }
}
```

For a host-local Dunder bound to `127.0.0.1:8080` (with `"trustedProxies": ["127.0.0.1"]` in `config.json`):

```caddyfile
dunder.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

### nginx example

For a host-local Dunder bound to `127.0.0.1:8080` (with `"trustedProxies": ["127.0.0.1"]` in `config.json`). Setting `X-Forwarded-Proto` to `$scheme` and `X-Forwarded-For` to `$remote_addr` replaces any headers sent by the client:

```nginx
server {
    listen 80;
    listen [::]:80;
    server_name dunder.example.com;
    return 301 https://$host$request_uri;
}

server {
    listen 443 ssl http2;
    listen [::]:443 ssl http2;
    server_name dunder.example.com;

    ssl_certificate     /etc/letsencrypt/live/dunder.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/dunder.example.com/privkey.pem;

    # Dunder rejects request bodies larger than 16 KiB with 413.
    client_max_body_size 32k;

    # Lightning Box wallet WebSocket connections (omit if lightningBox.enabled is false).
    location = /api/v1/box/connect {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Forwarded-For $remote_addr;

        # Dunder pings every 30 s and closes idle connections after 70 s.
        proxy_connect_timeout 10s;
        proxy_read_timeout 120s;
        proxy_send_timeout 15s;
    }

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Forwarded-For $remote_addr;

        # Dunder's overall HTTP request timeout is 45 s.
        proxy_connect_timeout 10s;
        proxy_read_timeout 60s;
        proxy_send_timeout 15s;
    }
}
```

If `lightningBox.domain` differs from `publicDomain` (for example `pay.example.com`), add a server block for that domain forwarding `/.well-known/lnurlp/` to Dunder (the LNURL-pay callback URL still points to `publicDomain`):

```nginx
server {
    listen 443 ssl http2;
    listen [::]:443 ssl http2;
    server_name pay.example.com;

    ssl_certificate     /etc/letsencrypt/live/pay.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/pay.example.com/privkey.pem;

    location ^~ /.well-known/lnurlp/ {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Forwarded-For $remote_addr;

        proxy_connect_timeout 10s;
        proxy_read_timeout 30s;
        proxy_send_timeout 15s;
    }
}
```

## 4. Running with Docker

Images are published to the GitHub Container Registry as `ghcr.io/smolcars/dunder` (`linux/amd64`). Every push to `master` that changes something the image is built from is published as `:<full commit hash>`, and `:edge` points at the newest of them; a release tag `vX.Y.Z` is published as `:vX.Y.Z`, and `:latest` points at the highest published release. A published `:<full commit hash>` or `:vX.Y.Z` is never rebuilt or replaced. If `docker pull` is refused, the package is not public (yet): sign in with `docker login ghcr.io`, or ask the maintainers. The image runs as fixed non-root user `65532:65532` on Debian 13 distroless with no shell, and includes the built admin dashboard at `/usr/share/dunder/dashboard` (owned by `root:root`, not writable by `65532`).

**Always pin a release version tag (`vX.Y.Z`), a commit tag, or a full image digest (`@sha256:...`).** Never run `edge` (unreleased `master` builds) or `latest` (a moving tag) in production: a moving tag can upgrade unexpectedly on recreate and makes rollbacks ambiguous. Until the first release is tagged, the commit tags are the only fixed ones.

### Passing lnd's files to the container

Never mount `lnd`'s entire data directory or `admin.macaroon` into Dunder. Copy only `tls.cert` (public) and the restricted macaroon into a dedicated config directory, readable by UID `65532`:

```sh
install -d -m 0700 ./dunder-config
cp /path/to/lnd/tls.cert ./dunder-config/tls.cert
cp config.example.json ./dunder-config/config.json
# Edit ./dunder-config/config.json (see section 2 and below)

# $bake_dir holds the macaroon baked in "Bake a restricted macaroon" (same shell).
sudo install -o 65532 -g 65532 -m 0400 "$bake_dir/dunder.macaroon" ./dunder-config/dunder.macaroon
rm -rf "$bake_dir"

sudo chown 65532:65532 ./dunder-config/config.json ./dunder-config/tls.cert
sudo chmod 0400 ./dunder-config/config.json
sudo chmod 0444 ./dunder-config/tls.cert
```

In `config.json`, paths are the ones inside the container, the same for both options below:

- `"databasePath": "/var/lib/dunder/dunder.db"`
- `"lnd.tlsCertPath": "/etc/dunder/tls.cert"` and `"lnd.macaroonPath": "/etc/dunder/dunder.macaroon"`
- `"dashboard": { "dir": "/usr/share/dunder/dashboard" }`

### Option A: Docker Compose behind Caddy

[deploy/compose.yaml](../deploy/compose.yaml) runs Dunder and Caddy together on a private bridge network (`172.30.0.0/24`) with Dunder publishing no host ports:

1. Copy [deploy/compose.yaml](../deploy/compose.yaml) to your deployment directory and replace the `dunder` image placeholder with a pinned release tag or digest.
2. Put your domain in `./Caddyfile` (see the Caddy example above).
3. In `./dunder-config/config.json`, set:
   - `"listenAddr": "0.0.0.0:8080"`
   - `"trustedProxies": ["172.30.0.2"]` under `limits` (Caddy's static IP in `deploy/compose.yaml`)
   - `"lnd.grpcAddress"`: `"host.docker.internal:10009"` if `lnd` runs on the host, or `"<lnd-service>:10009"` if you attach `dunder` to `lnd`'s Docker network. For `lnd` on the host, `host.docker.internal` is the address of Docker's default bridge (usually `172.17.0.1`): `lnd` must listen there (`rpclisten=172.17.0.1:10009` beside its loopback listener; its certificate needs no change, see [Configure lnd](#1-configure-lnd)). Keep that port closed to everything but the Docker networks.
4. If the host has a public IPv6 address, give the Compose network IPv6 as well, or put the proxy on the host instead: with an IPv4-only network Docker passes IPv6 clients to Caddy from the network's gateway address, and they all share one rate limit.
5. Start the stack:

```sh
docker compose up -d
```

### Option B: `docker run` behind an existing host reverse proxy

Use this when Caddy or nginx already runs on the host. Create the data volume once:

```sh
docker volume create dunder-data
```

**With the host's network (simplest when `lnd` runs on the same host).** The container shares the host's network, so Dunder reaches `lnd` at `127.0.0.1:10009` with `lnd`'s default certificate and listens on the host's loopback address. Nothing in `lnd.conf` changes. In `config.json` set `"listenAddr": "127.0.0.1:8080"`, `"lnd.grpcAddress": "127.0.0.1:10009"` and `"trustedProxies": ["127.0.0.1"]`. The file system, user and capability restrictions below still apply; the network is not isolated, so Dunder could connect to any service on the host's loopback address.

```sh
docker run -d \
  --name dunder \
  --restart unless-stopped \
  --read-only \
  --cap-drop ALL \
  --security-opt no-new-privileges:true \
  --tmpfs /tmp:noexec,nosuid,size=16m \
  --stop-timeout 15 \
  --ulimit nofile=16384:16384 \
  --network host \
  -v dunder-data:/var/lib/dunder \
  -v "$PWD/dunder-config/config.json:/etc/dunder/config.json:ro" \
  -v "$PWD/dunder-config/tls.cert:/etc/dunder/tls.cert:ro" \
  -v "$PWD/dunder-config/dunder.macaroon:/etc/dunder/dunder.macaroon:ro" \
  ghcr.io/smolcars/dunder:vX.Y.Z
```

**With Docker's bridge network.** Replace `--network host` with these two lines:

```sh
  -p 127.0.0.1:8080:8080 \
  --add-host host.docker.internal:host-gateway \
```

and in `config.json` set `"listenAddr": "0.0.0.0:8080"`, `"lnd.grpcAddress": "host.docker.internal:10009"` and `"trustedProxies": ["172.17.0.1"]`. Two things differ from what you might expect:

- **The trusted proxy is Docker's bridge address, not `127.0.0.1`.** Docker passes connections made to the host's `127.0.0.1:8080` into the container, where they arrive from the bridge's gateway address. That is `172.17.0.1` on a default installation; `docker network inspect bridge --format '{{(index .IPAM.Config 0).Gateway}}'` prints yours. With `["127.0.0.1"]` here, every `/admin/api/` request is refused with `403 HTTPS_REQUIRED` and all wallets share one rate limit.
- **`lnd` must be reachable from the bridge.** `lnd` listens on that same address (`rpclisten=172.17.0.1:10009` beside its loopback listener; its certificate needs no change, see [Configure lnd](#1-configure-lnd)). Keep that port closed to everything but the Docker networks.

Always publish the port as `127.0.0.1:8080:8080`. A bare `-p 8080:8080` opens Dunder's port on every interface of the host, and Docker's own firewall rules take effect before the host's. Use this form only with **Docker Engine 28 or later**: with earlier versions another machine on the same local network can reach a port published on `127.0.0.1`. On an older Docker use the host's network (above), where Dunder itself listens on the loopback address only.

What each mount does:

- `dunder-data:/var/lib/dunder` — persistent writable volume holding `dunder.db`, its SQLite WAL sidecars (`-wal`, `-shm`), and `dunder.db.lock`. The image pre-creates `/var/lib/dunder` as `65532:65532` mode `0700`, so Docker initializes a fresh named volume with those permissions.
- `/etc/dunder/config.json:ro` — Dunder's configuration file, read-only.
- `/etc/dunder/tls.cert:ro` — `lnd`'s TLS certificate, read-only.
- `/etc/dunder/dunder.macaroon:ro` — Dunder's restricted macaroon, read-only.

### Admins, logs, stopping, and upgrading (Docker)

**Managing admins** (safe while Dunder is running; Dunder must have started once to initialize the database):

```sh
# With docker run:
docker exec dunder /usr/local/bin/dunder --config /etc/dunder/config.json admin add <66-hex-pubkey> "<name>"
docker exec dunder /usr/local/bin/dunder --config /etc/dunder/config.json admin list
docker exec dunder /usr/local/bin/dunder --config /etc/dunder/config.json admin remove <66-hex-pubkey>

# With Docker Compose:
docker compose exec dunder /usr/local/bin/dunder --config /etc/dunder/config.json admin add <66-hex-pubkey> "<name>"
docker compose exec dunder /usr/local/bin/dunder --config /etc/dunder/config.json admin list
```

**Logs:** Dunder writes structured logs to stderr:

```sh
docker logs -f dunder
# or
docker compose logs -f dunder
```

**Stopping:** `docker stop dunder` (or `docker compose stop dunder`) sends `SIGTERM` directly to `/usr/local/bin/dunder` (PID 1). Dunder handles `SIGTERM`, drains active HTTP connections (up to 10 seconds), stops its background workers, closes the database cleanly, and exits with code `0`. During start-up (before the HTTP server is listening, for example while `lnd` does not answer) it stops at once.

**Upgrading:**

1. Back up the database (see [The database](#6-the-database)).
2. Pull the new pinned release tag or digest (`docker pull ghcr.io/smolcars/dunder:vX.Y.Z`).
3. Update the tag in `deploy/compose.yaml` (or your `docker run` command) and recreate the container (`docker compose up -d`, or `docker stop dunder && docker rm dunder` followed by `docker run ...` using the same `dunder-data` volume).
4. Check `docker logs dunder` to confirm clean startup.

## 5. Running without Docker

### Build from source

Install Rust matching [rust-toolchain.toml](../rust-toolchain.toml), `pkg-config`, and OpenSSL development headers (on Debian/Ubuntu: `apt-get install pkg-config libssl-dev`; `lnd_grpc_rust` bundles `protoc` and `rusqlite` bundles SQLite). To build the admin dashboard, also install Bun at the version in [dashboard/.bun-version](../dashboard/.bun-version).

```sh
# 1. Build the Rust binary
cargo build --release --locked --bin dunder

# 2. Build the admin dashboard (optional)
cd dashboard
test "$(bun --version)" = "$(cat .bun-version)"
bun install --frozen-lockfile --ignore-scripts
bun run build
cd ..
```

### System user, directories, and permissions

Create a dedicated system account with no login shell:

```sh
sudo useradd --system --no-create-home --shell /usr/sbin/nologin dunder
```

Install the binary, read-only dashboard assets, config, and macaroon:

```sh
# Binary (root-owned, executable by all)
sudo install -D -o root -g root -m 0755 target/release/dunder /usr/local/bin/dunder

# Dashboard static files (root-owned, NOT writable by `dunder`)
sudo rm -rf /usr/share/dunder/dashboard
sudo install -d -o root -g root -m 0755 /usr/share/dunder/dashboard
sudo cp -r dashboard/dist/. /usr/share/dunder/dashboard/
sudo chown -R root:root /usr/share/dunder/dashboard
sudo find /usr/share/dunder/dashboard -type d -exec chmod 0755 {} +
sudo find /usr/share/dunder/dashboard -type f -exec chmod 0644 {} +

# Config, TLS cert, and restricted macaroon (readable only by `dunder` and `root`, not writable by `dunder`)
sudo install -d -o root -g dunder -m 0750 /etc/dunder
sudo install -o root -g dunder -m 0640 config.example.json /etc/dunder/config.json
sudo install -o root -g dunder -m 0640 /path/to/lnd/tls.cert /etc/dunder/tls.cert
# $bake_dir holds the macaroon baked in "Bake a restricted macaroon" (same shell).
sudo install -o root -g dunder -m 0440 "$bake_dir/dunder.macaroon" /etc/dunder/dunder.macaroon
rm -rf "$bake_dir"

# Database directory (owned exclusively by `dunder`, mode 0700; also enforced by systemd StateDirectory)
sudo install -d -o dunder -g dunder -m 0700 /var/lib/dunder
```

Edit `/etc/dunder/config.json` (set `listenAddr` to `"127.0.0.1:8080"`, `databasePath` to `"/var/lib/dunder/dunder.db"`, `lnd.tlsCertPath` to `"/etc/dunder/tls.cert"`, `lnd.macaroonPath` to `"/etc/dunder/dunder.macaroon"`, `limits.trustedProxies` to `["127.0.0.1"]`, and optionally `"dashboard": { "dir": "/usr/share/dunder/dashboard" }`).

Keep `/usr/share/dunder/dashboard` writable only by `root` (never `dunder`): whoever can modify files in that directory controls the code executed in an admin's browser with the admin's session.

### Install and start the systemd unit

[deploy/dunder.service](../deploy/dunder.service) runs Dunder as `dunder:dunder` with `LimitNOFILE=16384`, `ProtectSystem=strict`, `StateDirectory=dunder` (`0700`), `UMask=0077`, `NoNewPrivileges=yes`, empty capabilities, `MemoryDenyWriteExecute=yes`, `PrivateTmp=yes`, `PrivateDevices=yes`, `RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX`, and `TimeoutStopSec=15s`.

```sh
sudo install -o root -g root -m 0644 deploy/dunder.service /etc/systemd/system/dunder.service
sudo systemctl daemon-reload
sudo systemctl enable --now dunder
sudo systemctl status dunder
```

### Admins, logs, stopping, and upgrading (systemd)

**Managing admins** (safe while Dunder is running; Dunder must have started once first):

```sh
sudo -u dunder /usr/local/bin/dunder --config /etc/dunder/config.json admin add <66-hex-pubkey> "<name>"
sudo -u dunder /usr/local/bin/dunder --config /etc/dunder/config.json admin list
sudo -u dunder /usr/local/bin/dunder --config /etc/dunder/config.json admin remove <66-hex-pubkey>
```

**Logs:**

```sh
sudo journalctl -u dunder -f
```

**Stopping:**

```sh
sudo systemctl stop dunder
```

**Upgrading:**

1. Back up `/var/lib/dunder/dunder.db` (see [The database](#6-the-database)).
2. Build the new binary and dashboard from the release tag (`cargo build --release --locked --bin dunder` and `bun run build`).
3. Install the new binary and dashboard files with the ownership and permissions above.
4. Restart Dunder (`sudo systemctl restart dunder`). Because Dunder loads dashboard static files into memory once at startup, a restart is required for dashboard updates as well.

## 6. The database

`/var/lib/dunder/dunder.db` is the single record of:

- every channel request and its state (`registered`, `settling`, `settled`, `opened`, `cancelled`, `review`, `refunded`), including who is owed a channel and hold-invoice preimages;
- every payment part's finality (`request_htlc`);
- every channel open attempt and its channel baselines (`channel_open_attempt`);
- admin accounts, SHA-256-hashed sessions, the append-only `admin_action` audit log, and the persisted runtime channel-opening pause switch (`runtime_setting`);
- Lightning Box users (`box_user`), runtime pause switches (`box_setting`), incoming custodial payments (`box_payment`), their HTLC part finality (`box_payment_htlc`), custodial withdrawals (`box_withdrawal`), and Lightning Box admin actions (`box_admin_action`).

Dunder creates and enforces mode `0600` on `dunder.db`, `dunder.db-wal`, `dunder.db-shm`, and `dunder.db.lock`. Only one Dunder process may use a database at a time (enforced by a file lock on `dunder.db.lock`).

### Backing up while Dunder runs

Dunder runs SQLite in WAL mode (`PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;`). **A plain file copy (`cp dunder.db ...`) while Dunder is running is not a valid backup**: it can capture a torn, corrupt file and miss committed transactions still in `dunder.db-wal`.

Use SQLite's Online Backup API instead (the `sqlite3` command-line tool: `apt-get install sqlite3` on Debian/Ubuntu), and keep backup files mode `0600` (they contain hold-invoice preimages). Back up regularly — especially when the Lightning Box custodial inbox is enabled, because the database also holds users' custodial balances and withdrawal history (see [Restoring a backup with the Lightning Box custodial inbox](#restoring-a-backup-with-the-lightning-box-custodial-inbox)):

```sh
# Create a private backup directory once (without Docker):
sudo install -d -o dunder -g dunder -m 0700 /var/backups/dunder

# Online backup while Dunder is running:
sudo -u dunder sh -c 'umask 077 && sqlite3 /var/lib/dunder/dunder.db ".backup /var/backups/dunder/dunder-$(date -u +%Y%m%dT%H%M%SZ).db"'
```

With Docker, the image has no shell and no `sqlite3`, so stop Dunder (SQLite then writes everything into `dunder.db` and closes it cleanly), copy the volume with a throw-away container, and start Dunder again:

```sh
sudo install -d -m 0700 /var/backups/dunder
container=dunder          # with Compose: container="$(docker compose ps -aq dunder)"
volume="$(docker inspect "$container" --format \
  '{{range .Mounts}}{{if eq .Destination "/var/lib/dunder"}}{{.Name}}{{end}}{{end}}')"
test -n "$volume" && docker stop "$container" && docker run --rm --network none \
  -v "$volume:/data:ro" -v /var/backups/dunder:/backup \
  busybox:1.37@sha256:a7dbc319b1438115a207e11930dc4bb3e643dcb3ec0bdd694bb36cd8fad289ec \
  sh -c 'test -f /data/dunder.db && umask 077 && cp -a /data "/backup/dunder-$(date -u +%Y%m%dT%H%M%SZ)"' \
  && echo "backup written" || echo "NO BACKUP WAS WRITTEN"
docker start "$container"
```

The volume's name is read from the container, not typed: with Compose it carries the project's prefix (for example `dunder_dunder-data`), and for a name that does not exist Docker would silently create an empty volume and copy that. The copy is made only if Dunder stopped and the volume holds `dunder.db`; check for `backup written`. Wallets cannot buy or receive while Dunder is stopped, and any connected Lightning Box wallets are disconnected; payments already held by `lnd` stay held and custodial payments/withdrawals resume when Dunder starts.

### What restoring an old backup means

A copy is current, and Dunder can simply be started on it, only if it was made after Dunder stopped for the last time **and** holds everything Dunder had written: a copy made in one of the two ways above (the `.backup` command, or the whole data directory, so that `dunder.db-wal` comes with it if there is one). After a clean stop there is no `dunder.db-wal` and `dunder.db` holds everything; after a stop that was not clean, writes Dunder had committed can still be only in `dunder.db-wal`, and a copy of `dunder.db` alone lacks them. "For the last time" means that no Dunder can start on the old database again: see the note on moving hosts at the end of this section. This section is about every other copy.

Restoring an older copy of `dunder.db` takes Dunder's record back to an earlier point while `lnd` and the chain have moved on. **Dunder has no procedure that brings a restored database back in line with `lnd`, and it can pay twice from one.** In particular:

- A request that was paid before the backup and got its channel after it is `settled` in the restored database, with no record of the channel. With channel opening on, Dunder opens a second channel for it. Its checks before an open (no pending channel to that wallet, no wallet channel it cannot explain) stop this in some cases, not in all: do not rely on them.
- A request that an admin refunded after the backup is `settled` or `review` again, with no record of the refund. With channel opening on, Dunder can open a channel for money that was already sent back.
- Requests made after the backup are missing. `lnd` may have settled their payments (the wallet paid, and Dunder no longer knows it owes a channel) or may still be holding them. A held payment of a missing request can never be settled: its preimage was only in the part of the database that is lost.
- The pause switch set in the dashboard after the backup is lost. It is stored in the database, so a restore can turn it **off**.

**So never turn channel opening on with a restored database. Retire it:**

1. **Freeze.** Before Dunder is started on the restored database, keep an untouched copy of it, made with `sqlite3 /path/to/restored/dunder.db ".backup /path/to/copy.db"` so that what is still in a `dunder.db-wal` beside it is in the copy too. Set `"openingEnabled": false` under `channel` in `config.json` (the config file, not the dashboard's switch) and leave it off for as long as this database is in use: with it off Dunder accepts no new requests, settles nothing and opens nothing. You may start Dunder on the restored file to read it in the dashboard; it then cancels the payments `lnd` is holding in full for the requests it knows (a payment of which only a part has arrived is left to step 2), and it rewrites the open attempts it finds unfinished (a `reserved` one becomes `cancelled`, a `sent` one `unknown`), which is why the untouched copy is kept.
2. **Cancel what was not paid.** Stop Dunder. Cancel every invoice of Dunder's that `lnd` still shows as open or held: `lncli listinvoices --pending_only` lists up to 100 of them, newest first, and `lncli cancelinvoice <payment hash>` cancels one; repeat until no invoice of Dunder's is left. Whatever `lnd` was holding for a cancelled invoice, parts of an unfinished payment included, goes back to the payer, and the invoice can no longer be paid. If `cancelinvoice` fails for one, look at it with `lncli lookupinvoice <payment hash>`: it may have been settled in the meantime, and is then a payment that was taken. This assumes that Dunder is the only software that creates invoices on this node. If it is not, cancel only the ones you can show to be Dunder's, and do not stop at the first listing: it can be full of other software's invoices, so go on to older ones with `--index_offset` set to the `first_index_offset` of the listing before, until a listing comes back empty.
3. **Start again.** Keep the restored database and the untouched copy as records, and start Dunder with a new, empty database, **still with `"openingEnabled": false`**. A new database has no admins (add them again with `admin add`) and its dashboard pause switch is off, so turning `openingEnabled` on is what starts Dunder taking requests again: do that as a decision of its own, when you are ready for it.

**Who is still owed a channel or a refund is not something this guide tells you how to decide.** No procedure that uses `lncli` alone is safe, and Dunder has no tool for it yet (an open item in [TODO.md](../TODO.md)). Until it has one, each wallet's case has to be settled on its own, slowly, by someone who knows `lnd`, and with these traps in mind:

- An invoice that `lnd` shows as `SETTLED`, with every part of the payment `SETTLED`, is not yet a final payment. Before it opens a channel, Dunder asks `lnd` for the final resolution of each part (`LookupHtlcResolution`); `lncli` has no command for that.
- `lnd`'s channel listings are separate calls, and a channel can be missing from all of them when they are read one after another: in the usual course it goes from `pendingchannels` to `listchannels`, back to `pendingchannels` when it starts to close, and into `closedchannels` only when `lnd` counts it as fully closed. A channel that is still being negotiated is in none of them, and `lnd` gives a negotiation up only after ten minutes without progress.
- The untouched copy knows nothing of what happened after the backup: a channel, an open attempt, a refund or a whole request can be missing from it. An open attempt it shows as `reserved`, `sent`, `unknown` or `opened` may have produced a channel, whatever Dunder records about that attempt once it has been started on the restored file.
- A refund is paid by an admin by hand, outside Dunder. Of the refunds made after the backup, the payments themselves are the only record left, and one can still be in flight (`lncli listpayments` leaves those out unless it is given `--include_incomplete`).
- For a payment `lnd` took for a request the copy does not have, `lnd` does not know which wallet paid.

A wallet that is owed can still be paid later. A payout made twice, or made for a payment that never became final, cannot be taken back. When in doubt, wait.

To read the untouched copy without starting Dunder on it (`sqlite3` as in [Backing up while Dunder runs](#backing-up-while-dunder-runs)):

```sh
sqlite3 -readonly copy.db "SELECT id, kind, state, pubkey, payment_hash FROM channel_request ORDER BY id;"
sqlite3 -readonly copy.db "SELECT request_id, id, state, channel_point FROM channel_open_attempt ORDER BY request_id;"
```

#### Restoring a backup with the Lightning Box custodial inbox

An older database backup is just as dangerous for custodial balances as for the LSP, because `dunder.db` goes back in time while `lnd` does not (see [Restoring a backup in docs/lightning-box.md](lightning-box.md#restoring-a-backup)):

- A balance withdrawn after the backup appears in the restored database again with no record of the withdrawal. Because the wallet creates a fresh invoice with a new payment hash, nothing in `lnd` would stop Dunder from paying it a second time.
- Custodial payments credited after the backup, and users registered after it, are missing from the restored database.
- The runtime pause switches live in `box_setting`, so restoring an older backup can turn a pause **off**.

**A restored database must never pay out again.** Before starting Dunder on one:

1. **Stop every Dunder that uses this `lnd`, then restart `lnd`:** that includes the Dunder that ran on the lost or older database; make sure it cannot start again (`sudo systemctl disable --now dunder`, or remove the container). Then restart `lnd`, and only after that read its payment list in step 4. A payout Dunder asked for in its last moments can be inside `lnd` without being in `lncli listpayments` yet; the restart ends such a call, and after it every payout `lnd` made or is still making is in the list. Reading the list earlier can miss one, and paying that wallet by hand then pays it twice.
2. **Keep an untouched copy first:** run `sqlite3 /path/to/restored/dunder.db ".backup /path/to/copy.db"` before starting Dunder. At start-up Dunder moves every `reserved` withdrawal to `failed` (`not_sent`), even though `lnd` may have paid one of them after the backup was taken; the untouched copy preserves what the backup actually recorded.
3. **Disable payouts and new custodial receipts in `config.json`:** set `"withdrawalsEnabled": false` and `"enabled": false` under `lightningBox.custodial` (alongside `"openingEnabled": false` under `channel` for the LSP) and leave them off for as long as that restored database is used. Dunder will then refuse new withdrawals, send no payouts, and issue no new custodial invoices, while still crediting payments whose invoices exist in the restored database.
4. **Audit the untouched copy against `lnd` with `dunder box audit`:** bake a read-only audit macaroon from [deploy/lnd-macaroon-permissions-audit.txt](../deploy/lnd-macaroon-permissions-audit.txt) into `$audit_dir` (see [Bake a restricted macaroon](#bake-a-restricted-macaroon)). The audit runs as the `dunder` user (UID `65532` in the container), which cannot enter your `$audit_dir` and which needs to create two files beside the copy (see below). So give it a directory of its own that holds the macaroon and the copy, and run the audit there:
   ```sh
   # Without Docker (systemd):
   sudo install -d -o dunder -g dunder -m 0700 /var/lib/dunder/audit
   sudo install -o dunder -g dunder -m 0400 "$audit_dir/audit.macaroon" /var/lib/dunder/audit/audit.macaroon
   sudo install -o dunder -g dunder -m 0600 /path/to/copy.db /var/lib/dunder/audit/copy.db
   sudo -u dunder /usr/local/bin/dunder --config /etc/dunder/config.json box audit \
     --database /var/lib/dunder/audit/copy.db \
     --macaroon /var/lib/dunder/audit/audit.macaroon

   # With Docker (the same network flags you use to reach lnd, e.g. --network host):
   sudo install -d -o 65532 -g 65532 -m 0700 ./dunder-audit
   sudo install -o 65532 -g 65532 -m 0400 "$audit_dir/audit.macaroon" ./dunder-audit/audit.macaroon
   sudo install -o 65532 -g 65532 -m 0600 /path/to/copy.db ./dunder-audit/copy.db
   docker run --rm --read-only --cap-drop ALL --security-opt no-new-privileges:true \
     --network host \
     -v "$PWD/dunder-config/config.json:/etc/dunder/config.json:ro" \
     -v "$PWD/dunder-config/tls.cert:/etc/dunder/tls.cert:ro" \
     -v "$PWD/dunder-audit:/audit" \
     ghcr.io/smolcars/dunder:vX.Y.Z \
     --config /etc/dunder/config.json box audit \
     --database /audit/copy.db \
     --macaroon /audit/audit.macaroon
   ```
   When the audit is finished, remove that directory (`sudo rm -r /var/lib/dunder/audit` or `sudo rm -r ./dunder-audit`) and `$audit_dir`: the macaroon can read every invoice and payment of the node.

   The command is **read-only** on both the database (it opens the file read-only, leaves `copy.db` byte-for-byte unchanged and runs no migrations) and `lnd`. One thing does appear on disk: Dunder's database uses SQLite's write-ahead log, a copy made with `.backup` or `cp` is marked the same way, and SQLite cannot read such a file without creating two files beside it, `copy.db-wal` and `copy.db-shm` (they hold no data of their own; delete them afterwards). So the directory that holds the copy must be writable by the user running the audit, as the directory made above is; in a read-only directory, or with the file alone mounted read-only into a container, the command fails with "attempt to write a readonly database". The command reads only a database at the schema version, and with the exact layout, of its own binary, and refuses any other. Use a Dunder version that has this command and that schema; if there is none, the comparison has to be made by hand from `lncli listinvoices` and `lncli listpayments`. It is also safe to run while Dunder is running on the same `lnd`, though numbers can move while it runs; after a restore, always run it after step 1 (every Dunder stopped and `lnd` restarted). If `lnd`'s lists cannot be read to the end, it fails (exit code `1`) rather than printing a partial report.
   - **What it reports:** it pages through every invoice in `lnd` (`ListInvoices`), matches custodial invoices by their exact memo `lightning-box <66-lower-hex-pubkey>` (always by public key, never by alias), checks `LookupHtlcResolution` on every settled HTLC part, and pages through every payment in `lnd` (`ListPayments` with incomplete payments included). It prints a per-wallet table (`received_final_msat`, `received_not_final_msat`, `received_needs_review_msat`, `paid_out_msat`, `in_flight_msat`, `owed_by_lnd_msat = received_final - paid_out`, `db_balance_msat`, and `difference_msat`) followed by every payment hash that disagrees with the database. Exit code `0` means nothing needs a person; exit code `2` means something does.
   - **When the totals are not final yet:** a custodial invoice that `lnd` still holds as open or accepted can be paid after the report was printed, also with every Dunder stopped, because `lnd` settles these invoices by itself. Each one is listed (the line says the invoice "can still be paid") and makes the exit code `2`. **Do not settle while one is listed.** No new one is made while Dunder is stopped or runs with `lightningBox.custodial.enabled` off (step 3), and `lnd` cancels each at its expiry (`lightningBox.custodial.invoiceExpirySecs` after it was made: ten minutes unless you changed it, a day at most), so wait that long and run the audit again.
   - **What it cannot judge (still requires a person):**
     - A payment in `lnd` that is not failed, that no withdrawal row knows and whose destination cannot be read from its routes is listed ("has no destination the audit can read") and counted for no wallet: a payment `lnd` has recorded but not yet tried to send, or one sent over a blinded path, whose last key names no node. If it is not final, run the audit again when it is; if it stays, find out from your own records whom it paid before paying that wallet anything.
     - A succeeded or in-flight `lnd` payment to a wallet's public key with no withdrawal row is reported, not judged: it may be a withdrawal made after the backup, or a payment you sent manually for another reason (such as an LSP refund). Confirm before paying.
     - Parts settled on-chain or lost (`received_needs_review_msat`) require the same manual judgement as a payment in `review` (check on-chain confirmation depth and claim fees). A payment that an admin already credited from `review` keeps being listed, with its state and credited amount: the report counts only parts that settled in the channel as received, so that wallet's difference is the admin's credit and the exit code stays `2`.
     - Non-final received parts (`received_not_final_msat`) and in-flight payments (`in_flight_msat`) must reach a final status in `lnd` before paying anything to that wallet.
     - This only works if `lnd`'s payment history was never deleted (`lncli deletepayments`); if it was, `lnd` cannot show what was paid out and nothing should be paid without another authoritative payout record.
     - The audit stops with an error, and prints no report, on a record it cannot place: two entries with the same payment hash in one of `lnd`'s lists or in the database, or a negative or overflowing amount. Read the named record in `lnd` before going on.
5. **Settle by hand, so that the next audit can see it, and start fresh:** use the audit report (and `copy.db` as a pre-backup cross-check) to pay each verified amount by hand, outside Dunder. Dunder has no action that records such a payment, so the only record of it is the one you make:
   - **Pay from this `lnd` node to an invoice of the user's own wallet** (`lncli payinvoice`), so that the payment ends at the wallet's public key. The audit counts every succeeded payment from this node to a wallet's key as paid out, so an audit run later, after another recovery for example, shows the amount as already paid (it lists the payment as one with no withdrawal row, which is what it is). Before paying, check with `lncli decodepayreq` that the invoice's `destination` is the wallet's public key from the report **and** that it lists no `blinded_paths`: an invoice with a blinded path shows the wallet's key as its destination all the same, but the payment ends at a blinded key, and the audit cannot count it for that wallet. Ask for an ordinary invoice instead (the same rule Dunder applies to a withdrawal).
   - **Keep a lasting record of every amount settled any other way** (on-chain, from another node, to an invoice with another destination or a blinded path): the payment hash or transaction id, the wallet's public key and the amount, stored with your backups. No later audit can see such a payment; without the record the same amount shows as owed again and is paid twice.

   Then run the audit once more and check, for every wallet you paid from this node, that `paid_out_msat` rose by exactly what you paid. `owed_by_lnd_msat` is then zero for a wallet whose whole amount was in `received_final_msat`. It is below zero by whatever you decided to pay for parts the report keeps under `received_needs_review_msat`, and it still shows whatever you settled another way: both are amounts on your own record. If a wallet's numbers are anything else, find out why before you pay anything more. Remove the audit directory and `$audit_dir`, and start again on a fresh database.

The better protection is not to need this: back up often, keep the database on storage that survives the loss of the machine, and when moving hosts move the live database instead of restoring an old copy: stop Dunder **and make sure it cannot start again on the old host** (`sudo systemctl disable --now dunder`, or remove the container), copy the whole data directory, then start it on the new host. A Dunder that comes back on the old host, after a reboot for example, runs on a database that is out of date from that moment and can pay twice.

## 7. Checking it works

### Startup logs

A healthy startup prints lines matching:

```text
INFO  dunder loaded admin dashboard from /usr/share/dunder/dashboard (3 files, ... bytes)
INFO  dunder opening database at /var/lib/dunder/dunder.db
INFO  dunder lightning box enabled (domain=dunder.example.com max_connections=10000 custodial_enabled=... withdrawals_enabled=... runtime_paused=false withdrawals_paused=false)
INFO  dunder connecting to lnd at ...
INFO  dunder connected to lnd pubkey=02... alias="..." version=0.21.8-beta ... synced_to_chain=true ...
INFO  dunder verified lnd store-final-htlc-resolutions=true
INFO  dunder verified lnd channel features (zero_conf=... taproot=... opening_enabled=true config_opening_enabled=true runtime_paused=false)
INFO  dunder HTTP server listening on ...
INFO  dunder starting node policy HTLC interceptor (rejecting public-to-public forwards)
```

(The `lightning box enabled (...)` line appears only when `lightningBox.enabled` is `true`.)

### External HTTP checks

From outside the host, query the public wallet endpoints through your reverse proxy:

```sh
curl -fsS https://dunder.example.com/api/v1/info
curl -fsS https://dunder.example.com/api/v1/service-status
```

Both should return `200 OK` with `"status":"OK"`. `info` has your node's `identityPubkey`, `alias` and `uri`; `service-status` has the `uri` and, for `receive` and `purchase`, whether each is `available` with its limits and fees. Also verify from an external machine that connecting directly to port `8080` on your host's public IP is refused or dropped.

### Signing in to the dashboard

1. Open `https://dunder.example.com/admin/` in a browser.
2. Scan the LNURL-auth QR code with your admin Lightning wallet. Because no admin exists yet, Dunder refuses the login; the wallet shows `Public key 02... is not an admin.`, and Dunder's log has the line `admin LNURL-auth rejected: pubkey 02... is not a configured admin` (written at `info` level, so `logLevel` must be `info` or lower to see it).
3. Add that 66-hex public key with `admin add <pubkey> "<name>"` (via `docker exec` / `docker compose exec` or `sudo -u dunder /usr/local/bin/dunder ...`).
4. Reload the login page and scan the new QR code to sign in. Confirm that the overview page loads node status and request counts (if the reverse proxy's `X-Forwarded-Proto: https` or `limits.trustedProxies` is misconfigured, `/admin/api/` calls will return `403 HTTPS_REQUIRED`).

## 8. Cutover from the original Dunder and Lightning Box

### Cutover from the original Dunder LSP

This Rust rewrite is **not** a drop-in replacement for [hsjoberg/dunder-lsp](https://github.com/hsjoberg/dunder-lsp):

- **New database schema:** Dunder uses a new SQLite schema and does **not** read or migrate the original TypeScript Dunder's database.
- **New wallet API:** all wallet endpoints moved under `/api/v1/`, and every `POST` must be a signed request in the new format (see [docs/api.md](api.md)); the old signature format was dropped.

Before switching traffic from an original Dunder instance to this version:

1. **Ship the Blixt Wallet update** supporting the `/api/v1/` wallet API.
2. **Drain the original instance:** disable new channel sales on the original instance and pay out (or otherwise settle) every channel owed in the original database so zero debt remains there.
3. **Deploy this Dunder** with a fresh database and restricted macaroon, verify startup logs and admin login, and then switch your reverse proxy and domain to it.

### Cutover from the original Lightning Box

Lightning Box inside Dunder is **not** a drop-in replacement for [hsjoberg/lightning-box](https://github.com/hsjoberg/lightning-box):

- **Nothing is migrated:** Dunder starts with an empty database and keeps none of the original `lightning-box` database tables. Of its HTTP endpoints only the Lightning Address one stays where payers expect it (`/.well-known/lnurlp/<alias>`, with a new callback path); the wallet-facing ones are gone.
- **New wallet protocol:** wallets communicate with Dunder via signed HTTP requests (`/api/v1/box/status`, `/api/v1/box/register`, `/api/v1/box/withdraw`) and a WebSocket (`/api/v1/box/connect`), not `lnd` custom messages (type 33459) or LNURL-withdraw links (see [docs/api.md](api.md) and [docs/lightning-box.md](lightning-box.md)). `SendCustomMessage` and `SubscribeCustomMessages` are not needed on the macaroon.
- **Users register again:** every wallet must re-register its alias on Dunder (and must have an open channel with Dunder's node to register). Lightning Addresses on the same domain (`alias@domain`) keep working once re-registered.

To switch from an original `lightning-box` instance to Dunder (if the original held custodial balances, read [An original that held custodial balances](#an-original-that-held-custodial-balances) before you start):

1. **Ship the Blixt Wallet update** speaking the new signed-request and WebSocket Lightning Box protocol.
2. **Deploy Dunder** with `lightningBox` configured (setting `lightningBox.domain` if addresses live on a separate domain, baking the custodial macaroon permissions if `lightningBox.custodial.enabled` is `true`, and raising `NOFILE` limits on Dunder and the reverse proxy) and confirm startup logs. If Dunder uses an `lnd` node that has made payments before, read [Turning the custodial inbox on at a node with a payment history](#turning-the-custodial-inbox-on-at-a-node-with-a-payment-history) before you turn `lightningBox.custodial.enabled` on.
3. **Move the Lightning Address route and close the original's pay callback in one change:** switch `/.well-known/lnurlp/` on your Lightning Address domain from the original `lightning-box` server to Dunder (with WebSocket pass-through enabled for `/api/v1/box/connect` on `publicDomain`), and in the same change make the reverse proxy refuse `/lightning-address/`, the original's pay callback. A payer who looked an address up just before the change still holds the callback's URL: left open, it hands out new invoices for as long as the original runs.

If the original always ran with `disableCustodial: true`, it holds nobody's money and can be stopped now. Otherwise leave it running and read on.

#### An original that held custodial balances

Winding those balances down is work on the original, not on Dunder. Dunder has no tool for it (`dunder box audit` reads only Dunder's own invoices and database), and this guide gives no procedure for it: **the original's database is not an exact record of what it received and paid out, so what each user is owed has to be worked out from `lnd`'s own invoices and payments.** These are the reasons, taken from the original's source at commit `8a64f85`. The list does not claim to be complete: read the source before relying on it.

- **On `lnd` v0.21 or later the original cannot pay a withdrawal.** It pays with `SendPaymentSync`, a call `lnd` removed in v0.21, and it has answered the wallet `OK` before it tries; no money moves and the balance stays in its database. Dunder needs v0.21, so on a node the two share, users can take their balances out by themselves only before `lnd` is upgraded. After that only you can pay them.
- **Its invoices stay payable after the callback is closed.** The pay callback calls `AddInvoice` without an expiry, so `lnd`'s default applies (a day; `lncli decodepayreq` shows it), and a request the original had already accepted can still make an invoice a moment after the proxy change. Keep the original running until none of its invoices is open: an invoice of the original is one whose `payment_request` is a `paymentRequest` in its `payment` table. Check the whole list of open invoices, not the newest 100 that `lncli listinvoices --pending_only` shows: run it with `--max_invoices 1000`, and again with `--index_offset` set to the `first_index_offset` of the previous answer, until an answer has no invoices. Check once more after the original has stopped, against its final table. On a node Dunder shares with it, an offline wallet's address cannot be paid for that long if Dunder's custodial inbox is still off.
- **A receipt can be missing from its database, and a row's amount is not what was received.** A row is written `settled = 1` by a listener on `lnd`'s invoice stream. The listener sees nothing while the original is down and is not started again if the stream ends. `amountSat` is the amount the payer asked for, written when the invoice was made and not changed when it is paid, and `lnd` accepts a payment above an invoice's amount. What was received on an invoice, also one whose row says `settled = 0`, is the `amt_paid_msat` that `lncli lookupinvoice` shows for it (`lncli decodepayreq` gives the payment hash).
- **Rows are filed under what the payer typed, and a withdrawal pays the rows of one name.** `userAlias` is the alias, or the user's public key when the address was paid by key, so what a user received is on the rows under either. A withdrawal adds up only the settled, unforwarded rows whose `userAlias` is the one stored with the withdrawal code that was used.
- **A payout can be missing from its database, and nothing in `lnd` says whose it was.** `/withdraw/<code>/callback` answers the wallet, then pays whatever invoice the wallet sent, provided its amount equals that sum of stored amounts, and writes `forwarded = 1` and `paymentRequestForward` only after `lnd` reported success. A stop, a crash or an error in between leaves a payment in `lnd` and the rows still unforwarded. So a payment in `lnd`'s list (`lncli listpayments --include_incomplete`, paged to the end with `--max_payments` and `--index_offset`, as above) whose `payment_request` is no row's `paymentRequestForward`, and which you did not make yourself, may be such a withdrawal. Its destination proves nothing, because any wallet could be used. Its amount is a clue and not proof, because two users can have had the same sum. **Until such a payment is known for certain to be one user's, pay none of the users it could belong to.**
- **A recorded payout marks rows it did not pay.** After a successful payout the original marks every settled, unforwarded row of that name as forwarded, also one that settled while the payout was on its way. `forwarded = 1` therefore does not prove a row was paid out. What a withdrawal paid is the amount of its payment in `lnd`.
- **A balance paid by hand while the original can still pay it can be paid twice,** with an old wallet or a saved withdraw link. Before you pay anything by hand: make the reverse proxy refuse `/withdraw/` too, stop the original and make sure it cannot start again, restart `lnd` (a call it had received but not yet recorded ends when it stops), and wait until every payment `lnd` lists is `SUCCEEDED` or `FAILED` (none `IN_FLIGHT` or `INITIATED`).

Only then work out, per user, what `lnd` received on that user's invoices less what `lnd` paid to that user's withdrawals, recorded or not, and settle that. `lnd`'s lists are the evidence only as far as they are complete: payments that were deleted from the node (`lncli deletepayments`) are missing from them, and for those you need another record. Dunder's database starts empty and has no record of any of it.

#### Turning the custodial inbox on at a node with a payment history

`dunder box audit` counts every succeeded payment from the node to a wallet's public key as paid out to that wallet, whoever made it, while it counts only Dunder's own custodial invoices as received. On a node the original `lightning-box` also used, a wallet that took 10,000 sat out of the original to an invoice of its own node, or was paid 10,000 sat by hand that way in the wind-down, and later receives 10,000 sat through Dunder would be shown as owed nothing. The same goes for any payment the node made to a wallet's key before the inbox existed.

So on such a node, leave `lightningBox.custodial.enabled` off until the original is wound down and everything owed from it is paid. Then page through `lncli listpayments --include_incomplete` to the end, save every payment hash, and keep the list with your backups; only then turn the inbox on. Because the inbox was off until that moment, no payout of Dunder's own is on the list (one that was on it could be added back after a restore, and be paid twice). In any later audit, a **succeeded** payment on that list which the report lists as a payment **to a wallet's key** that "matches no withdrawal row" has been subtracted from what that wallet is owed: add its amount back. A payment the report lists as having "no destination the audit can read" was counted for no wallet, and nothing is added back for it. A separate `lnd` node for Dunder avoids all of this.
