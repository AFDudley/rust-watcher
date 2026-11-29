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
      pkgs.sqlite.bin
      pkgs.sqlite.dev
      pkgs.sqlite.out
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

  # RW-27d: every crates.io dependency (rusqlite, alloy-primitives,
  # alloy-rlp, alloy-trie, serde(+derive), serde_json, sha2, hex) pinned in
  # the gate source tree's `Cargo.lock`, vendored by Nix via
  # `rustPlatform.importCargoLock` so `cargo test --offline` inside the gate
  # image resolves them from this store path instead of the network. Works
  # unchanged against the parent tree's pre-Stage-1 empty `Cargo.lock` (zero
  # crates.io entries vendors to an empty directory) and against the
  # populated lockfile Commit 2 of pebble rus-27d adds.
  cargoVendor = pkgs.rustPlatform.importCargoLock { lockFile = "${gateSrc}/Cargo.lock"; };

  # `CARGO_HOME=/gate-cargo` (set in `config.Env` below) picks this config
  # up: `replace-with = "vendored-sources"` redirects the crates-io source
  # to `/gate-cargo/vendor` — a symlink into the Nix-built `cargoVendor`
  # store path, planted below rather than handing cargo `${cargoVendor}`'s
  # store path directly, so no cargo invocation ever needs network access
  # regardless of what crates.io dependencies the gate source tree's
  # `Cargo.toml`/`Cargo.lock` name.
  #
  # The symlink indirection matters: `cargoVendor` itself is NOT listed in
  # this layer's (or any layer's) `copyToRoot` — n2c's `copyToRoot` copies a
  # store path's **contents** into the image root, so a bare
  # `${cargoVendor}` in `copyToRoot` would splat `cargoVendor`'s own
  # `.cargo/config.toml` (an unrelated per-crate build artifact some
  # `importCargoLock` outputs carry) onto the image's `/.cargo/config.toml`,
  # which is a different file from the `/gate-cargo/config.toml` this
  # derivation writes — and that stray root-level config.toml's own
  # `directory = "cargo-vendor-dir"` (a RELATIVE path) resolves, from
  # cargo's cwd of `/gate`, to `/cargo-vendor-dir`: a directory that does
  # not exist in the image, so cargo fails with "failed to read root of
  # directory source: /cargo-vendor-dir". Symlinking into `cargoVendor`'s
  # store path (which *does* land in the image automatically, because a
  # symlink target is part of the derivation's own closure that Nix copies
  # alongside it) gets the vendor directory into the image with no risk of
  # a second, colliding `config.toml` ever being copied to `/`.
  cargoConfigRoot = pkgs.runCommand "rust-watcher-gate-cargo-config" { } ''
    mkdir -p $out/gate-cargo
    ln -s ${cargoVendor} $out/gate-cargo/vendor
    cat > $out/gate-cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "/gate-cargo/vendor"
EOF
  '';

  cargoVendorLayer = n2c.buildLayer {
    copyToRoot = [ cargoConfigRoot ];
    layers = [ leanLayer ];
  };

  nixLdLibs = pkgs.runCommand "rust-watcher-gate-nix-ld-libs" { } ''
    mkdir -p $out/lib
    for d in ${pkgs.glibc}/lib ${pkgs.stdenv.cc.cc.lib}/lib ${pkgs.zlib}/lib ${pkgs.gmp}/lib ${pkgs.libuv}/lib ${pkgs.sqlite.out}/lib; do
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
    layers = [ cargoVendorLayer ];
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
    cargoVendorLayer
    fhsLayer
  ];
  copyToRoot = [ gateTree ];
  config = {
    WorkingDir = "/gate";
    Env = [
      "PATH=/bin"
      "HOME=/tmp"
      "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
      "CARGO_HOME=/gate-cargo"
      "PKG_CONFIG_PATH=${pkgs.sqlite.dev}/lib/pkgconfig"
    ];
  };
}
