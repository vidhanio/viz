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
  # Only settings trigger a server restart; a theme change is picked up by clients.
  generated = format.generate "viz-config.toml" cfg.settings;
  settings = cfg.settings // lib.optionalAttrs (cfg.theme != null) { inherit (cfg) theme; };
  slots = map (digit: "base0${digit}") (lib.stringToCharacters "0123456789ABCDEF");
  stylix = options ? stylix && config.stylix.enable && config.stylix.autoEnable;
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
      description = "Absolute path for the database, socket, worktrees and bot homes.";
    };
    settings = lib.mkOption {
      inherit (format) type;
      default = { };
      example = lib.literalExpression ''
        {
          default_harness = "claude-deepseek";
          secrets.opencode = "/run/secrets/opencode";
          usage.opencode-go.token = "opencode";
          harnesses.claude-deepseek = {
            name = "Claude Code (DeepSeek)";
            command = [ "claude-agent-acp" ];
            icon = "deepseek";
            usage = [ "opencode-go" ];
            env.ANTHROPIC_API_KEY.secret = "opencode";
          };
        }
      '';
      description = ''
        TOML settings for viz. Give each secret a name and a file path.
        Declare each subscription under usage. Set enabled to false to pause checks.
        Choose an icon and list subscriptions in display order for each harness.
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
        A Base16 scheme for every viz client. It is written into config.toml as [theme], and changing it doesn't restart the server.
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
    xdg.configFile."viz/config.toml".source = format.generate "viz-config.toml" settings;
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
        ExecStart = "${lib.getExe cfg.package} server run";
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
