self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.winnerboard;
  json = pkgs.formats.json { };
  inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) native shell;
  rdp = cfg.rdp;
  renderNode = lib.types.strMatching "/dev/dri/renderD[0-9]+";
  renderer = lib.mkOption {
    type = lib.types.enum [
      "auto"
      "vulkan"
      "gles"
      "software"
    ];
    default = "auto";
    description = "Compositor renderer for this session.";
  };
  gpu = lib.mkOption {
    type = lib.types.nullOr renderNode;
    default = null;
    description = "DRM render node for this session's compositor.";
  };
  rdpDevices = lib.unique (
    lib.optional (rdp.gpu != null) rdp.gpu
    ++ lib.optional (renderNode.check rdp.encodeDevice) rdp.encodeDevice
    ++ rdp.extraGpuDevices
  );
  rdpLaunch = rdp.interactive && rdp.allowLaunch;
  # Include the headless backend's default 1024x640 primary output.
  rdpWidth = lib.foldl' (width: screen: width + screen.width) 1024 rdp.extraScreens;
  rdpHeight = lib.foldl' (height: screen: lib.max height screen.height) 640 rdp.extraScreens;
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
      renderer
      gpu
      drmDevice
      cutouts
      powerClient
      allowPreviews
      allowDocuments
      allowSystem
      allowAnnotations
      onScreenKeyboard
      handwriting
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
    desktop = lib.mkOption {
      type = lib.types.attrsOf json.type;
      default = { };
      example = {
        settings = {
          dark = true;
          restoreSession = true;
        };
        desks = [
          [
            1
            "Work"
          ]
          [
            2
            "Home"
          ]
        ];
        layouts = [
          "tiled"
          "floating"
        ];
      };
      description = "Read-only XDG desktop defaults. User configuration takes precedence.";
    };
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
    inherit renderer gpu;
    drmDevice = lib.mkOption {
      type = lib.types.nullOr (lib.types.strMatching "/dev/dri/card[0-9]+");
      default = null;
      description = "DRM display device for TTY sessions only.";
    };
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
    handwriting = lib.mkOption {
      type = lib.types.nullOr (lib.types.strMatching "/.+");
      default = null;
      description = "Offline handwriting program for the built-in keyboard. Reads a PGM image from stdin and returns up to five UTF-8 candidate lines.";
    };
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
          "selection"
        ]
      );
      default = [ ];
      description = "Agent permissions available for approval. Each connection still requires consent in the UI.";
    };
    xwayland = lib.mkEnableOption "Xwayland in WinnerBoard";
    qos = lib.mkEnableOption "resource weights for the desktop and limits for scheduled Hub syncs and winnerboard-background jobs";
    allowNetwork = lib.mkEnableOption "network access for Home Assistant and explicitly authorized widget sources";
    hubConfig = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
    };
    rdp = {
      enable = lib.mkEnableOption "an isolated loopback-only headless IronRDP session";
      inherit renderer gpu;
      avc = lib.mkEnableOption "AVC420 encoding instead of bitmap updates";
      encoder = lib.mkOption {
        type = lib.types.enum [
          "auto"
          "nvenc"
          "vaapi"
          "software"
        ];
        default = "auto";
        description = "AVC encoder for the isolated RDP session.";
      };
      encodeDevice = lib.mkOption {
        type = lib.types.nullOr (
          lib.types.either renderNode (lib.types.strMatching "0*([0-9]{1,2}|1[0-9]{2}|2[0-4][0-9]|25[0-5])")
        );
        default = null;
        description = "VA-API render node or NVENC ordinal (decimal string from 0 to 255).";
      };
      extraGpuDevices = lib.mkOption {
        type = lib.types.listOf (
          lib.types.either renderNode (lib.types.strMatching "/dev/nvidia([0-9]+|ctl|-uvm)")
        );
        default = [ ];
        description = ''
          Additional GPU nodes accessible to the entire isolated session. Selected
          RDP render nodes are included automatically. List NVIDIA nodes explicitly;
          an NVENC ordinal does not identify a device file.
        '';
      };
      interactive = lib.mkEnableOption ''
        binding the isolated headless session's dedicated Seat to each NLA-authenticated
        login with --rdp-session. Each login renews the configured input grants.
        Disconnect clears pressed input state but keeps the desktop and applications running.
        By default, only the first connection receives input grants and reconnects are view-only
      '';
      allowLaunch = lib.mkEnableOption "launching applications listed for the isolated RDP account in interactive mode";
      extraScreens = lib.mkOption {
        type = lib.types.listOf (
          lib.types.submodule {
            options = {
              width = lib.mkOption {
                type = lib.types.addCheck (lib.types.ints.between 320 4096) (width: lib.mod width 2 == 0);
              };
              height = lib.mkOption { type = lib.types.ints.between 240 4096; };
            };
          }
        );
        default = [ ];
        description = "Interactive RDP screens to the right of the primary display, in order. Online resizing requires AVC and client frame acknowledgements.";
      };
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
        assertion =
          !(cfg.desktop ? settings)
          || (
            builtins.isAttrs cfg.desktop.settings
            && lib.all (key: !(builtins.hasAttr key cfg.desktop.settings)) [
              "note"
              "tasks"
              "recent"
            ]
          );
        message = "programs.winnerboard.desktop.settings must not include notes, tasks or recent apps.";
      }
      {
        assertion = rdp.avc || rdp.encoder == "auto";
        message = "programs.winnerboard.rdp.encoder requires AVC when not auto.";
      }
      {
        assertion =
          rdp.encodeDevice == null
          || (
            rdp.avc
            && (
              (rdp.encoder == "vaapi" && renderNode.check rdp.encodeDevice)
              || (rdp.encoder == "nvenc" && !renderNode.check rdp.encodeDevice)
            )
          );
        message = "programs.winnerboard.rdp.encodeDevice requires AVC and an explicit matching vaapi render node or nvenc ordinal.";
      }
      {
        assertion = cfg.handwriting == null || (cfg.onScreenKeyboard && cfg.inputMethod == null);
        message = "programs.winnerboard.handwriting requires onScreenKeyboard without an external inputMethod.";
      }
      {
        assertion = !rdp.enable || !rdp.interactive || lib.any (grant: grant != "resize") rdp.input;
        message = "programs.winnerboard.rdp.interactive requires keyboard, pointer, touch or pen in rdp.input.";
      }
      {
        assertion =
          rdp.extraScreens == [ ] || (rdp.interactive && (rdp.avc || !(lib.elem "resize" rdp.input)));
        message = "programs.winnerboard.rdp.extraScreens requires interactive mode, and resize input also requires AVC.";
      }
      {
        assertion =
          builtins.length rdp.extraScreens <= 3 && rdpWidth <= 8192 && rdpWidth * rdpHeight <= 3840 * 2400;
        message = "programs.winnerboard.rdp.extraScreens allows up to 3 extra screens and a desktop at most 8192 pixels wide and 9216000 pixels in area.";
      }
      {
        assertion = builtins.length cfg.cutouts <= 8;
        message = "programs.winnerboard.cutouts accepts at most 8 rectangles.";
      }
      {
        assertion = !cfg.allowNetwork || cfg.hubConfig != null || cfg.components != null;
        message = "programs.winnerboard.allowNetwork requires hubConfig or components.";
      }
      {
        assertion = (cfg.agentSocket != null) == (cfg.agentPermissions != [ ]);
        message = "programs.winnerboard.agentSocket and a non-empty agentPermissions list must be set together.";
      }
    ];
    environment.etc."xdg/winnerboard/desktop.json" = lib.mkIf (cfg.desktop != { }) {
      source = json.generate "winnerboard-desktop.json" cfg.desktop;
    };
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
        BindPaths = rdpDevices;
        DeviceAllow = map (device: "${device} rw") rdpDevices;
        SupplementaryGroups =
          lib.optional (lib.any renderNode.check rdpDevices) "render"
          ++ lib.optional (lib.any (lib.hasPrefix "/dev/nvidia") rdpDevices) "video";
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
          + lib.optionalString (rdp.renderer != "auto") " --renderer ${rdp.renderer}"
          + lib.optionalString (rdp.gpu != null) " --gpu ${rdp.gpu}"
          + lib.optionalString rdp.avc " --rdp-avc"
          + lib.optionalString (rdp.encoder != "auto") " --rdp-encoder ${rdp.encoder}"
          + lib.optionalString (rdp.encodeDevice != null) " --rdp-encode-device ${rdp.encodeDevice}"
          + lib.optionalString rdp.interactive " --rdp-session"
          + lib.optionalString (rdp.extraScreens != [ ]) (
            lib.concatMapStrings (
              screen: " --extend ${toString screen.width}x${toString screen.height}"
            ) rdp.extraScreens
            + " --rdp-output WB-1"
            + lib.concatStrings (lib.imap1 (i: _: ",WB-${toString (i + 1)}") rdp.extraScreens)
          )
          + lib.optionalString rdpLaunch " --allow-launch"
          + lib.optionalString (
            rdp.input != [ ]
          ) " --rdp-input ${lib.concatStringsSep "," (lib.unique rdp.input)}";
      };
    };
  };
}
