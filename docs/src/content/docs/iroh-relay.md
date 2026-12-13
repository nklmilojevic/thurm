---
title: Self-Hosted Iroh Relay
description: Run a private thurm-iroh-relay server with peer-ID allowlisting, TLS/ACME, NixOS, or Docker.
---

By default, `[iroh.listen]` uses the public n0 relay fleet for NAT holepunching and fallback transport (all terminal traffic remains end-to-end encrypted with QUIC TLS 1.3 and mutually authenticated by Ed25519 `EndpointId`).

If you want full infrastructure independence or private-only discovery, you can self-host `thurm-iroh-relay` on any VPS with a public IP.

## Security defaults

`thurm-iroh-relay` fails closed by default:

- It refuses to start as an open relay unless you configure `allow_peers`, `allow_peers_file`, `access_token_env`, or explicitly pass `--allow-all` (or `--dev`).
- `allow_peers_file` is live-reloaded automatically without restarting the server. It rejects symlinks (`O_NOFOLLOW`) and fails closed if the file becomes unreadable or malformed. Always update it atomically (`mv peers.tmp peers.txt`).
- Shared access tokens are read only from an environment variable (`access_token_env`), never from command-line arguments.

## Build and run

```bash
cargo build --release --locked -p thurm-iroh-relay
```

Create a peer allowlist file (`0600`) listing the 64-character hex `EndpointId` of every host (`thurm iroh id`) and client (`thurm iroh id --client`, or the iOS app's Iroh ID) permitted to use the relay:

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

Add Thurm as a flake input and enable `services.thurm-iroh-relay`:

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
    allowPeersFile = "/etc/thurm-iroh-relay/peers.txt";
  };
}
```

### Option 4: Docker

```bash
docker build -f deploy/iroh-relay/Dockerfile -t thurm-iroh-relay .
docker run -d \
  --name thurm-iroh-relay \
  -p 127.0.0.1:3340:3340 \
  -v /etc/thurm-iroh-relay/peers.txt:/etc/thurm-iroh-relay/peers.txt:ro \
  thurm-iroh-relay \
  --behind-tls-proxy \
  --http-bind 0.0.0.0:3340 \
  --relay-url https://relay.example.com \
  --allow-peers-file /etc/thurm-iroh-relay/peers.txt
```

## Verify the relay

Use `thurm iroh relay-check` from any machine to verify TLS, reachability, and the Iroh `/generate_204` challenge/response header (redirects are never followed):

```bash
thurm iroh relay-check https://relay.example.com
```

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

On desktop clients connecting to that host:

```bash
thurm remote add devbox --iroh <host-endpoint-id> --iroh-relay https://relay.example.com
```

With `--no-discovery`, neither the host nor your clients publish endpoint records to public Pkarr/DNS discovery — only your private relay and authorized peers know how to reach the daemon.
