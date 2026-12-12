# scbox for macOS: Linux containers without a VM

This project builds `scbox` for Apple Silicon macOS. It is the hosted Scarlet
kernel as a macOS program, with an image of only what running containers
takes: Base, the CLI utilities and the container runtime (scontainerd, scrun,
scbox). Linux programs in a container run on Scarlet's Linux ABI, on the host
CPU, with no hypervisor.

```sh
nix profile install .#scbox     # or: nix run .#scbox -- run -it alpine sh
scbox pull alpine
scbox run alpine echo hello
scbox run -it alpine sh
```

Only `linux/arm64` images run.

The guest programs are built with the iOS userspace ABI (`nix/abi.nix`): they
leave x18 to the platform and keep segments on 16 KiB pages, as macOS needs.
Programs from images are ordinary Linux binaries, which may use x18; the
hosted runtime rewrites such code, which costs time where it is hot.

## Mac directories

`-v` binds a directory of the Mac into the container, as docker's does:

```sh
scbox run -v ~/src:/src alpine ls /src
scbox run -v ~/data:/data:ro alpine cat /data/config
```

The kernel shows the directory to the guest through hostfs: the guest sees
the shares the host adds, mounted at `/host` in the instance, and never a Mac
path. Reads and writes go straight to the Mac's files, so changes from either
side show at once. Symbolic links are the guest's to follow, so a link never
leads outside the directory. The container is shown as the owner of every
file, changing the owner does nothing, and mode bits and times are the Mac's.

## Page size

Linux programs see 16 KiB pages, the Mac's own, as on a 16 KiB-page Linux
kernel (Asahi Linux, Raspberry Pi 5). Most arm64 programs work with any page
size. A few assume 4 KiB pages, for example those built with a jemalloc whose
page size is fixed at build time; run them with `--page-size 4k`:

```sh
scbox --page-size 4k run IMAGE ...
```

They then run slower, because memory the Mac can protect only in 16 KiB pages
is emulated where it is mapped in 4 KiB pieces.

## The daemon

scbox's commands run in one long-running instance, the daemon, which the
first command starts in the background:

```sh
scbox system start     # start it now (commands start it when needed)
scbox system status
scbox system stop      # stop it and its containers
```

The daemon boots the kernel with scbox-agent as its job and listens on a
Unix socket in its state directory. Each command connects to it and is a
session there: the daemon turns the command into the guest's `scbox ARGS`,
and scbox-agent runs that over a host link, a byte stream between the
daemon and the guest (`/dev/hostlink`), on a pseudo-terminal of this
terminal's size when standard input is a terminal (raw while it runs,
resized with it), and on pipes otherwise, with standard output and error
apart and input from a pipe reaching it with its end. Interrupt, hang-up and
terminate signals sent to scbox reach the command, and `scbox run` passes
them to the container, as docker's does. A command that loses its client is
hung up on.

Since the instance stays up, containers outlive the command that started
them (`run -d`, `ps`, `stop`, `rm`), commands run at the same time, and a
command takes milliseconds rather than a boot: `scbox run alpine true` takes
about 0.06 s once the daemon runs. When a command ends, the root disk is
synced before its status comes back, so what it did survives the daemon
being killed. `system stop`, or SIGTERM, SIGINT or SIGHUP to the daemon,
powers the instance off.

`--page-size` is the daemon's: a command asking for another page size than
the running daemon's is refused; stop the daemon to change it. The kernel's
and services' messages go to `scarlet.log`.

`scbox -- COMMAND [ARG...]` runs any guest command the same way, for example
`scbox -- sh`.

## Docker

The daemon also serves the Docker Engine API, on `docker.sock` beside its
other files, so `docker` and tools built on its API can drive it:

```sh
scbox system start
docker context create scbox \
  --docker "host=unix://$HOME/Library/Application Support/scbox/docker.sock"
docker --context scbox run --rm alpine echo hello
docker context use scbox     # or make it the default
```

`docker run` (with `--rm`, `-d`, `-i`, `-t`, `-e`, `-w`, `--entrypoint`,
`--name` and `-v` with a Mac directory), `ps`, `logs`, `stop`, `kill`, `rm`,
`inspect`, `wait`, `pull`, `images` and `rmi` work. The daemon keeps a table
of the containers made through the API and runs each in the foreground in
the instance, so it has their streams and status: `logs` shows what a
container wrote, up to 4 MiB, while the daemon runs. Images are the guest's,
the same ones `scbox` pulls and lists.

Not yet: building (`docker build`), published ports (`-p`), networks and
named volumes, `exec`, `cp`, and containers that outlive the daemon.

## State

The root disk is kept in `~/Library/Application Support/scbox` (or
`$SCBOX_HOME`), so pulled images stay. It is made from the shipped image on
the first command, by an APFS clone. A disk made from another build of the
image is refused, so a new build never discards pulled images silently.
`scbox system reset` starts over from a new disk; the daemon must be
stopped first.

The daemon holds the disk while it runs; its socket, process ID and log are
beside it. `SCBOX_IMAGES` names another directory with the initramfs and the root
filesystem.

## Not yet

- **Logs of detached containers**: a container started with `run -d` has
  no standard streams yet (`docker logs` has no counterpart), and cannot
  bind a Mac directory with `-v`, since a share lasts as long as the command
  that made it.
- **Named volumes** (`-v NAME:/path`): they need Linux ownership, which a Mac
  directory cannot hold, so they will live on a disk of the guest's.
- **Shared mappings of files in a Mac directory**: a file under a `-v`
  directory can be mapped privately (as loaders and linkers do), not with
  `MAP_SHARED`.
- **Published ports** (`-p`).
