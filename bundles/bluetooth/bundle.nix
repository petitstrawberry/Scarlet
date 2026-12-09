s:
[
  (s.bin "scarlet-bluetooth" "btctl" "/bin/btctl")
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
]
