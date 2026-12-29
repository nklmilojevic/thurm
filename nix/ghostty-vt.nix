# The prebuilt libghostty-vt the Nix package links: ghostty-vt-rs-sys's Ghostty commit and, for
# each system the flake builds, the archive's target and SHA-256 (the crate's prebuilt.rs). CI
# checks that they agree; update them with the crate.
{
  commit = "58deb5fb92503433c9da25047f9e7932b0ef1a2c";
  targets = {
    aarch64-darwin = {
      triple = "aarch64-apple-darwin";
      sha256 = "5c5e0101a60bdedf3ec7ec331fd23da91e6276901aa16f56fd65f20ebc1b358b";
    };
    x86_64-linux = {
      triple = "x86_64-unknown-linux-gnu";
      sha256 = "70ecd3fe163fc0c93d77cbf5de44cf787128c0f41e055551f96b3fcd32691678";
    };
    aarch64-linux = {
      triple = "aarch64-unknown-linux-gnu";
      sha256 = "4662d08fee92b85f86a95879c67794e16798ec0f68b0c28653a49b22c2dbe28c";
    };
  };
}
