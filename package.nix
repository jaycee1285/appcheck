{
  lib,
  rustPlatform,
  pkg-config,
  makeWrapper,
  grim,
  lswt,
  bubblewrap,
  dbus,
  steam-run-free,
}:

rustPlatform.buildRustPackage {
  pname = "apptrack";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
    ];
  };

  cargoLock.lockFile = ./Cargo.lock;
  nativeBuildInputs = [ pkg-config makeWrapper ];

  # This one integration assertion deliberately reads John's live Home Manager
  # files. The ordinary repo gate runs it; Nix's isolated builder cannot see
  # /home/john/repos/config, so retain every other test here.
  checkFlags = [
    "--skip"
    "nix_strategy::tests::every_reviewed_bootstrap_nix_expression_matches_live_home_config"
  ];

  # Launch check / trial (`L`, `T`, launch-all, trial-all) need a screenshot tool,
  # a window lister, the sandbox, a private session bus and the FHS retry context.
  # Suffixed so John's own tools win; labwc itself comes from the system.
  postInstall = ''
    wrapProgram $out/bin/apptrack \
      --suffix PATH : ${lib.makeBinPath [ grim lswt bubblewrap dbus steam-run-free ]}
  '';

  meta = {
    description = "Personal application ledger for decisions, provenance, and updates";
    license = lib.licenses.mit;
    mainProgram = "apptrack";
    platforms = lib.platforms.linux;
  };
}
