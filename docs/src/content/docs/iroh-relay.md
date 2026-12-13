---
title: Self-Hosted Iroh Relay
description: Run a private thurm-iroh-relay server with peer-ID allowlisting, TLS/ACME, NixOS, or Docker.
---

By default, `[iroh.listen]` uses the public n0 relay fleet for NAT holepunching and fallback transport (all terminal traffic remains end-to-end encrypted with QUIC TLS 1.3 and mutually authenticated by Ed25519 `EndpointId`). For daemon, desktop, iOS, and browser setup, see [Iroh](/remote/#iroh) and [Connect over Iroh](/remote/#connect-over-iroh).

If you want to route daemon relay traffic through your own infrastructure, you can self-host `thurm-iroh-relay` on any VPS with a public IP.

## Security defaults

`thurm-iroh-relay` fails closed by default:

- It refuses to start as an open relay unless you configure `allow_peers`, `allow_peers_file`, `access_token_env`, or explicitly pass `--allow-all` (or `--dev` on loopback).
- `allow_peers_file` is reloaded on a background timer (every 2 seconds) and on new connections. It rejects symlinks (`O_NOFOLLOW`) and FIFOs (`O_NONBLOCK`), re-opens the file on each check so permission revocations fail closed immediately, and actively disconnects file-only peers removed from the allowlist. Always update the file atomically inside its parent directory (`mv peers.tmp peers.txt`).
- Shared access tokens are read only from an environment variable (`access_token_env`), never from command-line arguments.
- Use peer-ID allowlisting for stock Thurm hosts and clients. Enable `access_token_env` only if every endpoint using the relay is configured to send the bearer token.

## Build and run

```bash
cargo build --release --locked -p thurm-iroh-relay
```

Create a peer allowlist file (readable by the relay service user, writable only by administrators) listing the 64-character hex `EndpointId` of every host (`thurm iroh id`) and client (`thurm iroh id --client`, or the iOS app's Iroh ID) permitted to use the relay:

```text
# /etc/thurm-iroh-relay/peers.txt
ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6  # dev-server
9c3b2f41a8e47c02b19d6f8a5e1c3b70f4a2d8e6c1b9a7f3e5d2c4b6a8f0e1d2  # laptop
```

### Option 1: Built-in Let's Encrypt ACME

```toml
# /etc/thurm-iroh-relay/relay.toml
http_bind = "0.0.0.0:80"
https_bind = "0.0.0.0:443"
quic_addr_discovery = true
tls_mode = "acme"
hostnames = ["relay.example.com"]
acme_contact = "mailto:ops@example.com"
acme_cache_dir = "/var/lib/thurm-iroh-relay/acme"
allow_peers_file = "/etc/thurm-iroh-relay/peers.txt"
```

```bash
thurm-iroh-relay --config /etc/thurm-iroh-relay/relay.toml
```

### Option 2: Behind Caddy or Nginx (`--behind-tls-proxy`)

Bind `thurm-iroh-relay` to loopback HTTP (`127.0.0.1:3340`) and terminate TLS at your reverse proxy:

```bash
thurm-iroh-relay \
  --behind-tls-proxy \
  --http-bind 127.0.0.1:3340 \
  --relay-url https://relay.example.com \
  --allow-peers-file /etc/thurm-iroh-relay/peers.txt
```

Example Caddyfile:

```text
relay.example.com {
    reverse_proxy 127.0.0.1:3340
}
```

### Option 3: NixOS module

Add Thurm as a flake input and enable `services.thurm-iroh-relay`. The systemd unit runs with `DynamicUser = true`, so the simplest declarative configuration uses `allowPeers` directly (if you use `allowPeersFile` for live reload instead, ensure the regular file and its parent directory are readable/traversable by the service's group and never a symlink):

```nix
{
  imports = [ inputs.thurm.nixosModules.iroh-relay ];

  services.thurm-iroh-relay = {
    enable = true;
    tlsMode = "acme";
    hostnames = [ "relay.example.com" ];
    acmeContact = "mailto:ops@example.com";
    quicAddrDiscovery = true;
    openFirewall = true;
    allowPeers = [
      "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6"
      "9c3b2f41a8e47c02b19d6f8a5e1c3b70f4a2d8e6c1b9a7f3e5d2c4b6a8f0e1d2"
    ];
  };
}
```

### Option 4: Docker

The container image runs as unprivileged UID `10001`. Bind-mount a dedicated host directory (not a single file) read-only so atomic renames (`mv peers.tmp peers.txt`) inside that directory are immediately visible to the container, and make the directory and file readable by UID `10001` (for example via group ownership or an ACL) while keeping write access with the administrator:

```bash
docker build -f deploy/iroh-relay/Dockerfile -t thurm-iroh-relay .
docker run -d \
  --name thurm-iroh-relay \
  -p 127.0.0.1:3340:3340 \
  -v /etc/thurm-iroh-relay:/etc/thurm-iroh-relay:ro \
  thurm-iroh-relay \
  --behind-tls-proxy \
  --http-bind 0.0.0.0:3340 \
  --relay-url https://relay.example.com \
  --allow-peers-file /etc/thurm-iroh-relay/peers.txt
```

## Verify the relay

Use `thurm iroh relay-check` from any machine to verify TLS and relay reachability (redirects are never followed; note that `relay-check` checks liveness and does not verify peer admission):

```bash
thurm iroh relay-check https://relay.example.com
```

- Behind a TLS reverse proxy (Caddy/Nginx), `relay-check` verifies `GET /generate_204` (`204 No Content` with matching `X-Iroh-Response` challenge echo).
- Against `thurm-iroh-relay`'s built-in HTTPS listener (ACME / manual / reloading TLS), `/generate_204` is served on the separate plain-HTTP captive-portal listener, so `relay-check` falls back to probing a `GET /relay` WebSocket upgrade over HTTPS (`101 Switching Protocols` with a negotiated `iroh-relay-v*` subprotocol). You can also check the plain-HTTP captive-portal listener directly on the relay host with `thurm iroh relay-check --allow-insecure-http http://127.0.0.1:80`.

For local `--dev` testing on loopback HTTP:

```bash
thurm-iroh-relay --dev
thurm iroh relay-check --allow-insecure-http http://127.0.0.1:3340
```

## Point Thurm hosts and clients at your relay

On each host running `thurmd`:

```bash
thurm iroh enable --relay https://relay.example.com --no-discovery
```

For each desktop client, get its ID with `thurm iroh id --client` and authorize it on the host with `thurm iroh authorize NAME CLIENT_ENDPOINT_ID`. This daemon authorization is separate from the relay allowlist. Then add the host on the desktop client:

```bash
thurm remote add devbox --iroh <host-endpoint-id> --iroh-relay https://relay.example.com
```

`--no-discovery` disables public Pkarr/DNS discovery for the daemon only. Desktop clients still use public discovery and the default n0 relay fleet; `--iroh-relay` supplies the custom relay address for this remote, not a private-only client configuration.
