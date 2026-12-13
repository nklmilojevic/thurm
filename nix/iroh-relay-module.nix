self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.thurm-iroh-relay;
  format = pkgs.formats.toml { };
  rawSettings = lib.filterAttrs (_: v: v != null) (
    {
      http_bind = cfg.httpBind;
      https_bind = cfg.httpsBind;
      quic_bind = cfg.quicBind;
      quic_addr_discovery = cfg.quicAddrDiscovery;
      behind_tls_proxy = cfg.behindTlsProxy;
      tls_mode = cfg.tlsMode;
      cert = cfg.certFile;
      key = cfg.keyFile;
      hostnames = cfg.hostnames;
      acme_contact = cfg.acmeContact;
      acme_cache_dir = if cfg.tlsMode == "acme" then "/var/lib/thurm-iroh-relay/acme" else null;
      acme_staging = cfg.acmeStaging;
      allow_peers = cfg.allowPeers;
      allow_peers_file = cfg.allowPeersFile;
      access_token_env = if cfg.accessTokenEnvironmentFile != null then "THURM_IROH_RELAY_TOKEN" else null;
      allow_all = cfg.allowAll;
      client_rx_bytes_per_sec = cfg.clientRxBytesPerSec;
      client_rx_burst_bytes = cfg.clientRxBurstBytes;
      relay_urls = cfg.relayUrls;
    }
    // cfg.extraSettings
  );
  configFile = format.generate "thurm-iroh-relay.toml" rawSettings;

  # Parse `<ipv4>:<port>` or `[<ipv6>]:<port>` into `{ host, port }`.
  parseBind =
    addr:
    let
      v6 = builtins.match "\\[([0-9A-Za-z:.%_-]+)]:([0-9]+)" addr;
      v4 = builtins.match "([^:]+):([0-9]+)" addr;
    in
    if v6 != null then
      {
        host = builtins.elemAt v6 0;
        port = lib.toInt (builtins.elemAt v6 1);
      }
    else if v4 != null then
      {
        host = builtins.elemAt v4 0;
        port = lib.toInt (builtins.elemAt v4 1);
      }
    else
      null;

  # Normalize an IPv6 address (with optional `%zone` and optional embedded dotted-IPv4 tail) to
  # 8 integer hextets, or `null` if not a valid IPv6 literal.
  parseIpv6Hextets =
    raw:
    let
      noZone = builtins.head (lib.splitString "%" (lib.toLower raw));
      # Split on "::" at most once.
      halves = lib.splitString "::" noZone;
      parsePart =
        part:
        if part == "" then
          [ ]
        else
          let
            tokens = lib.splitString ":" part;
            lastTok = lib.last tokens;
            hasV4 = lib.hasInfix "." lastTok;
            initToks = if hasV4 then lib.init tokens else tokens;
            v4Match =
              if hasV4 then
                builtins.match "^([0-9]+)\\.([0-9]+)\\.([0-9]+)\\.([0-9]+)$" lastTok
              else
                null;
            v4Octets = if v4Match != null then map lib.toInt v4Match else null;
            v4Valid =
              v4Octets != null && builtins.all (o: o >= 0 && o <= 255) v4Octets;
            v4Hextets =
              if v4Valid then
                [
                  ((builtins.elemAt v4Octets 0) * 256 + (builtins.elemAt v4Octets 1))
                  ((builtins.elemAt v4Octets 2) * 256 + (builtins.elemAt v4Octets 3))
                ]
              else
                null;
            hexGroups = map (
              g:
              if builtins.match "^[0-9a-f]{1,4}$" g != null then
                lib.fromHexString g
              else
                null
            ) initToks;
          in
          if builtins.any (x: x == null) hexGroups || (hasV4 && v4Hextets == null) then
            null
          else
            hexGroups ++ (if hasV4 then v4Hextets else [ ]);
    in
    if builtins.length halves == 1 then
      let
        gs = parsePart (builtins.elemAt halves 0);
      in
      if gs != null && builtins.length gs == 8 then gs else null
    else if builtins.length halves == 2 then
      let
        left = parsePart (builtins.elemAt halves 0);
        right = parsePart (builtins.elemAt halves 1);
      in
      if left != null && right != null && (builtins.length left + builtins.length right) <= 7 then
        left ++ (lib.genList (_: 0) (8 - builtins.length left - builtins.length right)) ++ right
      else
        null
    else
      null;

  isIpv6Loopback =
    host:
    let
      gs = parseIpv6Hextets host;
    in
    if gs == null then
      false
    else
      # ::1 in any spelling (`0:0:0:0:0:0:0:1`, `0000::0001`, `::1%lo`, etc.)
      gs == [ 0 0 0 0 0 0 0 1 ]
      # IPv4-mapped loopback (`::ffff:127.0.0.0/104`, dotted or hex form)
      || (
        lib.take 6 gs == [ 0 0 0 0 0 65535 ]
        && (builtins.elemAt gs 6) >= 32512
        && (builtins.elemAt gs 6) <= 32767
      );

  isLoopbackHost =
    host:
    let
      lower = lib.toLower host;
    in
    lower == "localhost"
    || lib.hasSuffix ".localhost" lower
    || lib.hasPrefix "127." lower
    || isIpv6Loopback lower;

  effectiveBehindProxy = rawSettings.behind_tls_proxy or false;
  effectiveTlsMode = if effectiveBehindProxy then "none" else (rawSettings.tls_mode or "acme");
  effectiveQuicEnabled = rawSettings.quic_addr_discovery or false;

  effectiveHttpBind =
    if rawSettings ? http_bind then
      parseBind rawSettings.http_bind
    else
      {
        host = if effectiveBehindProxy then "127.0.0.1" else "0.0.0.0";
        port = if effectiveBehindProxy then 3340 else 80;
      };

  effectiveHttpsBind =
    if effectiveTlsMode == "none" then
      null
    else if rawSettings ? https_bind then
      parseBind rawSettings.https_bind
    else
      {
        host = if effectiveHttpBind != null then effectiveHttpBind.host else "0.0.0.0";
        port = 443;
      };

  effectiveQuicBind =
    if !effectiveQuicEnabled || effectiveTlsMode == "none" then
      null
    else if rawSettings ? quic_bind then
      parseBind rawSettings.quic_bind
    else
      {
        host =
          if effectiveHttpsBind != null then
            effectiveHttpsBind.host
          else if effectiveHttpBind != null then
            effectiveHttpBind.host
          else
            "0.0.0.0";
        port = 7842;
      };

  activeBinds = lib.filter (b: b != null) [
    effectiveHttpBind
    effectiveHttpsBind
    effectiveQuicBind
  ];
  rawUnprivPortStart =
    config.boot.kernel.sysctl."net.ipv4.ip_unprivileged_port_start" or null;
  unprivilegedPortStart =
    if rawUnprivPortStart == null then
      1024
    else if builtins.isInt rawUnprivPortStart then
      rawUnprivPortStart
    else
      lib.toInt (toString rawUnprivPortStart);
  needsBindCap = builtins.any (b: b.port >= 1 && b.port < unprivilegedPortStart) activeBinds;

  firewallTcpPorts = lib.unique (
    lib.filter (p: p > 0) (
      (lib.optional (effectiveHttpBind != null && !isLoopbackHost effectiveHttpBind.host) effectiveHttpBind.port)
      ++ (lib.optional (effectiveHttpsBind != null && !isLoopbackHost effectiveHttpsBind.host) effectiveHttpsBind.port)
    )
  );
  firewallUdpPorts = lib.unique (
    lib.filter (p: p > 0) (
      lib.optional (effectiveQuicBind != null && !isLoopbackHost effectiveQuicBind.host) effectiveQuicBind.port
    )
  );
in
{
  options.services.thurm-iroh-relay = {
    enable = lib.mkEnableOption "self-hosted Thurm Iroh relay server";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.thurm-iroh-relay;
      description = "The thurm-iroh-relay package to run.";
    };

    httpBind = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "0.0.0.0:80";
      description = "HTTP bind address (captive-portal probe when TLS is enabled, or full relay behind a reverse proxy).";
    };

    httpsBind = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "0.0.0.0:443";
      description = "HTTPS bind address when TLS is terminated by thurm-iroh-relay.";
    };

    quicBind = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "0.0.0.0:7842";
      description = "UDP bind address for QUIC address discovery.";
    };

    quicAddrDiscovery = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Enable QUIC address discovery (requires TLS).";
    };

    behindTlsProxy = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Serve plain HTTP on loopback behind an external TLS-terminating reverse proxy (e.g. Caddy or Nginx).";
    };

    tlsMode = lib.mkOption {
      type = lib.types.enum [
        "acme"
        "manual"
        "reloading"
        "none"
      ];
      default = "acme";
      description = "TLS certificate management mode.";
    };

    certFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Path to PEM certificate chain for manual or reloading TLS modes.";
    };

    keyFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Path to PEM private key for manual or reloading TLS modes.";
    };

    hostnames = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "relay.example.com" ];
      description = "Public hostnames for ACME certificates and protocol v3 relay URL verification.";
    };

    acmeContact = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "mailto:ops@example.com";
      description = "ACME contact email address.";
    };

    acmeStaging = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Use Let's Encrypt staging directory instead of production.";
    };

    allowPeers = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Static list of allowlisted 64-hex Iroh EndpointIds.";
    };

    allowPeersFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Path to a live-reloaded regular file (not a symlink) containing allowed 64-hex EndpointIds (one per line). Must be readable by the service's DynamicUser.";
    };

    accessTokenEnvironmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.externalPath;
      default = null;
      example = "/run/secrets/thurm-iroh-relay.env";
      description = "Quoted absolute runtime path (never a Nix path literal or store path) to a root-owned mode 0600 EnvironmentFile defining THURM_IROH_RELAY_TOKEN. Note: stock Thurm hosts and clients use peer-ID allowlisting and do not send relay bearer tokens.";
    };

    allowAll = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Explicitly allow any EndpointId without authentication (not recommended on public hosts).";
    };

    clientRxBytesPerSec = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 10 4294967295);
      default = null;
      description = "Optional per-client incoming byte rate limit (10..=4294967295 bytes/sec).";
    };

    clientRxBurstBytes = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 1 4294967295);
      default = null;
      description = "Optional per-client burst size in bytes (1..=4294967295; requires clientRxBytesPerSec).";
    };

    relayUrls = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Public relay URLs advertised for protocol v3 signature binding.";
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Open firewall ports for the configured non-loopback HTTP, HTTPS, and QUIC (when enabled) listener ports.";
    };

    extraSettings = lib.mkOption {
      type = format.type;
      default = { };
      description = "Extra TOML settings merged into thurm-iroh-relay.toml.";
    };
  };

  config = lib.mkIf cfg.enable {
    networking.firewall = lib.mkIf cfg.openFirewall {
      allowedTCPPorts = firewallTcpPorts;
      allowedUDPPorts = firewallUdpPorts;
    };

    systemd.services.thurm-iroh-relay = {
      description = "Thurm Self-Hosted Iroh Relay";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];

      serviceConfig = {
        ExecStart = "${cfg.package}/bin/thurm-iroh-relay --config ${configFile}";
        Restart = "on-failure";
        RestartSec = "5s";
        DynamicUser = true;
        StateDirectory = "thurm-iroh-relay";
        StateDirectoryMode = "0700";
        EnvironmentFile = lib.mkIf (
          cfg.accessTokenEnvironmentFile != null
        ) cfg.accessTokenEnvironmentFile;
        AmbientCapabilities = lib.optionals needsBindCap [ "CAP_NET_BIND_SERVICE" ];
        CapabilityBoundingSet = lib.optionals needsBindCap [ "CAP_NET_BIND_SERVICE" ];
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateDevices = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictNamespaces = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        SystemCallFilter = [
          "@system-service"
          "~@privileged"
        ];
      };
    };
  };
}
