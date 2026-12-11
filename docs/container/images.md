# Container images

`scbox` pulls OCI images from registries such as Docker Hub and runs
containers of them, as docker does. Pulling happens inside Scarlet, so it
works the same on the QEMU VM and on user-mode Scarlet.

```sh
scbox pull IMAGE
scbox images
scbox rmi IMAGE                       # and the blobs and layers no image uses
scbox run [--detach] [-it] [--name ID] IMAGE [COMMAND [ARG...]]
scbox ps
scbox stop ID                         # TERM
scbox rm [--force] ID
```

It is a client of [scontainerd](runtime.md), as `scrun` is: docker's place
to `scrun`'s runc. scrun runs OCI bundles; scbox runs images, whose root is a
stack of layers a bundle cannot name, so it hands the daemon the layers
itself.

`IMAGE` is read as Docker reads it: `debian`, `debian:bookworm`,
`ghcr.io/owner/app:tag`, or a reference pinned with `@sha256:...`. Docker
Hub's single-name repositories are under `library/`. `run` pulls an image it
does not have, then runs it as `scrun run` runs a bundle: it waits for the
container's process and exits with its status, or 125 if the container could
not be started. With `-t` (`-it`, as with docker) the container gets a terminal of its own
(see [the runtime](runtime.md)). With `--detach` it prints the container's ID; `scbox ps`, `stop` and `rm`
(or `scrun state`, `kill` and `delete`) work on it as on any container.

## Pulling

`scbox` speaks the registry API (v2) over HTTPS and asks for a pull token
when the registry challenges it. From an index it takes the `linux` image for
the architecture it runs on (`arm64`, variant `v8`, on AArch64). Every
manifest and blob is checked against its digest as it arrives, and each layer
again against its uncompressed digest (`diff_id`) as it is unpacked. Layers
compressed with gzip, or not at all, are supported; zstd is not yet.

## The store

```text
/var/lib/scbox/blobs/sha256/<hex>   manifests, configurations, layer archives
/var/lib/scbox/layers/v1/<hex>      unpacked layers, by uncompressed digest
/var/lib/scbox/containers/<id>/     each container's own files, its top layer
/var/lib/scbox/tmp/                 work in progress
/var/lib/scbox/images.json          reference -> manifest and configuration
```

A layer is unpacked once, into a directory of its own, and shared by every
image that uses it. A blob or layer appears under its digest only once it is
complete and checked. The archives are kept, so layers can be unpacked again
when the unpacked format (`v1`) changes.

Unpacking keeps directories, files, symbolic links, hard links, permission
bits and file times. Whiteouts (`.wh.<name>`) and opaque markers
(`.wh..wh..opq`) are kept as the files they are in the archive: OverlayFS
reads them as OCI defines them. Paths leaving the layer and entries reached
through a symbolic link the layer made are refused. Not kept yet:

- Owners: Scarlet has no native call to set them, so every file belongs to
  whoever pulled.
- Set-user-ID, set-group-ID and sticky bits: the native mode call takes
  permission bits only.
- Device nodes and FIFOs, which are left out and counted.

## Running

`run` opens the image's layer directories and hands them to scontainerd,
topmost first, in place of a bundle's root filesystem (`layers` in the
creation request). Over them goes a layer of the container's own holding
`/etc/resolv.conf`, a copy of the host's, and `/etc/hosts`, as Docker gives
a container; it is removed once the container is gone. The daemon stacks the
layers as an overlay over an empty writable layer in memory
(`VfsView::overlay_directories`, native syscall 540), so containers of one
image share its layers and what a container writes goes away with it. A
program starting `#!`, such as an image's `docker-entrypoint.sh`, is run
through its interpreter.

The runtime configuration comes from the image's: `Entrypoint` followed by
`Cmd` (or the command given), `Env` over a default `PATH` and `TERM`, and
`WorkingDir`. The container gets a network of its own with a link to the
host's (`org.scarlet.network: nat`), and the mounts `scrun spec` writes.

## Not yet

- Images that run as another user (`User`): changing ids inside a container
  needs user namespaces, so they are refused.
- Publishing ports: a container is reachable only from inside Scarlet.
- Logging in to registries, and pushing.
- zstd layers.
