# Evaluate the nix-darwin module against a stub `launchd.daemons` option and
# check the daemon it produces. Runs on any platform; no nix-darwin input.
{ self, pkgs }:

let
  lib = pkgs.lib;
  stub = { lib, ... }: {
    options.launchd.daemons = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule {
        options.serviceConfig = lib.mkOption { type = lib.types.attrsOf lib.types.anything; };
      });
      default = { };
    };
  };
  eval = settings: (lib.evalModules {
    specialArgs = { inherit pkgs; };
    modules = [
      stub
      (import ./darwin-module.nix self)
      { services.plow-smi-exporter = { enable = true; package = pkgs.hello; } // settings; }
    ];
  }).config.launchd.daemons.plow-smi-exporter.serviceConfig;
  plain = eval { apple = true; amd = false; intel = false; };
  wg = eval { all = true; probe = [ "10.0.0.1" ]; user = "_plowsmi"; };
  has = list: x: builtins.elem x list;
  checks = [
    (plain.Label == "com.infervisor.plow-smi-exporter")
    (has plain.ProgramArguments "--apple")
    (has plain.ProgramArguments "--system")
    (!(has plain.ProgramArguments "--all"))
    (plain.KeepAlive && plain.RunAtLoad)
    (!(plain ? UserName))
    (has wg.ProgramArguments "--all")
    (has wg.ProgramArguments "--probe-interval-ms")
    (lib.hasInfix "wireguard-tools" wg.EnvironmentVariables.PATH)
    (wg.UserName == "_plowsmi")
  ];
in
assert lib.all (x: x) checks;
pkgs.writeText "plow-smi-darwin-module-check" (builtins.toJSON { inherit plain wg; })
