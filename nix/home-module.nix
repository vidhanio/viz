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
  quoteSystemdEnv = key: value: ''"${key}=${lib.escape [ "\\" "\"" ] value}"'';
  env = {
    VIZ_STATE = cfg.stateDirectory;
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
      description = "The viz server and command line tools.";
    };
    stateDirectory = lib.mkOption {
      type = lib.types.str;
      default = "${config.xdg.stateHome}/viz";
      defaultText = lib.literalExpression "config.xdg.stateHome + \"/viz\"";
      description = "Absolute path for the database, socket, worktrees and logs.";
    };
    settings = lib.mkOption {
      inherit (format) type;
      default = { };
      example = lib.literalExpression ''
        {
          machine_id = 1;
          default_harness = "claude";
          sessions = {
            idle_timeout = "15m";
            max_idle = 8;
            max_background = 4;
          };
          harnesses.claude = {
            program = "claude-agent-acp";
            args = [ "--stdio" ];
            acp_version = 2;
            models = [ "sonnet" "opus" ];
            efforts = [ "low" "medium" "high" ];
            default_model = "sonnet";
            default_effort = "medium";
          };
          presets.fast = {
            harness = "claude";
            model = "sonnet";
            effort = "low";
          };
        }
      '';
      description = ''
        TOML settings written to `config.toml` and validated by `viz server validate`.
        Supported top-level keys: `machine_id`, `harness`, `acp_version`, `default_harness`,
        `sessions`, `harnesses`, `presets`, `connectors`, and `machines`.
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
      description = "Start the viz server at login as a systemd user service.";
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];
    home.sessionVariables = env;
    home.activation.vizWorkspace = lib.hm.dag.entryAfter [ "writeBoundary" ] ''
      run ${pkgs.coreutils}/bin/mkdir -m 700 -p -- ${lib.escapeShellArg cfg.stateDirectory}
    '';
    xdg.configFile."viz/config.toml".source = generated;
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
        Type = "notify";
        NotifyAccess = "all";
        ExecStart = "${lib.getExe cfg.package} server run";
        Environment = lib.mapAttrsToList quoteSystemdEnv env;
        WatchdogSec = "60s";
        TimeoutStartSec = "90s";
        TimeoutStopSec = "30s";
        Restart = "on-failure";
        RestartSec = 5;
        RestartPreventExitStatus = [
          2
          78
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
