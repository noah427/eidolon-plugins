{
  lib,
  rustPlatform,
  cacert,
}:

rustPlatform.buildRustPackage {
  pname = "eidolon-praevenio";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ../.;
    # Cargo loads all workspace manifests, even with -p.
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ./service
      ../browser/service
      ../librewolf/service
      ../claude/service
      ../godot/service
      ../fluxer/service
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;
  # Even a loopback test client initializes rustls's platform verifier.
  # The build sandbox has no /etc/ssl; use the Nix CA bundle for the tests.
  preCheck = ''
    export SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt
  '';
  cargoBuildFlags = [
    "-p"
    "eidolon-praevenio"
  ];
  cargoTestFlags = [
    "-p"
    "eidolon-praevenio"
  ];

  meta = {
    description = "The remote Praevenio relay: a seat's channels offered as Eidolon plugin peers";
    license = lib.licenses.mit;
    mainProgram = "eidolon-praevenio";
    platforms = lib.platforms.linux;
  };
}
