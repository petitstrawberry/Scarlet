s:
[
  (s.bin "scarlet-containers" "scontainerd" "/bin/scontainerd")
  (s.bin "scarlet-containers" "scrun" "/bin/scrun")
  (s.bin "scarlet-containers" "scimage" "/bin/scimage")
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
]
