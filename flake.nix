{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      eachSystem = lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
      ];
      perSystem = eachSystem (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          libraries = with pkgs; [
            libxkbcommon
            wayland
            pixman
            pipewire
            ffmpeg.dev
            libva
            pango
            cairo
            libglvnd
            libdrm
            libgbm
            libinput
            seatd
            udev
          ];
          runtime = with pkgs; [
            bubblewrap
            curl
            dbus
            ffmpeg
            xwayland
            xwayland-satellite
            xauth
            wireplumber
            pulseaudio
            swaylock
            glib.bin
          ];
          libraryPath = lib.makeLibraryPath (
            with pkgs;
            [
              libxkbcommon
              wayland
              libglvnd
              vulkan-loader
              libX11
              libXcursor
              libXi
              libXrandr
            ]
          );
          egl = "/run/opengl-driver/share/glvnd/egl_vendor.d:${pkgs.mesa}/share/glvnd/egl_vendor.d";
          icons = "${pkgs.adwaita-icon-theme}/share/icons";
          src =
            files:
            lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions files;
            };
          shell = import ./nix/shell.nix {
            inherit pkgs;
            src = src (
              [
                ./package.json
                ./bun.lock
                ./tsconfig.json
                ./crates/pocket-host/pocket.host.json
                ./crates/pocket-host/pocket_profile.rs
                ./packages/shell/build.ts
                ./packages/shell/pocket.host.config.ts
              ]
              ++
                lib.concatMap
                  (dir: [
                    (dir + "/package.json")
                    (dir + "/src")
                  ])
                  [
                    ./packages/sdk
                    ./packages/shell
                    ./packages/ui
                    ./packages/widgets
                  ]
            );
          };
          native = pkgs.rustPlatform.buildRustPackage {
            pname = "winnerboard";
            version = (lib.importTOML ./Cargo.toml).workspace.package.version;
            src = src [
              ./Cargo.toml
              ./Cargo.lock
              ./crates
            ];
            cargoLock.lockFile = ./Cargo.lock;
            env.WINNERBOARD_DBUS_CONFIG = "${pkgs.dbus}/share/dbus-1/session.conf";
            cargoBuildFlags = [
              "--workspace"
              "--all-features"
            ];
            cargoTestFlags = [
              "--workspace"
              "--all-features"
            ];
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.makeWrapper
              pkgs.rustPlatform.bindgenHook
              pkgs.cmake
            ];
            dontUseCmakeConfigure = true;
            buildInputs = libraries ++ [ pkgs.aws-lc ];
            postInstall = ''
              wrapProgram "$out/bin/winnerboard" \
                --prefix PATH : ${lib.makeBinPath runtime} \
                --suffix LD_LIBRARY_PATH : ${libraryPath} \
                --set-default __EGL_VENDOR_LIBRARY_DIRS ${egl} \
                --set-default XCURSOR_PATH ${icons} \
                --set-default XCURSOR_THEME Adwaita
              for program in winnerboard-pocket-host winnerboard-services winnerboard-rdp winnerboard-ink winnerboard-keyboard; do
                test -x "$out/bin/$program"
              done
              wrapProgram "$out/bin/winnerboard-rdp" \
                --suffix LD_LIBRARY_PATH : /run/opengl-driver/lib
              for program in winnerboard-pocket-host winnerboard-ink; do
                wrapProgram "$out/bin/$program" \
                  --suffix LD_LIBRARY_PATH : ${libraryPath} \
                  --set-default __EGL_VENDOR_LIBRARY_DIRS ${egl}
              done
              # Keep the DRM owner in its logind session and preserve the services' private bus.
              for program in winnerboard winnerboard-pocket-host winnerboard-ink winnerboard-services; do
                clamp=0
                case "$program" in
                  winnerboard) cpu=400; io=200; low=128M ;;
                  winnerboard-ink) cpu=400; io=200; low=32M; clamp=128 ;;
                  winnerboard-pocket-host) cpu=200; io=150; low=128M; clamp=64 ;;
                  winnerboard-services) cpu=100; io=100; low=0 ;;
                esac
                mv "$out/bin/$program" "$out/bin/.$program"
                cat > "$out/bin/$program" <<EOF
              #!${pkgs.runtimeShell}
              set -- "$out/bin/.$program" "\$@"
              if [ "\$WINNERBOARD_QOS" != true ]; then
                exec "\$@"
              fi
              if [ "$program" = winnerboard ]; then
                for arg do
                  if [ "\$arg" = --tty ]; then
                    exec "\$@"
                  fi
                done
              fi
              if [ "$clamp" -gt 0 ] && command -v uclampset >/dev/null; then
                uclampset -m $clamp -p "\$\$" </dev/null >/dev/null 2>&1 || :
              fi
              if ${pkgs.coreutils}/bin/env -u DBUS_SESSION_BUS_ADDRESS \
                  ${pkgs.systemd}/bin/systemctl --user show -p Version </dev/null >/dev/null 2>&1; then
                if [ "\''${DBUS_SESSION_BUS_ADDRESS+x}" = x ]; then
                  set -- ${pkgs.coreutils}/bin/env DBUS_SESSION_BUS_ADDRESS="\$DBUS_SESSION_BUS_ADDRESS" "\$@"
                fi
                unset DBUS_SESSION_BUS_ADDRESS
                exec ${pkgs.systemd}/bin/systemd-run --user --quiet --scope --expand-environment=no --slice=app.slice \
                  -p CPUWeight=$cpu -p IOWeight=$io -p MemoryLow=$low -- "\$@"
              fi
              exec "\$@"
              EOF
                chmod +x "$out/bin/$program"
              done
              cat > "$out/bin/winnerboard-background" <<'EOF'
              #!${pkgs.runtimeShell}
              if [ "$WINNERBOARD_QOS" != true ]; then
                exec "$@"
              fi
              if ! group=$(${pkgs.coreutils}/bin/env -u DBUS_SESSION_BUS_ADDRESS \
                  ${pkgs.systemd}/bin/systemctl --user show -p ControlGroup --value -- -.slice </dev/null 2>/dev/null) ||
                  [[ "$group" != /* ]] ||
                  ! read -r controllers 2>/dev/null < "/sys/fs/cgroup$group/cgroup.controllers"; then
                exec "$@"
              fi
              for controller in cpu memory io; do
                if [[ " $controllers " != *" $controller "* ]]; then
                  exec "$@"
                fi
              done
              if [[ -v DBUS_SESSION_BUS_ADDRESS ]]; then
                export WINNERBOARD_PRIVATE_BUS="$DBUS_SESSION_BUS_ADDRESS"
                unset DBUS_SESSION_BUS_ADDRESS
                set -- ${pkgs.runtimeShell} -c '
                  export DBUS_SESSION_BUS_ADDRESS="$WINNERBOARD_PRIVATE_BUS"
                  unset WINNERBOARD_PRIVATE_BUS
                  exec "$@"
                ' winnerboard-background "$@"
              fi
              exec ${pkgs.systemd}/bin/systemd-run --user --scope --quiet --expand-environment=no --slice=background.slice \
                -p CPUQuota=50% -p CPUWeight=20 -p IOWeight=20 -p MemoryHigh=512M -p MemoryMax=1G -- "$@"
              EOF
              chmod +x "$out/bin/winnerboard-background"
            '';
            meta.mainProgram = "winnerboard";
          };
        in
        {
          checks = import ./nix/checks.nix { inherit pkgs native shell; };
          packages = {
            inherit native shell;
            default = import ./nix/session.nix { inherit pkgs native shell; };
          };
          devShell = pkgs.mkShell {
            packages =
              libraries
              ++ runtime
              ++ (with pkgs; [
                cargo
                rustPlatform.bindgenHook
                rustc
                rustfmt
                clippy
                bun
                pkg-config
                wayland-utils
                weston
              ]);
            LD_LIBRARY_PATH = libraryPath;
            FONTCONFIG_FILE = pkgs.makeFontsConf {
              fontDirectories = [ pkgs.noto-fonts-cjk-sans ];
            };
            shellHook = ''
              export PATH=${lib.makeBinPath runtime}:$PATH
              if [ -z "$XCURSOR_PATH" ] && [ -z "$XCURSOR_THEME" ]; then
                export XCURSOR_THEME=Adwaita
                export XCURSOR_PATH=${icons}
              fi
            '';
            __EGL_VENDOR_LIBRARY_DIRS = egl;
          };
        }
      );
    in
    {
      checks = eachSystem (system: perSystem.${system}.checks);
      packages = eachSystem (system: perSystem.${system}.packages);
      devShells = eachSystem (system: {
        default = perSystem.${system}.devShell;
      });
      nixosModules.default = import ./nix/module.nix self;
    };
}
