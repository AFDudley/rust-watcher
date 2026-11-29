{ pkgs }:
let
  mkLean = version: hash: pkgs.stdenv.mkDerivation {
    pname = "lean4";
    inherit version;
    src = pkgs.fetchurl {
      url = "https://github.com/leanprover/lean4/releases/download/v${version}/lean-${version}-linux.tar.zst";
      inherit hash;
    };
    nativeBuildInputs = [ pkgs.autoPatchelfHook pkgs.zstd ];
    buildInputs = [ pkgs.stdenv.cc.cc.lib pkgs.gmp pkgs.libuv pkgs.zlib ];
    unpackCmd = ''
      zstd -d --stdout "$curSrc" | tar -x
    '';
    installPhase = ''
      runHook preInstall
      mkdir -p $out
      cp -r --no-preserve=ownership . $out/
      chmod -R u+w $out
      find $out/bin -maxdepth 1 -type f -exec chmod +x {} +
      runHook postInstall
    '';
  };

  lean4350 = mkLean "4.35.0" "sha256-colZekRUMkbJInuMrlAXZ+CVzhf21Ei5X8So3Jcmj20=";

  leanDispatchScript = name: pkgs.writeShellScriptBin name ''
    set -e
    dir="$PWD"
    while [ "$dir" != "/" ] && [ ! -f "$dir/lean-toolchain" ]; do
      dir="$(dirname "$dir")"
    done
    if [ ! -f "$dir/lean-toolchain" ]; then
      echo "${name}: no lean-toolchain file in $PWD or any parent directory" >&2
      exit 2
    fi
    toolchain="$(tr -d '[:space:]' < "$dir/lean-toolchain")"
    case "$toolchain" in
      leanprover/lean4:v4.35.0) exec ${lean4350}/bin/${name} "$@" ;;
      *)
        echo "${name}: $dir/lean-toolchain names '$toolchain'; expected leanprover/lean4:v4.35.0" >&2
        exit 2
        ;;
    esac
  '';

  leanDispatch = pkgs.symlinkJoin {
    name = "lean4-dispatch";
    paths = map leanDispatchScript [ "lean" "lake" "leanc" "lean4checker" ];
  };
in
{
  inherit lean4350 leanDispatch;
}
