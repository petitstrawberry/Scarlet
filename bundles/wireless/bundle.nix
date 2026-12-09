s:
[
  # Native wireless management shared by desktop and headless systems.
  (s.bin "scarlet-wpa-supplicant" "wirelessd" "/bin/wirelessd")
  (s.bin "scarlet-wpa-supplicant" "wifictl" "/bin/wifictl")
  (s.bin "scarlet-wpa-supplicant" "wpa-supplicant" "/bin/wpa-supplicant")
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
]
