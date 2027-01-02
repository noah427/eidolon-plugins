{
  lib,
  rustPlatform,
  cacert,
}:

rustPlatform.buildRustPackage {
  pname = "eidolon-desktop-sessions";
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
      ../praevenio_relay/service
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
    "eidolon-desktop-sessions"
  ];
  cargoTestFlags = [
    "-p"
    "eidolon-desktop-sessions"
  ];

  meta = {
    description = "Offer a desktop LAN door's exposed sessions to the Eidolon roster as plugin peers";
    license = lib.licenses.mit;
    mainProgram = "eidolon-desktop-sessions";
    platforms = lib.platforms.linux;
  };
}
