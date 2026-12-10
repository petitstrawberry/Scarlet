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
current directory. The container's process gets `scrun`'s standard streams.
`run` waits for it, deletes the container and exits with its status, or 125
if the container could not be started.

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

The daemon keeps each container's state by ID until it is deleted. A `run`
client that goes away before its container exits takes the container with
it.

## What a container gets

- A View rooted at the bundle's root filesystem, as its Linux root. Mount
  points the configuration names are created in the root filesystem, as runc
  does.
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
- `root.path`.
- `mounts`: `tmpfs` (options `size=`, `mode=`, `uid=`, `gid=`, `nosuid`,
  `nodev`, `noexec`, `rw`), `devpts` (`nosuid`, `nodev`, `noexec`,
  `newinstance`), bind mounts of directories (`bind`, `rbind`, `rw`,
  `private`, `rprivate`), and `proc` at `/proc` and `sysfs` at `/sys`, which
  the Linux ABI provides.
- `linux.namespaces`: `mount` (required: every container has a View of its
  own) and `network`, without `path`.
- `annotations`, reported in the state.

Refused for now: `process.terminal`, `capabilities`, `rlimits`,
`noNewPrivileges`, `umask`; `root.readonly`; `hostname` and `domainname`;
`hooks`; `pid`, `ipc`, `uts`, `user`, `cgroup` and `time` namespaces; every
other `linux` field (`uidMappings`, `devices`, `resources`, `seccomp`,
`maskedPaths`, `readonlyPaths`, `sysctl`, ...); other mount types such as
`mqueue` and `cgroup`; mount options not listed above; and binding files.

The configuration `runc spec` writes asks for several of these, so it is
refused. `scrun spec` writes one this runtime runs.

## Not yet

- PID, IPC, hostname and user isolation. `/proc` describes the whole system.
- A terminal of the container's own.
- Read-only roots and mounts.
- `kill` signals only the container's first process.
- Resource limits.
- One-container mode, in which a Scarlet instance runs a single bundle and
  exits with its status, for a host-side command line to start one instance
  per container.
