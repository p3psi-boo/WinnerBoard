{
  pkgs,
  native,
  shell,
  shellBundle ? null,
  clipboardClient ? null,
  tty ? false,
  cutouts ? [ ],
  powerClient ? null,
  allowPreviews ? false,
  allowDocuments ? false,
  allowSystem ? false,
  allowAnnotations ? false,
  onScreenKeyboard ? false,
  handwriting ? null,
  inputMethod ? null,
  components ? null,
  contacts ? null,
  agentSocket ? null,
  agentPermissions ? [ ],
  xwayland ? false,
  qos ? false,
  hubConfig ? null,
  allowNetwork ? false,
}:
let
  inherit (pkgs) lib;
  defaultShell = "${shell}/share/winnerboard/shell.pkb";
  flags = [
    "--shell"
    (if shellBundle == null then defaultShell else shellBundle)
  ]
  ++ lib.optionals (shellBundle != null) [
    "--fallback-shell"
    defaultShell
    "--watch-shell"
  ]
  ++ lib.optionals (clipboardClient != null) [
    "--clipboard-client"
    clipboardClient
  ]
  ++ [
    "--allow-launch"
    "--locker"
    (lib.getExe pkgs.swaylock)
  ]
  ++ lib.optional tty "--tty"
  ++ lib.concatMap (c: [
    "--cutout"
    "${toString c.x},${toString c.y},${toString c.width},${toString c.height}"
  ]) cutouts
  ++ lib.optionals (tty && powerClient != null) [
    "--power-client"
    powerClient
  ]
  ++ lib.optional allowPreviews "--allow-previews"
  ++ lib.optional allowDocuments "--allow-documents"
  ++ lib.optional allowSystem "--allow-system"
  ++ lib.optional allowAnnotations "--allow-annotations"
  ++ lib.optional onScreenKeyboard "--on-screen-keyboard"
  ++ lib.optionals (handwriting != null) [
    "--handwriting"
    handwriting
  ]
  ++ lib.optionals (inputMethod != null) [
    "--input-method"
    inputMethod
  ]
  ++ lib.optionals (components != null) [
    "--components"
    components
  ]
  ++ lib.optionals (contacts != null) [
    "--contacts"
    contacts
  ]
  ++ lib.optionals (agentSocket != null) [
    "--agent-socket"
    agentSocket
    "--agent-permissions"
    (lib.concatStringsSep "," (lib.unique agentPermissions))
  ]
  ++ lib.optional xwayland "--xwayland"
  ++ lib.optionals (hubConfig != null) [
    "--hub-config"
    hubConfig
  ]
  ++ lib.optional (allowNetwork && (hubConfig != null || components != null)) "--allow-network";
in
pkgs.runCommand "winnerboard-session"
  {
    nativeBuildInputs = [ pkgs.makeWrapper ];
    passthru.providedSessions = [ "winnerboard" ];
    meta.mainProgram = "winnerboard-session";
  }
  ''
    mkdir -p "$out/bin" "$out/share/wayland-sessions"
    ln -s ${native}/bin/winnerboard{,-rdp,-background} "$out/bin/"
    makeWrapper ${native}/bin/winnerboard "$out/bin/winnerboard-session" \
      --set XDG_CURRENT_DESKTOP WinnerBoard \
      --set WINNERBOARD_QOS ${lib.boolToString qos} \
      ${
        lib.optionalString (!tty && powerClient != null)
          "--run ${lib.escapeShellArg ''
            for arg in "$@"; do
              if [ "$arg" = --tty ]; then
                set -- --power-client ${lib.escapeShellArg powerClient} "$@"
                break
              fi
            done
          ''}"
      } \
      --add-flags ${lib.escapeShellArg (lib.escapeShellArgs flags)}
    cat > "$out/share/wayland-sessions/winnerboard.desktop" <<DESKTOP
    [Desktop Entry]
    Name=WinnerBoard
    Type=Application
    DesktopNames=WinnerBoard;
    Exec=$out/bin/winnerboard-session${lib.optionalString (!tty) " --tty"}
    DESKTOP
  ''
