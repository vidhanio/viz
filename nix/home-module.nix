{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib)
    mkEnableOption
    mkIf
    mkOption
    types
    ;

  cfg = config.programs.viz;
  vizPackages = self.packages.${pkgs.stdenv.hostPlatform.system};

  tomlFormat = pkgs.formats.toml { };
  stylixColors = config.lib.stylix.colors or null;
  stylixPolarity = config.stylix.polarity or "either";
  applyStylix = cfg.stylix.enable && stylixColors != null;
  base16 = lib.genAttrs (map (suffix: "base0${suffix}") (lib.stringToCharacters "0123456789ABCDEF")) (
    key: "#${stylixColors.${key}}"
  );
  stylixTheme =
    lib.optionalAttrs (stylixPolarity != "light") { dark.colors = base16; }
    // lib.optionalAttrs (stylixPolarity != "dark") { light.colors = base16; }
    // (cfg.settings.client.theme or { });
  rawSettings = lib.recursiveUpdate cfg.settings (
    lib.optionalAttrs applyStylix { client.theme = stylixTheme; }
  );
  serverConfig =
    let
      server = rawSettings.server or { };
    in
    if lib.isAttrs server then server else { };
  socket = serverConfig.socket or null;
  stripNulls =
    value:
    if lib.isAttrs value then
      lib.mapAttrs (_: stripNulls) (lib.filterAttrs (_: child: child != null) value)
    else if lib.isList value then
      map stripNulls value
    else
      value;
  settings = stripNulls rawSettings;
  serverSettings = lib.removeAttrs settings [ "client" ];
  generatedSettings = tomlFormat.generate "viz-settings.toml" settings;
  generatedServerSettings = tomlFormat.generate "viz-server-settings.toml" serverSettings;
in
{
  options.programs.viz = {
    enable = mkEnableOption "viz, a persistent ACP workspace";

    package = mkOption {
      type = types.package;
      default = vizPackages.viz;
      defaultText = lib.literalExpression "viz.packages.\${system}.viz";
      description = "The `viz` package, which runs the server, terminal client, and CLI.";
    };

    settings = mkOption {
      type = types.serializableValueWith {
        typeName = "TOML";
        nullable = true;
      };
      default = { };
      example = lib.literalExpression ''
        {
          server = {
            environment = "workstation";
            default_harness = "claude";
          };
          server.harnesses.claude = {
            name = "Claude Code";
            command = "claude-agent-acp";
            env.ANTHROPIC_API_KEY.env = "ANTHROPIC_API_KEY";
          };
          client.theme.dark = "tokyo-night-dark";
        }
      '';
      description = ''
        Configuration written to {file}`$XDG_CONFIG_HOME/viz/config.toml`, shared by
        every viz command: the `[server]` and `[client]` tables, each read only by the
        part of viz that uses it. See `config.example.toml` for keys and defaults.
        Reference secrets by file or environment variable so the values stay out of
        the Nix store.
      '';
    };

    environmentFile = mkOption {
      type = types.nullOr types.path;
      default = null;
      example = "/run/secrets/viz-env";
      description = ''
        `KEY=value` file loaded into the viz server service: provider credentials for the server
        (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, ...) and variables referenced by
        `{ env = "NAME"; }` secrets.
      '';
    };

    server.enable = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Run `viz server` as the `viz-server.service` systemd user service with
        `StateDirectory=viz`. Changes to the generated settings trigger a restart.
      '';
    };

    stylix.enable = mkOption {
      type = types.bool;
      default = config.stylix.enable or false;
      defaultText = lib.literalExpression "config.stylix.enable or false";
      description = ''
        Theme the clients with the Stylix base16 palette for the configured appearance
        (`dark`, `light`, or both for `either`). An explicit `client.theme` scheme for
        that appearance takes precedence.
      '';
    };
  };

  config = mkIf cfg.enable {
    home.packages = [ cfg.package ];

    xdg.configFile."viz/config.toml" = mkIf (settings != { }) {
      source = generatedSettings;
    };

    systemd.user.sockets.viz-server = mkIf cfg.server.enable {
      Unit.Description = "viz server local Unix socket";
      Socket = {
        ListenStream =
          if socket != null then lib.replaceStrings [ "%" ] [ "%%" ] socket else "%t/viz/rpc.sock";
        SocketMode = "0600";
        DirectoryMode = "0700";
      };
      Install.WantedBy = [ "sockets.target" ];
    };

    systemd.user.services.viz-server = mkIf cfg.server.enable {
      Unit = {
        Description = "viz server";
        Requires = [ "viz-server.socket" ];
        After = [
          "network.target"
          "viz-server.socket"
        ];
        X-Restart-Triggers = [ generatedServerSettings ];
      };
      Service = {
        ExecStart = "${lib.getExe cfg.package} server";
        Restart = "on-failure";
        RestartSec = 5;
        Type = "notify";
        NotifyAccess = "main";
        KillMode = "mixed";
        UMask = "0077";
        StateDirectory = "viz";
        StateDirectoryMode = "0700";
      }
      // lib.optionalAttrs (cfg.environmentFile != null) { EnvironmentFile = cfg.environmentFile; };
      Install.WantedBy = [ "default.target" ];
    };
  };
}
