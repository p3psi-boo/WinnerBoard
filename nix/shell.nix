{ pkgs, src }:
let
  inherit (pkgs) bun runCommand;
  arch =
    {
      x86_64-linux = {
        cpu = "x64";
        hash = "sha256-TkYTfXNqLH37zEum4o221ccfSFri0418aOs7W6oZZ5Q=";
      };
      aarch64-linux = {
        cpu = "arm64";
        hash = "sha256-sQNL8v5qjA2OwIy9+b6tQccAKmIuSGEi97tQthrEKa0=";
      };
    }
    .${pkgs.stdenv.hostPlatform.system};
  modules =
    runCommand
      "winnerboard-bun-${arch.cpu}-${builtins.substring 0 12 (builtins.hashFile "sha256" ../bun.lock)}"
      {
        nativeBuildInputs = [
          bun
          pkgs.cacert
        ];
        outputHashMode = "recursive";
        outputHash = arch.hash;
      }
      ''
        export HOME=$TMPDIR
        cp -r ${src} source
        chmod -R u+w source
        cd source
        bun install --frozen-lockfile --ignore-scripts --linker hoisted --cpu=${arch.cpu} --no-progress
        mv node_modules "$out"
      '';
in
runCommand "winnerboard-shell"
  {
    nativeBuildInputs = [ bun ];
  }
  ''
    cp -r ${src} source
    chmod -R u+w source
    cd source
    export HOME=$TMPDIR
    cp -r ${modules} node_modules
    chmod u+w node_modules/@pocketjs/cli/{,bin.mjs}
    patchShebangs node_modules/@pocketjs/cli/bin.mjs
    bun node_modules/typescript/bin/tsc --noEmit
    bun run build:shell
    install -Dm444 packages/shell/dist/shell.pkb "$out/share/winnerboard/shell.pkb"
  ''
