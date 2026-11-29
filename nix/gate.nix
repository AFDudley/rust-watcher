{
  pkgs,
  n2c,
  pins,
  lean,
  gateSrc,
}:
let
  baseToolsEnv = pkgs.buildEnv {
    name = "rust-watcher-base-tools";
    paths = [
      pkgs.bashInteractive
      pkgs.coreutils
      pkgs.gnugrep
      pkgs.gnused
      pkgs.findutils
      pkgs.which
      pkgs.git
      pkgs.cacert
      pkgs.curl
      pkgs.util-linux
      pkgs.shadow
      pkgs.catatonit
      pkgs.python312
      pins.agy
      pins.omp
      pkgs.rustc
      pkgs.cargo
      pkgs.gcc
      pkgs.pkg-config
      pkgs.sqlite
    ];
    ignoreCollisions = true;
  };

  baseToolsLayer = n2c.buildLayer {
    copyToRoot = [ baseToolsEnv ];
  };

  leanLayer = n2c.buildLayer {
    copyToRoot = [ lean.leanDispatch ];
    layers = [ baseToolsLayer ];
  };

  nixLdLibs = pkgs.runCommand "rust-watcher-gate-nix-ld-libs" { } ''
    mkdir -p $out/lib
    for d in ${pkgs.glibc}/lib ${pkgs.stdenv.cc.cc.lib}/lib ${pkgs.zlib}/lib ${pkgs.gmp}/lib ${pkgs.libuv}/lib; do
      for f in "$d"/*; do
        ln -sf "$f" "$out/lib/$(basename "$f")"
      done
    done
    ln -sf ${pkgs.glibc}/lib/ld-linux-x86-64.so.2 $out/lib/ld.so
  '';

  fhsRoot = pkgs.runCommand "rust-watcher-gate-fhs-root" { } ''
    mkdir -p $out/usr/bin $out/tmp $out/home $out/etc $out/lib64 $out/run/current-system/sw/share/nix-ld
    chmod 1777 $out/tmp
    ln -s ${pkgs.coreutils}/bin/env $out/usr/bin/env
    ln -s ${pkgs.nix-ld}/libexec/nix-ld $out/lib64/ld-linux-x86-64.so.2
    ln -s ${nixLdLibs}/lib $out/run/current-system/sw/share/nix-ld/lib
    cat > $out/etc/passwd <<'P'
root:x:0:0:root:/root:/bin/sh
nobody:x:65534:65534:nobody:/var/empty:/bin/false
P
    cat > $out/etc/group <<'G'
root:x:0:
nogroup:x:65534:
G
    cat > $out/etc/shadow <<'S'
root:!:1::::::
nobody:!:1::::::
S
    chmod 0640 $out/etc/shadow
    cat > $out/etc/gshadow <<'GS'
root:!::
nogroup:!::
GS
    chmod 0640 $out/etc/gshadow
    cat > $out/etc/nsswitch.conf <<'NS'
passwd: files
group: files
shadow: files
hosts: files dns
NS
  '';

  fhsLayer = n2c.buildLayer {
    copyToRoot = [ fhsRoot ];
    layers = [ leanLayer ];
  };

  gateTree = pkgs.runCommand "rust-watcher-gate-tree" { } ''
    mkdir -p $out/gate
    cp -r ${gateSrc}/. $out/gate/
    chmod -R u+w $out/gate
  '';
in
n2c.buildImage {
  name = "localhost/rust-watcher-gate";
  layers = [
    baseToolsLayer
    leanLayer
    fhsLayer
  ];
  copyToRoot = [ gateTree ];
  config = {
    WorkingDir = "/gate";
    Env = [
      "PATH=/bin"
      "HOME=/tmp"
      "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
    ];
  };
}
