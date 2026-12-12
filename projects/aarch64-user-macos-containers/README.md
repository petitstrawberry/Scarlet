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

## How a command runs

Each command boots an instance of its own and exits with the command's
status:

1. `scbox ARGS` boots the kernel with `init.job=` naming `scbox-agent
   --once`, and `init.console=/dev/null`. The kernel gets a host link, a
   byte stream between this process and the guest (`/dev/hostlink`).
2. init hands the job to stemd. stemd starts the services, skipping the
   console login, and waits for a default route (at most 15 seconds).
3. scbox-agent reads the command, the guest's `scbox ARGS`, from the link
   and runs it: on a pseudo-terminal of this terminal's size when standard
   input is a terminal (raw while it runs, resized with it), and on pipes
   otherwise, with standard output and error apart and input from a pipe
   reaching it with its end. Interrupt, hang-up and terminate signals sent
   to scbox reach the command, and `scbox run` passes them to the
   container, as docker's does.
4. When the command exits, scbox-agent exits with its status, stemd powers
   off with it, and the macOS process exits with it. The console is not
   this terminal: what the guest writes there goes to `scarlet.log`.

The instance boots in well under a second: `scbox run alpine true` takes
about 0.3 s, and `scbox pull alpine` about 2.5 s. The kernel's and services'
messages go to `scarlet.log`, not the terminal.

`scbox -- COMMAND [ARG...]` runs any guest command the same way, for example
`scbox -- sh`.

## State

The root disk is kept in `~/Library/Application Support/scbox` (or
`$SCBOX_HOME`), so pulled images stay. It is made from the shipped image on
the first command, by an APFS clone. A disk made from another build of the
image is refused, so a new build never discards pulled images silently.
`scbox system reset` starts over from a new disk.

One command at a time holds the disk; a second one is refused.
`SCBOX_IMAGES` names another directory with the initramfs and the root
filesystem.

## Not yet

- **Containers that outlive a command**: `run --detach`, `ps`, `stop` and
  `rm`, and concurrent commands, need a long-running instance with
  scontainerd that the host CLI talks to. The host side could then also speak
  the Docker Engine API, so `docker` and Compose work. See #684.
- **Named volumes** (`-v NAME:/path`): they need Linux ownership, which a Mac
  directory cannot hold, so they will live on a disk of the guest's.
- **Shared mappings of files in a Mac directory**: a file under a `-v`
  directory can be mapped privately (as loaders and linkers do), not with
  `MAP_SHARED`.
- **Published ports** (`-p`).
