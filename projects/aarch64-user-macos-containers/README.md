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

1. `scbox ARGS` boots the kernel with `init.job=`, which holds `scbox ARGS`
   hex-encoded, and `init.console=/dev/null`.
2. init hands the job to stemd. stemd starts the services, skipping the
   console login, and waits for a default route (at most 15 seconds).
3. stemd runs the guest's `scbox ARGS` on the console through `console-job`,
   which gives it the console as its controlling terminal and a foreground
   process group of its own.
4. When it exits, stemd powers off with its status, and the macOS process
   exits with that status.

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
- **Pipes**: the guest's output reaches the host through the console, a
  terminal: without one, lines end in `\r\n`, and standard input from a pipe
  does not reach the container. Standard error is not separate.
- **Host directories** (`-v`) and **published ports** (`-p`).
