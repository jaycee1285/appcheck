{
  # A candidate nix-ld library directory: John's configured nix-ld set (read from
  # his config's working tree) plus extras suggested by AppTrack trial failures and
  # common GUI stacks. Point NIX_LD_LIBRARY_PATH at `result/lib` to see what would
  # run after adding them, without rebuilding NixOS:
  #
  #   nix build ./nixld-candidate
  #   NIX_LD_LIBRARY_PATH=$PWD/result/lib apptrack trial-all
  #
  # Nothing here changes the system; promoting an extra means adding it to
  # ~/repos/config/modules/nix-ld.nix.
  description = "AppTrack: candidate nix-ld library set for trials";

  inputs.config.url = "git+file:///home/john/repos/config";

  outputs = { self, config }:
    let
      system = "x86_64-linux";
      host = config.nixosConfigurations.Zed;
      pkgs = host.pkgs;
      configured = host.config.programs.nix-ld.libraries;

      # Each group names the failure or stack that put it here.
      extras = with pkgs; {
        # oxideterm: libgstallocators-1.0.so.0; media in Tauri/WebKit apps.
        gstreamer = with gst_all_1; [ gstreamer gst-plugins-base gst-plugins-good ];
        # sealwax: libwebkitgtk-6.0.so.4; GTK4/libadwaita apps.
        gtk4 = [ webkitgtk_6_0 gtk4 libadwaita graphene ];
        # Tauri v1/v2 apps linking WebKitGTK 4.1 and libsoup 3.
        # (libjavascriptcoregtk-4.1 ships inside webkitgtk_4_1.)
        tauri = [ webkitgtk_4_1 libsoup_3 ];
        # revpdf: libepoxy.so.0.
        gl = [ libepoxy libGLU libva libvdpau ];
        # gdiagram: libxdot.so.4 (graphviz).
        graphviz = [ graphviz ];
        # nectarlink and other Qt6 apps when not bundled.
        qt6 = with qt6; [ qtbase qtdeclarative qtwayland qtsvg ];
        # GTK3 dependency libraries a binary may NEED directly.
        gtk3stack = [ gdk-pixbuf pango cairo harfbuzz at-spi2-atk at-spi2-core libepoxy ];
        # Games/media/common C deps.
        media = [ SDL2 openal ffmpeg libsndfile ];
        misc = [ icu libsecret sqlite curl libusb1 libxshmfence libxkbfile ];
        # hope-agent (Electron): libgbm.so.1. leaftop (Vala): libgee-0.8.so.2, libgudev-1.0.so.0.
        discovered = [ libgbm libgee libgudev ];
      };
      # Default outputs lie: gstreamer's is `bin`, krb5's library lives in `lib`.
      # Take `out` plus `lib` (when present) so the shared objects are always linked.
      libOutputs = p: [ (p.out or p) ] ++ pkgs.lib.optional (p ? lib) p.lib;
      extraList = pkgs.lib.concatMap libOutputs (pkgs.lib.concatLists (pkgs.lib.attrValues extras));
    in
    {
      packages.${system} = {
        default = pkgs.buildEnv {
          name = "nixld-candidate";
          # The configured list gets the same output rule, as NixOS's nix-ld module
          # does; without it glib contributes binaries, not libgobject.
          paths = pkgs.lib.unique (pkgs.lib.concatMap libOutputs configured ++ extraList);
          pathsToLink = [ "/lib" ];
          ignoreCollisions = true;
        };
        # AppImages never see nix-ld: appimage-run enters its own FHS. Its library
        # set grows through `extraPkgs`; put this first on PATH to try it:
        #   PATH=$(nix build ./nixld-candidate#appimage-run --print-out-paths)/bin:$PATH
        # Promote by setting `appimage-run` in config to the same override.
        appimage-run = pkgs.appimage-run.override {
          extraPkgs = p: with p; [
            # revpdf: libepoxy.so.0. gdiagram: libxdot.so.4 (graphviz), then liblzo2.so.2.
            libepoxy graphviz lzo
            # gitcha: wgpu found no backend; give the FHS a Vulkan loader.
            vulkan-loader
            # The nix-ld candidate's GUI stacks, for AppImages that do not bundle them.
            gtk4 libadwaita webkitgtk_4_1 webkitgtk_6_0 libsoup_3 libgbm libgee libgudev
            gst_all_1.gstreamer gst_all_1.gst-plugins-base
          ];
        };
      };
      # Build environment for cargo trials (`apptrack trial-all --cargo`): Rust,
      # pkg-config and the -dev outputs crates commonly probe for (fontconfig was
      # hatchzip-gui's failure), plus the launch-check tools. Binaries built here
      # carry Nix store RUNPATHs and run natively, but only while those paths live.
      devShells.${system}.build = pkgs.mkShell {
        packages = with pkgs; [ cargo rustc pkg-config cmake perl clang grim lswt bubblewrap dbus steam-run-free ];
        buildInputs = with pkgs; [
          fontconfig freetype openssl sqlite zlib bzip2 xz zstd
          glib gtk3 gtk4 libadwaita webkitgtk_4_1 libsoup_3 cairo pango gdk-pixbuf atk
          # openswarm, kestrel: vte4-sys needs VTE for GTK4.
          vte-gtk4
          # kestrel: gstreamer-sys needs the gstreamer pkg-config files.
          gst_all_1.gstreamer gst_all_1.gst-plugins-base gst_all_1.gst-plugins-bad
          alsa-lib libpulseaudio dbus udev libxkbcommon wayland libGL vulkan-loader
          libx11 libxcursor libxrandr libxi libxcb libxext
        ];
        LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
      };
      # The groups, for reporting which extra rescued an app.
      lib.extras = pkgs.lib.mapAttrs (_: ps: map (p: p.name) ps) extras;
    };
}
