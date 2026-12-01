{ self }:
{ config, lib, pkgs, ... }:

let
  cfg = config.services.gitsitter;
  tomlFormat = pkgs.formats.toml { };
  bashHook = builtins.readFile ../src/embed/bash_hook.sh;
  zshHook = builtins.readFile ../src/embed/zsh_hook.zsh;
  fishHook = builtins.readFile ../src/embed/fish_hook.fish;
  renderedSettings = cfg.settings;
  # Auto-push runs the repo's pre-push hooks, which routinely call coreutils,
  # grep and sed (#29).
  daemonPathPackages = [ pkgs.git pkgs.openssh pkgs.coreutils pkgs.gnugrep pkgs.gnused ]
    ++ lib.optional cfg.githubIntegration.enable pkgs.gh
    ++ cfg.extraPackages;
  daemonPath = lib.makeBinPath daemonPathPackages;
  envVars = {
    GITSITTER_CONFIG_DIR = "${config.xdg.configHome}";
    GITSITTER_STATE_DIR = "${config.xdg.stateHome}";
  };
in
{
  options.services.gitsitter = {
    enable = lib.mkEnableOption "gitsitter";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "self.packages.\${pkgs.stdenv.hostPlatform.system}.default";
      description = "The gitsitter package to install and run.";
    };

    settings = lib.mkOption {
      type = tomlFormat.type;
      default = { };
      description = ''
        Declarative contents of `config.toml` (flat top-level keys).
        These override compiled-in defaults.
      '';
    };

    trustedHosts = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      description = ''
        List of trusted hosts, one per entry. If set, generates the
        `trusted_hosts` file. If null, the file is not managed by nix.
      '';
    };

    shellIntegration = {
      bash = lib.mkEnableOption "bash integration";
      zsh = lib.mkEnableOption "zsh integration";
      fish = lib.mkEnableOption "fish integration";
    };

    systemd.enable = lib.mkOption {
      type = lib.types.bool;
      default = pkgs.stdenv.hostPlatform.isLinux;
      description = "Whether to run gitsitter as a user systemd service.";
    };

    launchd.enable = lib.mkOption {
      type = lib.types.bool;
      default = pkgs.stdenv.hostPlatform.isDarwin;
      description = "Whether to run gitsitter as a launchd user agent.";
    };

    githubIntegration.enable = lib.mkEnableOption "GitHub integration (relaxed ownership via gh CLI)";

    extraPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
      example = lib.literalExpression "[ pkgs.nodejs pkgs.python3 ]";
      description = ''
        Extra packages on the daemon's PATH, for git hooks (pre-push in
        particular) that need more than git, ssh, coreutils, grep and sed.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];
    home.sessionVariables = envVars;

    xdg.configFile."gitsitter/config.toml" = lib.mkIf (renderedSettings != { }) {
      source = tomlFormat.generate "gitsitter-config.toml" renderedSettings;
    };

    xdg.configFile."gitsitter/trusted_hosts" = lib.mkIf (cfg.trustedHosts != null) {
      text = lib.concatStringsSep "\n" cfg.trustedHosts + "\n";
    };

    # Keep in sync with src/embed/gitsitter.service and handle_install in src/cli.rs
    systemd.user.services.gitsitter = lib.mkIf cfg.systemd.enable {
      Unit = {
        Description = "gitsitter daemon";
      };
      Service = {
        Type = "exec";
        ExecStart = "${cfg.package}/bin/gitsitter daemon run";
        Restart = "on-failure";
        RestartSec = 5;
        Environment = [
          "PATH=${daemonPath}"
          "GITSITTER_CONFIG_DIR=${config.xdg.configHome}"
          "GITSITTER_STATE_DIR=${config.xdg.stateHome}"
        ];
      };
      Install = {
        WantedBy = [ "default.target" ];
      };
    };

    # Keep in sync with src/embed/com.gitsitter.daemon.plist and handle_install in src/cli.rs
    launchd.agents.gitsitter = lib.mkIf cfg.launchd.enable {
      enable = true;
      config = {
        Label = "com.gitsitter.daemon";
        ProgramArguments = [ "${cfg.package}/bin/gitsitter" "daemon" "run" ];
        RunAtLoad = true;
        KeepAlive = {
          SuccessfulExit = false;
        };
        StandardOutPath = "${config.xdg.stateHome}/gitsitter/gitsitter.out.log";
        StandardErrorPath = "${config.xdg.stateHome}/gitsitter/gitsitter.err.log";
        EnvironmentVariables = envVars // {
          PATH = daemonPath;
        };
      };
    };

    programs.bash.initExtra = lib.mkIf (cfg.shellIntegration.bash && config.programs.bash.enable) bashHook;

    programs.zsh.initExtra = lib.mkIf (cfg.shellIntegration.zsh && config.programs.zsh.enable) zshHook;

    programs.fish.interactiveShellInit = lib.mkIf (cfg.shellIntegration.fish && config.programs.fish.enable) fishHook;
  };
}
