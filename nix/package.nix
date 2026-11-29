{
  dav1d,
  dejavu_fonts,
  imagemagick,
  lcms2,
  lib,
  libheif,
  libjpeg,
  libjxl,
  libraw,
  libtiff,
  libwebp,
  libxkbcommon,
  pkg-config,
  rustPlatform,
}:
rustPlatform.buildRustPackage {
  pname = "perch";
  version = "0.2.0";
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../build.rs
      ../src
      ../LICENSE
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;
  strictDeps = true;
  stripAllList = ["bin"];
  doCheck = false;
  nativeBuildInputs = [pkg-config rustPlatform.bindgenHook];
  buildInputs = [
    dav1d
    imagemagick
    lcms2
    libheif
    libjpeg
    libjxl
    libraw
    libtiff
    libwebp
    libxkbcommon
  ];
  PERCH_FALLBACK_FONT = "${dejavu_fonts.minimal}/share/fonts/truetype/DejaVuSans.ttf";
  postInstall = ''
    install -Dm644 LICENSE "$out/share/licenses/perch/LICENSE"
  '';
  meta = {
    description = "Tiny native Wayland image pinning daemon";
    homepage = "https://github.com/greyxp1/perch";
    license = lib.licenses.mit;
    mainProgram = "perch";
    platforms = lib.platforms.linux;
  };
}
