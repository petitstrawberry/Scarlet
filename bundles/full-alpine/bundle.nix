# AArch64 full image using the experimental Alpine Linux view.

s:
[
  s.bundles.desktop
  (s.published "scarlet-bundle-alpine/bundles/rootfs" "/")
  (s.published "scarlet-bundle-alpine/bundles/mozc" "/")
  s.bundles.experimental
  s.bundles.rust-toolchain
  s.bundles.rust-analyzer
]
