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
scbox exec -it CONTAINER sh   # in a running container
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

## Volumes

`-v NAME:/path` mounts a named volume, a directory the guest keeps on its
data disk until it is removed. Unlike a Mac directory, it holds Linux owners
and modes, and a detached container can use it.

```sh
scbox run -v data:/data alpine sh -c 'date >> /data/log'
scbox volume ls
scbox volume rm data
```

A volume is made on first use (or by `scbox volume create`). It starts with
what the image has at the path it is mounted on, as docker's does; the
store cannot read full modes, so copied directories and executables get
0755 and other files 0644, and root owns them all, as it owns the image's
files. A volume a container (running or stopped) names cannot be removed.

## Published ports

`-p [IP:]HOST_PORT:CONTAINER_PORT` makes a container's TCP port reachable on
the Mac, as docker's does (all of the Mac's addresses unless an IP is
given):

```sh
scbox run -d -p 8080:80 IMAGE
docker --context scbox run -d -p 8080:80 IMAGE
```

The daemon listens on the Mac's port and relays each connection over the
host link to the container's address in the instance, as docker's userland
proxy does; nothing in the guest's network translates addresses. A port in
use refuses the command. Only TCP is relayed. A detached container's port
stays published until the container stops.

Inside the instance, `scbox -- scbox run -p 8080:80 IMAGE` publishes the
port on the instance's own addresses: scontainerd listens there and relays
to the container for as long as it runs, and `scbox -- scbox ps` lists it.

## How guests run

Linux programs run natively on the Mac's CPU. By default they run on
Hypervisor.framework vCPUs: each program's code runs at EL0 in a VM that
holds no operating system, with its own page tables, and every system call
or fault returns to Scarlet in the scbox process. `scbox` is signed with the
`com.apple.security.hypervisor` entitlement for this. Where the framework is
unavailable, programs run in a worker process per address space instead,
which is several times slower for system calls, faults, `fork` and `exec`.
`SCARLET_HOSTED_BACKEND=hvf` or `=workers` in the daemon's environment
insists on one; the log (`scarlet.log`) says which runs.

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
about 0.06 s once the daemon runs. When a command ends, the disks are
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
`--name`, `-p` and `-v` with a Mac directory or a volume), `exec` (with `-d`,
`-i`, `-t`, `-e` and `-w`), `ps`, `logs`, `stop`, `kill`, `rm`, `inspect`,
`wait`, `pull`, `images`, `rmi` and `volume create`, `ls`, `inspect` and
`rm` work. The daemon keeps a table
of the containers made through the API and runs each in the foreground in
the instance, so it has their streams and status: `logs` shows what a
container wrote, up to 4 MiB, while the daemon runs. Images are the guest's,
the same ones `scbox` pulls and lists.

Not yet: building (`docker build`), networks, `--mount`, anonymous volumes
(an image's `VOLUME`s), `exec -u`
with a user other than root, `cp`, and containers that outlive the daemon.

## State

Two disks are kept in `~/Library/Application Support/scbox` (or
`$SCBOX_HOME`):

- `root.ext2`, the guest's system, made from the shipped image on the first
  command by an APFS clone. A disk made from another build of the image is
  refused; `scbox system reset` starts over from a new one (the daemon must
  be stopped first).
- `data.ext2`, the guest's `/var/lib/scbox`: pulled images and containers'
  files. It is a sparse 64 GiB file made empty on the first command, and
  neither a new build nor `system reset` touches it.

The daemon holds the disks while it runs; its socket, process ID and log are
beside it. `SCBOX_IMAGES` names another directory with the initramfs and the root
filesystem.

## Not yet

- **Programs linked at a fixed address below 4 GiB**: a guest runs at its own
  addresses inside a macOS process, and arm64 macOS keeps the first 4 GiB of
  every process for `__PAGEZERO` (it kills a program with less). Static,
  non-PIE binaries linked there cannot run: `hello-world`, and Go programs
  built as static executables, which Go links at `0x10000`. scbox refuses
  them (`cannot start`; `scarlet.log` says why). Position-independent
  programs, which most distributions build, run. A Hypervisor.framework
  executor, with guest page tables of its own, would lift this (#684).

- **Logs of detached containers**: a container started with `run -d` has
  no standard streams yet (`docker logs` has no counterpart), and cannot
  bind a Mac directory with `-v`, since a share lasts as long as the command
  that made it.
- **Shared mappings of files in a Mac directory**: a file under a `-v`
  directory can be mapped privately (as loaders and linkers do), not with
  `MAP_SHARED`.
- **UDP ports**.
