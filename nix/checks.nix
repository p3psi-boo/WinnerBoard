{
  pkgs,
  native,
  shell,
}:
{
  desktop =
    pkgs.runCommand "winnerboard-desktop-check"
      {
        nativeBuildInputs = with pkgs; [
          dbus
          grim
          imagemagick
          wayland-utils
          weston
          wlr-randr
        ];
        FONTCONFIG_FILE = pkgs.makeFontsConf {
          fontDirectories = [ pkgs.noto-fonts-cjk-sans ];
        };
      }
      ''
        unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET DBUS_SESSION_BUS_ADDRESS
        export HOME="$PWD/home" XDG_RUNTIME_DIR="$PWD/run"
        export XDG_CONFIG_HOME="$HOME/config" XDG_CACHE_HOME="$HOME/cache"
        export XDG_DATA_HOME="$HOME/data" XDG_STATE_HOME="$HOME/state"
        export DBUS_SYSTEM_BUS_ADDRESS="unix:path=$PWD/no-system-bus"
        mkdir -m700 "$HOME" "$XDG_RUNTIME_DIR"

        timeout 60 dbus-run-session --config-file=${pkgs.dbus}/share/dbus-1/session.conf -- bash -eu -o pipefail <<'SESSION'
        # Each privileged client gets a single Wayland connection on stdin.
        for step in desktop window restored portrait resize; do
          cat > "$step" <<'CLIENT'
        #!${pkgs.runtimeShell}
        set -eu
        step=$(basename "$0")
        until test -e "$step.start"; do sleep 0.05; done
        if test "$step" = resize; then
          wlr-randr --output WB-1 --custom-mode 640x1024
        else
          grim -o WB-1 "$step.png"
        fi
        touch "$step.done"
        CLIENT
          chmod +x "$step"
        done

        WAYLAND_DEBUG=server ${native}/bin/winnerboard --headless --size 1024x640 \
          --shell ${shell}/share/winnerboard/shell.pkb \
          --capture-client ./desktop --capture-client ./window \
          --capture-client ./restored --capture-client ./portrait \
          --output-manager ./resize >display 2>compositor.log &
        server=$!
        trap 'if test $? -ne 0; then tail -40 compositor.log; fi; kill "$server" || :' EXIT

        await() {
          until "$@"; do
            kill -0 "$server"
            sleep 0.05
          done
        }
        step() {
          # The one-shot captures must measure settled windows, not the fade.
          case "$1" in window|restored) sleep 1 ;; esac
          touch "$1.start"
          await test -e "$1.done"
        }

        await grep -q 'wl_surface.*attach' compositor.log
        export WAYLAND_DISPLAY=$(sed -n 's/^WAYLAND_DISPLAY=//p' display)
        test -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
        wayland-info >globals
        grep -q xdg_wm_base globals
        grep -q wl_output globals
        if grep -E 'ext_.*capture|zwlr_(screencopy|output_manager)' globals; then exit 1; fi

        step desktop
        magick -size 320x240 xc:magenta marker.png
        WAYLAND_DEBUG=client weston-image marker.png 2>weston.log &
        client=$!
        await grep -q "wl_surface.*attach" weston.log
        step window
        kill "$client"
        wait "$client" || :
        wayland-info >/dev/null
        step restored
        step resize
        await grep -q "wl_surface.*damage_buffer.*640, 1024" compositor.log
        step portrait

        for frame in desktop window restored portrait; do
          size=1024x640
          if test "$frame" = portrait; then size=640x1024; fi
          test "$(magick identify -format '%wx%h' "$frame.png")" = "$size"
          test "$(magick identify -format '%k' "$frame.png")" -gt 32
        done
        magick window.png -transparent magenta -alpha extract -format "%[fx:1-mean]" info: |
          awk 'END {exit !($1 > 0.01)}'
        difference() {
          magick desktop.png "$1.png" -compose difference -composite -format '%[fx:mean]' info:
        }
        awk -v opened="$(difference window)" -v closed="$(difference restored)" \
          'BEGIN {print opened, closed; exit !(closed != "" && opened > 0.005 && closed < opened / 2)}'
        SESSION
        touch "$out"
      '';
}
