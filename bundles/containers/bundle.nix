s:
[
  (s.bin "scarlet-std-bin" "scontainerd" "/bin/scontainerd")
  (s.bin "scarlet-std-bin" "scrun" "/bin/scrun")
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
]
