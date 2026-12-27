{ self }:
{
  config,
  options,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.viz;
  format = pkgs.formats.toml { };
  generated = format.generate "viz-config.toml" cfg.settings;
  slots = map (digit: "base0${digit}") (lib.stringToCharacters "0123456789ABCDEF");
  stylix = options ? stylix && config.stylix.enable && config.stylix.autoEnable;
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
          harnesses.dsh = {
            name = "DeepSeek Harness";
            command = [ "dsh" "--profile" "acp" ];
            idle_timeout = "1h";
          };
        }
      '';
      description = ''
        TOML settings for viz. Use file or environment references for secrets.
      '';
    };
    theme = lib.mkOption {
      type = lib.types.nullOr (
        lib.types.submodule {
          options = lib.genAttrs slots (
            slot:
            lib.mkOption {
              type = lib.types.strMatching "#?[0-9a-fA-F]{6}";
              description = "The ${slot} colour.";
            }
          );
        }
      );
      default = if stylix then lib.getAttrs slots config.lib.stylix.colors.withHashtag else null;
      defaultText = lib.literalMD "the Stylix scheme when Stylix is on, otherwise viz's own colours";
      description = ''
        A Base16 scheme for every viz client. It has its own file, so changing it doesn't restart the daemon.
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
    xdg.configFile."viz/theme.toml" = lib.mkIf (cfg.theme != null) {
      source = format.generate "viz-theme.toml" cfg.theme;
    };
    systemd.user.sockets.viz = lib.mkIf cfg.server.enable {
      Unit.Description = "viz workspace socket";
      Socket = {
        ListenStream = "${cfg.stateDirectory}/viz.sock";
        SocketMode = "0600";
        DirectoryMode = "0700";
      };
      Install.WantedBy = [ "sockets.target" ];
    };
    systemd.user.services.viz = lib.mkIf cfg.server.enable {
      Unit = {
        Description = "viz workspace";
        Documentation = [ "https://github.com/vidhanio/viz" ];
        After = [
          "viz.socket"
          "network.target"
        ];
        Requires = [ "viz.socket" ];
        StartLimitIntervalSec = 0;
        X-Restart-Triggers = [ generated ];
        X-SwitchMethod = "restart";
      };
      Service = {
        Type = "notify-reload";
        NotifyAccess = "main";
        ExecStart = "${lib.getExe cfg.package} serve";
        Environment = lib.mapAttrsToList (key: value: "${key}=${value}") env;
        WatchdogSec = "60s";
        TimeoutStartSec = "90s";
        TimeoutStopSec = "30s";
        Restart = "on-failure";
        RestartSec = 5;
        RestartPreventExitStatus = [
          2
          6
        ];
        SyslogIdentifier = "viz";
        UMask = "0077";
        KillMode = "mixed";
      }
      // lib.optionalAttrs (cfg.environmentFile != null) { EnvironmentFile = cfg.environmentFile; };
      Install = {
        WantedBy = [ "default.target" ];
        Also = [ "viz.socket" ];
      };
    };
  };
}
