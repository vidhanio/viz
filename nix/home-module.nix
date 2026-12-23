{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.viz;
  format = pkgs.formats.toml { };
  generated = format.generate "viz-config.toml" cfg.settings;
  env = {
    VIZ_DIR = cfg.stateDirectory;
    VIZ_CONFIG = "${config.xdg.configHome}/viz/config.toml";
  };
in
{
  options.programs.viz = {
    enable = lib.mkEnableOption "viz, a persistent workspace for coding agents";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.viz;
      defaultText = lib.literalExpression "viz.packages.\${system}.viz";
      description = "The viz daemon and command line tools.";
    };
    stateDirectory = lib.mkOption {
      type = lib.types.str;
      default = "${config.xdg.stateHome}/viz/workspace";
      defaultText = lib.literalExpression "config.xdg.stateHome + \"/viz/workspace\"";
      description = "Absolute path for the database, socket, worktrees and bot homes.";
    };
    settings = lib.mkOption {
      inherit (format) type;
      default = { };
      example = lib.literalExpression ''
        {
          default_harness = "dsh";
          harnesses.dsh.command = [ "dsh" "--profile" "acp" ];
        }
      '';
      description = ''
        TOML settings for viz. Use file or environment references for secrets.
      '';
    };
    environmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "Optional file of environment variables for the user service.";
    };
    server.enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Start viz serve at login as a systemd user service.";
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];
    home.sessionVariables = env;
    home.activation.vizWorkspace = lib.hm.dag.entryAfter [ "writeBoundary" ] ''
      run ${pkgs.coreutils}/bin/mkdir -m 700 -p -- ${lib.escapeShellArg cfg.stateDirectory}
    '';
    xdg.configFile."viz/config.toml".source = generated;
    systemd.user.services.viz = lib.mkIf cfg.server.enable {
      Unit = {
        Description = "viz workspace";
        After = [ "network.target" ];
        X-Restart-Triggers = [ generated ];
      };
      Service = {
        ExecStart = "${lib.getExe cfg.package} serve";
        Environment = lib.mapAttrsToList (key: value: "${key}=${value}") env;
        Restart = "on-failure";
        RestartSec = 5;
        UMask = "0077";
        KillMode = "mixed";
      }
      // lib.optionalAttrs (cfg.environmentFile != null) { EnvironmentFile = cfg.environmentFile; };
      Install.WantedBy = [ "default.target" ];
    };
  };
}
