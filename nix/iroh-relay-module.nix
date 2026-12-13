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
  needsBindCap = cfg.tlsMode != "none" || cfg.behindTlsProxy == false;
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
      description = "Path to a live-reloaded file containing allowed 64-hex EndpointIds (one per line).";
    };

    accessTokenEnvironmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "EnvironmentFile defining THURM_IROH_RELAY_TOKEN for bearer-token access control (mode 0600, root-owned).";
    };

    allowAll = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Explicitly allow any EndpointId without authentication (not recommended on public hosts).";
    };

    clientRxBytesPerSec = lib.mkOption {
      type = lib.types.nullOr lib.types.ints.positive;
      default = null;
      description = "Optional per-client incoming byte rate limit.";
    };

    clientRxBurstBytes = lib.mkOption {
      type = lib.types.nullOr lib.types.ints.positive;
      default = null;
      description = "Optional per-client burst size in bytes (requires clientRxBytesPerSec).";
    };

    relayUrls = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Public relay URLs advertised for protocol v3 signature binding.";
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Open firewall ports for HTTP (80), HTTPS (443), and QUIC (7842 when enabled).";
    };

    extraSettings = lib.mkOption {
      type = format.type;
      default = { };
      description = "Extra TOML settings merged into thurm-iroh-relay.toml.";
    };
  };

  config = lib.mkIf cfg.enable {
    networking.firewall = lib.mkIf cfg.openFirewall {
      allowedTCPPorts = lib.optionals (!cfg.behindTlsProxy) [
        80
        443
      ];
      allowedUDPPorts = lib.optionals cfg.quicAddrDiscovery [ 7842 ];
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
