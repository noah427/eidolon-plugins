{
  lib,
  rustPlatform,
  cacert,
}:

rustPlatform.buildRustPackage {
  pname = "eidolon-fluxer";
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
    "eidolon-fluxer"
  ];
  cargoTestFlags = [
    "-p"
    "eidolon-fluxer"
  ];

  meta = {
    description = "The Fluxer gateway and thread bridge behind eidolon's fluxer_* tools";
    license = lib.licenses.mit;
    mainProgram = "eidolon-fluxer";
    platforms = lib.platforms.linux;
  };
}
