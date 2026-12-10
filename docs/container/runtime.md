# Container runtime

`scontainerd` runs Linux programs in containers, one Scarlet Environment per
container. `scrun` is its client.

```sh
scrun [--net] [--cwd DIR] [-e KEY=VALUE]... IMAGE PROGRAM [ARG]...
```

IMAGE is a directory of `/var/lib/containers` holding a Linux root
filesystem. The program runs with `scrun`'s standard streams, and `scrun`
exits with its status, or 125 if the container could not be started.

## Authority

Building a root View needs a writable View of its source, which only init and
stemd hold. stemd starts the daemon through an administrator grant
(`/etc/stemd.d/capabilities/scontainerd.toml`) that hands it a View of the
store as handle 3, and nothing else of the filesystem. A service runs with a
grant when its unit names it with `capability = "<id>"`; its exec line must
match the grant's `argv`.

`scrun` passes its stdin, stdout and stderr handles to the daemon over
`/tmp/scontainerd.sock`, which only the daemon's owner may connect to. The
daemon answers once the container's first process exits. If `scrun` goes away
first, the daemon kills that process.

## What a container gets

- A View rooted at the image, as its Linux root, with the host's `/dev` and
  `/dev/pts` bound in and a private tmpfs at `/tmp`.
- With `--net`, a network domain of its own linked to the host by a veth
  pair: `eth0` is 10.88.N.2/24 with gateway 10.88.N.1, the host end `scK`.
  When the host has a default interface, the daemon enables IPv4 forwarding
  and masquerades the subnet out of it. The rule and the host address are
  removed when the container exits.
- A new session.

The Environment's network is configured from outside with
`Environment::configure_ipv4` (native syscall 1360).

## Not yet

PID, hostname, IPC and user isolation; a terminal of its own (programs share
the client's terminal without job control); image import; resource limits;
and a way to list or stop running containers.
