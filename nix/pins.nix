/*
  Local Nix derivations for armada-client's commit-boundary gate and agent tooling:
  exact Node 18.20.4 linux-x64 tarball (SPEC D1 + .nvmrc), official agy CLI, and omp.
*/
{ pkgs }:
{
  node18 = pkgs.stdenv.mkDerivation {
    pname = "nodejs";
    version = "18.20.4";
    src = pkgs.fetchurl {
      url = "https://nodejs.org/dist/v18.20.4/node-v18.20.4-linux-x64.tar.xz";
      hash = "sha256-WS6zXDUsfAyMSy7PnBnWFeeN5owgtmDrdL2F+Mg5UGM=";
    };
    nativeBuildInputs = [ pkgs.autoPatchelfHook ];
    buildInputs = [
      pkgs.stdenv.cc.cc.lib
      pkgs.zlib
    ];
    installPhase = ''
      runHook preInstall
      mkdir -p $out
      cp -r --no-preserve=ownership . $out/
      chmod -R u+w $out
      substituteInPlace $out/lib/node_modules/npm/bin/npm-cli.js $out/lib/node_modules/npm/bin/npx-cli.js \
        --replace-quiet '#!/usr/bin/env node' "#!$out/bin/node"
      runHook postInstall
    '';
    passthru.python = pkgs.python312;
    meta.mainProgram = "node";
  };

  agy = pkgs.stdenv.mkDerivation {
    pname = "agy";
    version = "1.5.15";
    src = pkgs.fetchurl {
      url = "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.15-5514532022517760/linux-x64/cli_linux_x64.tar.gz";
      hash = "sha512-rz8L5YuEdZQNefmr6hnnYuzD0mXqn1bP+N2AXie6KZtEowWnlQSn/+br36KaKUxW7cTK7Rh1mQv68v7xUI7IsA==";
    };
    nativeBuildInputs = [ pkgs.autoPatchelfHook ];
    buildInputs = [
      pkgs.stdenv.cc.cc.lib
      pkgs.zlib
    ];
    sourceRoot = ".";
    installPhase = ''
      runHook preInstall
      install -Dm755 antigravity $out/bin/agy
      runHook postInstall
    '';
    meta.mainProgram = "agy";
  };

  omp = pkgs.stdenvNoCC.mkDerivation {
    pname = "omp";
    version = "19.1.1";
    src = pkgs.fetchurl {
      url = "https://github.com/can1357/oh-my-pi/releases/download/v19.1.1/omp-linux-x64";
      hash = "sha256-BOlJD5OU2m1oBEdMwuQes9GPjiYhXfSzS91K1MDYpAE=";
    };
    dontUnpack = true;
    dontStrip = true;
    dontPatchELF = true;
    installPhase = ''
      runHook preInstall
      install -Dm755 $src $out/bin/omp
      runHook postInstall
    '';
    meta.mainProgram = "omp";
  };
}
