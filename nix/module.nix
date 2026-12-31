self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.winnerboard;
  inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) native shell;
  rdp = cfg.rdp;
  rdpLaunch = rdp.interactive && rdp.allowLaunch;
  credentialPath = lib.types.addCheck (lib.types.strMatching "/[a-zA-Z0-9_+./-]+") (
    path: !builtins.hasContext path && !lib.hasPrefix "/nix/store/" path && builtins.toPath path == path
  );
  localPath = lib.types.nullOr (
    lib.types.addCheck lib.types.singleLineStr (
      path:
      lib.hasPrefix "/" path
      && !builtins.hasContext path
      && builtins.toPath path == path
      && path != builtins.storeDir
      && !lib.hasPrefix "${builtins.storeDir}/" path
    )
  );
  session = import ./session.nix {
    inherit pkgs native shell;
    inherit (cfg)
      shellBundle
      clipboardClient
      tty
      cutouts
      powerClient
      allowPreviews
      allowDocuments
      allowSystem
      allowAnnotations
      onScreenKeyboard
      inputMethod
      components
      contacts
      agentSocket
      agentPermissions
      xwayland
      qos
      hubConfig
      allowNetwork
      ;
  };
in
{
  options.programs.winnerboard = {
    enable = lib.mkEnableOption "WinnerBoard";
    shellBundle = lib.mkOption {
      type = localPath;
      default = null;
      description = ''
        Absolute local shell bundle path, watched for changes without copying the bundle
        into the Nix store. The packaged shell remains the fallback.
      '';
    };
    clipboardClient = lib.mkOption {
      type = lib.types.nullOr lib.types.nonEmptyStr;
      default = null;
      description = ''
        Path to a trusted program granted privileged clipboard access.
        The compositor disconnects the client when the screen locks.
      '';
    };
    tty = lib.mkEnableOption "the DRM/TTY backend by default for winnerboard-session";
    cutouts = lib.mkOption {
      type = lib.types.listOf (
        lib.types.submodule {
          options = {
            x = lib.mkOption { type = lib.types.ints.unsigned; };
            y = lib.mkOption { type = lib.types.ints.unsigned; };
            width = lib.mkOption { type = lib.types.ints.positive; };
            height = lib.mkOption { type = lib.types.ints.positive; };
          };
        }
      );
      default = [ ];
      description = "Primary display cutouts in unrotated physical pixels.";
    };
    powerClient = lib.mkOption {
      type = lib.types.nullOr lib.types.nonEmptyStr;
      default = null;
      description = "Power management client program for TTY sessions only.";
    };
    allowPreviews = lib.mkEnableOption "window previews on nested and TTY outputs";
    allowDocuments = lib.mkEnableOption "document search";
    allowSystem = lib.mkEnableOption "system controls";
    allowAnnotations = lib.mkEnableOption "screen annotations";
    onScreenKeyboard = lib.mkEnableOption "the built-in on-screen keyboard";
    inputMethod = lib.mkOption {
      type = lib.types.nullOr lib.types.nonEmptyStr;
      default = null;
      description = "External input method program.";
    };
    components = lib.mkOption {
      type = localPath;
      default = null;
      description = "Absolute local component directory, read at runtime without copying it into the Nix store.";
    };
    contacts = lib.mkOption {
      type = localPath;
      default = null;
      description = "Absolute path to a local vCard file, read at runtime without copying it into the Nix store.";
    };
    agentSocket = lib.mkOption {
      type = lib.types.nullOr (
        lib.types.addCheck (lib.types.strMatching "[a-zA-Z0-9._-]+") (name: name != "." && name != "..")
      );
      default = null;
      description = "Agent socket name under XDG_RUNTIME_DIR.";
    };
    agentPermissions = lib.mkOption {
      type = lib.types.listOf (
        lib.types.enum [
          "status"
          "windows"
          "desks"
          "display"
          "tasks"
          "commands"
        ]
      );
      default = [ ];
      description = "Agent permissions available for approval. Each connection still requires consent in the UI.";
    };
    xwayland = lib.mkEnableOption "Xwayland in WinnerBoard";
    qos = lib.mkEnableOption "transient user scopes for the shell and desktop services";
    allowNetwork = lib.mkEnableOption "Home Assistant network access";
    hubConfig = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
    };
    rdp = {
      enable = lib.mkEnableOption "an isolated loopback-only headless IronRDP session";
      avc = lib.mkEnableOption ''
        explicit AVC420 encoding with VA-API when available and software encoding
        otherwise. By default, the session uses compatible bitmap updates
      '';
      interactive = lib.mkEnableOption ''
        binding the isolated headless session's dedicated Seat to each NLA-authenticated
        login with --rdp-session. Each login renews the configured input grants.
        Disconnect clears pressed input state but keeps the desktop and applications running.
        By default, only the first connection receives input grants and reconnects are view-only
      '';
      allowLaunch = lib.mkEnableOption "launching applications listed for the isolated RDP account in interactive mode";
      port = lib.mkOption {
        type = lib.types.port;
        default = 3389;
      };
      certificateFile = lib.mkOption { type = credentialPath; };
      keyFile = lib.mkOption { type = credentialPath; };
      credentialsFile = lib.mkOption { type = credentialPath; };
      input = lib.mkOption {
        type = lib.types.listOf (
          lib.types.enum [
            "keyboard"
            "pointer"
            "touch"
            "pen"
            "resize"
          ]
        );
        default = [ ];
        description = ''
          RDP input grants. Resize independently permits resizing the virtual display
          without granting device input. Interactive sessions require at least one device.
        '';
      };
    };
  };
  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = !rdp.enable || !rdp.interactive || lib.any (grant: grant != "resize") rdp.input;
        message = "programs.winnerboard.rdp.interactive requires keyboard, pointer, touch or pen in rdp.input.";
      }
      {
        assertion = builtins.length cfg.cutouts <= 8;
        message = "programs.winnerboard.cutouts accepts at most 8 rectangles.";
      }
      {
        assertion = !cfg.allowNetwork || cfg.hubConfig != null;
        message = "programs.winnerboard.allowNetwork requires programs.winnerboard.hubConfig.";
      }
      {
        assertion = !cfg.onScreenKeyboard || cfg.inputMethod == null;
        message = "programs.winnerboard.onScreenKeyboard and inputMethod are mutually exclusive.";
      }
      {
        assertion = (cfg.agentSocket != null) == (cfg.agentPermissions != [ ]);
        message = "programs.winnerboard.agentSocket and a non-empty agentPermissions list must be set together.";
      }
    ];
    environment.systemPackages = [ session ];
    services.displayManager.sessionPackages = [ session ];
    security.pam.services.swaylock = { };
    hardware.graphics.enable = true;
    fonts.packages = [ pkgs.noto-fonts-cjk-sans ];

    users.groups.winnerboard-rdp = lib.mkIf rdp.enable { };
    users.users.winnerboard-rdp = lib.mkIf rdp.enable {
      isSystemUser = true;
      group = "winnerboard-rdp";
      home = "/var/lib/winnerboard-rdp";
    };

    systemd.services.winnerboard-rdp = lib.mkIf rdp.enable {
      wantedBy = [ "multi-user.target" ];
      path = lib.optionals rdpLaunch [
        pkgs.weston
        pkgs.glib.bin
        pkgs.bashInteractive
      ];
      environment = {
        SHELL = lib.mkIf rdpLaunch "${pkgs.bashInteractive}/bin/bash";
        HOME = "/var/lib/winnerboard-rdp";
        XDG_RUNTIME_DIR = "/run/winnerboard-rdp";
        XDG_CURRENT_DESKTOP = "WinnerBoard";
        WINNERBOARD_RDP_PORT = toString rdp.port;
        WINNERBOARD_RDP_CERT = "%d/cert";
        WINNERBOARD_RDP_KEY = "%d/key";
        WINNERBOARD_RDP_CREDENTIALS = "%d/login";
      };
      serviceConfig = {
        User = "winnerboard-rdp";
        Group = "winnerboard-rdp";
        StateDirectory = "winnerboard-rdp";
        StateDirectoryMode = "0700";
        RuntimeDirectory = "winnerboard-rdp";
        RuntimeDirectoryMode = "0700";
        WorkingDirectory = "/var/lib/winnerboard-rdp";
        UMask = "0077";
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectHome = true;
        ProtectSystem = "strict";
        NoNewPrivileges = true;
        InaccessiblePaths = [ "-/run/dbus/system_bus_socket" ];
        IPAddressDeny = "any";
        IPAddressAllow = "localhost";
        LoadCredential = [
          "cert:${rdp.certificateFile}"
          "key:${rdp.keyFile}"
          "login:${rdp.credentialsFile}"
        ];
        ExecStart =
          "${pkgs.dbus}/bin/dbus-run-session --config-file=${pkgs.dbus}/share/dbus-1/session.conf -- ${native}/bin/winnerboard --headless --rdp --shell ${shell}/share/winnerboard/shell.pkb"
          + lib.optionalString rdp.avc " --rdp-avc"
          + lib.optionalString rdp.interactive " --rdp-session"
          + lib.optionalString rdpLaunch " --allow-launch"
          + lib.optionalString (
            rdp.input != [ ]
          ) " --rdp-input ${lib.concatStringsSep "," (lib.unique rdp.input)}";
      };
    };
  };
}
