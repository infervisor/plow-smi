self:
{ config, lib, pkgs, ... }:

# nix-darwin module: plows-exporter as a launchd daemon on macOS. The options
# match the NixOS module where macOS has the same feature; Linux-only ones
# (service user/group, firewall, systemd hardening) have no counterpart.

with lib;

let
  cfg = config.services.plow-smi-exporter;
  wireguard = cfg.all || cfg.wireguard || cfg.probeWireguardPeers;
  probing = cfg.probe != [ ] || cfg.probeWireguardPeers;
in
{
  options.services.plow-smi-exporter = {
    enable = mkEnableOption "Plow SMI Prometheus GPU/system metrics exporter";

    package = mkOption {
      type = types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.plows-exporter;
      defaultText = literalExpression "plow-smi.packages.<system>.plows-exporter";
      description = "The plows-exporter package to run.";
    };

    bind = mkOption {
      type = types.str;
      default = "127.0.0.1";
      description = "Address the exporter's HTTP server listens on.";
    };

    port = mkOption {
      type = types.port;
      default = 9835;
      description = "Port the exporter's HTTP server listens on.";
    };

    apple = mkOption {
      type = types.bool;
      default = pkgs.stdenv.hostPlatform.isAarch64;
      description = "Enable Apple Silicon GPU/CPU/Neural Engine metrics (arm64 Macs).";
    };

    amd = mkOption {
      type = types.bool;
      default = pkgs.stdenv.hostPlatform.isx86_64;
      description = "Enable AMD GPU metrics (Intel Macs, from the macOS driver).";
    };

    intel = mkOption {
      type = types.bool;
      default = pkgs.stdenv.hostPlatform.isx86_64;
      description = "Enable Intel GPU metrics (Intel Macs, from the macOS driver).";
    };

    system = mkOption {
      type = types.bool;
      default = true;
      description = "Enable system (CPU/RAM/disk/network) metrics collection.";
    };

    network = mkOption {
      type = types.bool;
      default = true;
      description = "Enable network interface counters (including utun* tunnels).";
    };

    wireguard = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Enable WireGuard interface and peer metrics. Adds wireguard-tools to the
        daemon's PATH. The daemon runs as root, which `wg show` needs on macOS.
      '';
    };

    probe = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "10.100.0.1" ];
      description = "IPv4 addresses to ping every probe interval for loss and round-trip time.";
    };

    probeWireguardPeers = mkOption {
      type = types.bool;
      default = false;
      description = "Ping every WireGuard peer at the first /32 in its allowed IPs. Implies `wireguard`.";
    };

    probeIntervalMs = mkOption {
      type = types.ints.between 200 60000;
      default = 1000;
      description = "Milliseconds between probe rounds.";
    };

    all = mkOption {
      type = types.bool;
      default = false;
      description = "Enable every available collector (overrides the individual flags).";
    };

    interval = mkOption {
      type = types.ints.positive;
      default = 5;
      description = "Metrics collection interval in seconds.";
    };

    logLevel = mkOption {
      type = types.enum [ "trace" "debug" "info" "warn" "error" ];
      default = "info";
      description = "Log level filter.";
    };

    logFile = mkOption {
      type = types.str;
      default = "/var/log/plow-smi-exporter.log";
      description = "File the daemon's output is appended to.";
    };

    user = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "_plowsmi";
      description = ''
        Run as this user instead of root. GPU and system telemetry need no
        privileges; WireGuard metrics do.
      '';
    };

    extraFlags = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = "Extra command-line flags passed to plows-exporter.";
    };
  };

  config = mkIf cfg.enable {
    launchd.daemons.plow-smi-exporter = {
      serviceConfig = {
        Label = "com.infervisor.plow-smi-exporter";
        ProgramArguments = [
          "${cfg.package}/bin/plows-exporter"
          "--bind" cfg.bind
          "--port" (toString cfg.port)
          "--interval" (toString cfg.interval)
          "--log-level" cfg.logLevel
        ]
        ++ optional cfg.all "--all"
        ++ optional (!cfg.all && cfg.apple) "--apple"
        ++ optional (!cfg.all && cfg.amd) "--amd"
        ++ optional (!cfg.all && cfg.intel) "--intel"
        ++ optional (!cfg.all && cfg.system) "--system"
        ++ optional (!cfg.all && cfg.network) "--network"
        ++ optional (!cfg.all && cfg.wireguard) "--wireguard"
        ++ concatMap (ip: [ "--probe" ip ]) cfg.probe
        ++ optional cfg.probeWireguardPeers "--probe-wireguard-peers"
        ++ optionals probing [ "--probe-interval-ms" (toString cfg.probeIntervalMs) ]
        ++ cfg.extraFlags;
        EnvironmentVariables.PATH = concatStringsSep ":" (
          optional wireguard "${pkgs.wireguard-tools}/bin"
          ++ [ "/usr/bin" "/bin" "/usr/sbin" "/sbin" ]
        );
        RunAtLoad = true;
        KeepAlive = true;
        ThrottleInterval = 5;
        ProcessType = "Background";
        StandardOutPath = cfg.logFile;
        StandardErrorPath = cfg.logFile;
      } // optionalAttrs (cfg.user != null) { UserName = cfg.user; };
    };
  };
}
