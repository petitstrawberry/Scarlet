# Container runtime

`scontainerd` runs OCI bundles as containers, one Scarlet Environment per
container. `scrun` is its command line, after runc:

```sh
scrun spec   [--bundle DIR]            # write a config.json this runtime accepts
scrun run    [--bundle DIR] [--detach] ID
scrun create [--bundle DIR] ID
scrun start  ID
scrun state  ID                        # OCI state, as JSON
scrun kill   ID [SIGNAL]               # default TERM
scrun delete [--force] ID
scrun list
```

A bundle is a directory holding `config.json` and the root filesystem it
names; it may be anywhere the caller can read. The bundle defaults to the
current directory. As with runc, a program named without a slash is looked
up in the `PATH` of `process.env` inside the root filesystem. The container's
process gets `scrun`'s standard streams. When one is a terminal, it is not
the container's controlling terminal: a shell there runs without job
control, as it would under runc with `terminal` false.

With `process.terminal` true, `scrun run` gives the container a terminal of
its own, as runc does in the foreground: it opens a pseudo-terminal, sends
its slave as the container's streams, and copies between the master and its
own terminal, which it puts in raw mode for the run and restores after.
The daemon spawns the process in a new session with that terminal as its
controlling terminal and its group in the foreground
(`SpawnPlacement::NewSessionWithTerminal`), so a shell there has job control
and Ctrl-C, Ctrl-Z and window size changes reach it through the terminal.
A terminal needs the foreground: `--detach` is refused with one, as runc
refuses it without `--console-socket`. The slave belongs to the host's
`/dev/pts`, so the container's own `/dev/pts` does not list it.
`run` waits for it, deletes the container and exits with its status, or 125
if the container could not be started. Meanwhile it passes the hangup,
interrupt, quit and terminate signals it receives to the container's process
group, as runc does in the foreground: Ctrl-C at the terminal stops what the
container runs in front, not `scrun`. `scbox run` does the same.

## How a bundle reaches the daemon

`scrun` reads `config.json` and opens the root filesystem and the source
directory of each bind mount itself. It sends the configuration and those
handles, with its standard streams, over `/tmp/scontainerd.sock`, which only
the daemon's owner may connect to. The daemon never resolves the caller's
paths: it builds the container's View rooted at the directory handle
(`VfsView::rooted_at_directory`, native syscall 538). Holding the handle is
what shows the caller may use that directory.

Building a View needs a writable View, which only init and stemd hold. stemd
starts the daemon through an administrator grant
(`/etc/stemd.d/capabilities/scontainerd.toml`) that hands it a writable View
of an empty directory as handle 3, and nothing else of the filesystem. A
service runs with a grant when its unit names it with
`capability = "<id>"`; its exec line must match the grant's `argv`.

A root filesystem can also be a stack of layer directories, as
[`scbox`](images.md) sends for an image: the request says how many
(`layers`) and their handles come topmost first in place of the root
directory's. The daemon stacks them as an overlay over an empty writable
layer in memory of the container's own (`VfsView::overlay_directories`,
native syscall 540).

The daemon keeps each container's state by ID until it is deleted. A `run`
client that goes away before its container exits takes the container with
it.

## What a container gets

- A View rooted at the bundle's root filesystem, as its Linux root, read-only
  if `root.readonly` asks. Mount points the configuration names are created in
  the root filesystem, as runc does, before it becomes read-only.
- `/dev` holding `null`, `zero`, `full`, `random` and `urandom`, and an empty
  directory for each mount the configuration makes directly beneath `/dev`
  (such as `pts` and `shm`). A `tmpfs` mount on `/dev` itself is satisfied by
  this directory, which the container cannot add files to.
- The process identity of `process.user`, with no authority
  (`Environment::set_identity`, native syscall 1361). The runtime's own
  authority never reaches the container.
- With a `network` namespace, a network domain of its own with only loopback,
  as runc gives. With the annotation `org.scarlet.network: nat` it also gets
  a link to the host: `eth0` is 10.88.N.2/24 with gateway 10.88.N.1, the host
  end `scK`, and when the host has a default interface the daemon enables
  IPv4 forwarding and masquerades the subnet out of it. The rule and the host
  address are removed when the container stops.
- A new session.

## Configuration support

The runtime refuses a configuration it cannot honour rather than running it
with less isolation than it asks for. Fields the specification does not
define for Linux are refused while parsing. Fields that ask for nothing (null,
false, zero or empty) are accepted.

Supported:

- `process`: `args`, `env`, `cwd`, `user.uid`, `user.gid`,
  `user.additionalGids`.
- `root.path`, `root.readonly`.
- `mounts`: `tmpfs` (options `size=`, `mode=`, `uid=`, `gid=`, `ro`, `rw`,
  `nosuid`, `nodev`, `noexec`), `devpts` (`ro`, `rw`, `nosuid`, `nodev`,
  `noexec`, `newinstance`), bind mounts of directories (`bind`, `rbind`,
  `ro`, `rw`, `nosuid`, `nodev`, `noexec`, `private`, `rprivate`; with
  `rbind` the restrictions apply to every submount too), and `proc` at
  `/proc` and `sysfs` at `/sys`, which the Linux ABI provides (options
  `nosuid`, `nodev`, `noexec`, `rw` only: no mount can restrict them).
- `linux.readonlyPaths` outside `/proc` and `/sys`: each existing directory
  is bound read-only onto itself, recursively. Paths the container lacks
  are skipped, as runc does.
- `linux.namespaces`: `mount` (required: every container has a View of its
  own) and `network`, without `path`.
- `annotations`, reported in the state.

Refused for now: `process.terminal`, `capabilities`, `rlimits`,
`noNewPrivileges`, `umask`; `hostname` and `domainname`;
`hooks`; `pid`, `ipc`, `uts`, `user`, `cgroup` and `time` namespaces; every
other `linux` field (`uidMappings`, `devices`, `resources`, `seccomp`,
`maskedPaths`, `sysctl`, ...); `readonlyPaths` under `/proc` or `/sys`;
other mount types such as `mqueue` and `cgroup`; mount options not listed
above; and binding files or making them read-only.

The configuration `runc spec` writes asks for several of these, so it is
refused. `scrun spec` writes one this runtime runs.

## Read-only mounts

A mount with the `VFS_MOUNT_READ_ONLY` restriction refuses every change to
what is stored beneath it: opening a regular file for writing or
truncation, creating, removing, renaming or linking names, and changing
modes, owners, timestamps, extended attributes and ACLs. Device, FIFO and
socket nodes keep working, since they only name endpoints stored elsewhere.
Mounts can still be made beneath one. Restrictions only accumulate:
`VfsView::bind_restricted` (native syscall 539) and
`VfsView::rooted_at_directory` add them to those the source mount has, and
nothing removes one. A file already opened for writing through another
mount stays writable, as on Linux.

## Not yet

- PID, IPC, hostname and user isolation. `/proc` describes the whole system.
- `scrun kill` signals only the container's first process (forwarded
  signals reach its process group); there is no `--all`.
- Resource limits.
- One-container mode, in which a Scarlet instance runs a single bundle and
  exits with its status, for a host-side command line to start one instance
  per container.
