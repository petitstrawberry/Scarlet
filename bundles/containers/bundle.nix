s:
[
  (s.bin "scarlet-containers" "scontainerd" "/bin/scontainerd")
  (s.bin "scarlet-containers" "scrun" "/bin/scrun")
  (s.bin "scarlet-containers" "scbox" "/bin/scbox")
  (s.bin "scarlet-containers" "scbox-agent" "/bin/scbox-agent")
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
]
