# Untracked files

The default of the flake input `local`: the files of a checkout that git does
not track, which a flake's source leaves out. This one holds none.

Override the input with a directory laid out the same way to install yours:

| Path  | Installed                                   |
|-------|---------------------------------------------|
| `fs/` | Over the root filesystem, by the experimental bundle |

`bundles/experimental` is such a directory, with its untracked `fs`:

```sh
nix run --override-input local path:$PWD/bundles/experimental \
  .#new-disk-aarch64-limine-full -- aarch64-limine-full.qcow2
```
