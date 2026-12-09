# WebKit browser, Vulkan probe and Widevine host from the same Myrica release.
# Myrica prebuilts are published for AArch64.
s:
s.only [ "aarch64" ] [
  (s.archive { url = "https://github.com/petitstrawberry/myrica/releases/download/scarlet-24e16498941c1622bbabd179ec1c0fc62d94519b/myrica-aarch64-unknown-scarlet.tar.gz"; sha256 = "47cc499e21c976b3b4f851e92be5be371ec3c294f4da760f8b505695fc7a9c46"; format = "tar-gz"; to = "/"; })
  { kind = "copy"; source = s.here + "/org.scarlet-os.myrica.desktop"; to = "/etc/stemd.d/apps/org.scarlet-os.myrica.desktop"; }
]
