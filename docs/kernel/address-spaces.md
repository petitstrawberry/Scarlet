# Address spaces

An `AddressSpace` is a kernel object: a set of mappings that belongs to no task.
A thread runs code in it with a synchronous call. `AddressSpaceEnter` continues
the calling thread at user level in that address space, and the exception that
ends the stay is the result of the call.

The object has no threads, no CPUs and no registers. Each of these has its own
place:

| What | Where it is |
| --- | --- |
| Execution | The calling thread, with its identity, priority, affinity and CPU time |
| Registers | A `ThreadState` in the caller's memory, read on entry and written on return |
| Mappings | The `AddressSpace` object |
| Memory | The shared memory objects that are mapped |
| Authority | The handles: one to the address space, and one to each memory object at the time it is mapped |

A caller can therefore switch between any number of register sets, and any
number of threads can be in one address space at the same time.

## System calls

| Call | Number | Effect |
| --- | --- | --- |
| `AddressSpaceCreate()` | 1110 | Returns a handle to an empty address space |
| `AddressSpaceMap(space, mappings, count)` | 1111 | Maps parts of shared memory objects, replacing what the ranges held |
| `AddressSpaceUnmap(space, address, length)` | 1112 | Takes a range out |
| `AddressSpaceEnter(space, state)` | 1113 | Runs the calling thread there until it leaves |
| `AddressSpaceLeave(thread)` | 1114 | Makes a thread of the calling process leave |

All return `usize::MAX` on failure; apart from `AddressSpaceCreate`, they return
0 on success. The [ABI crate](../../user/lib/scarlet-abi/src/address_space.rs)
defines the structures and constants, and the
[implementation](../../kernel/src/address_space.rs) is one kernel module.

## Mappings

An `AddressSpaceMapping` names a shared memory object, a range in it, an address
and permissions. Address, length and offset are page-aligned, and the
permissions cannot exceed those of the object. A hosted kernel refuses a mapping
that is both writable and executable. One call takes up to 1024 mappings.
If it fails, any of them can be in place.

- An address space lives as long as a handle to it exists or a thread is inside.
- A mapping keeps its memory alive, also after the handle to it is closed.
- It keeps the size it was made with, even where the object goes on or grows.
- Once `AddressSpaceUnmap` has returned, no thread inside can use what the range
  mapped.
- An address space starts empty, and nothing of the caller's own is visible in
  it. Memory is shared by mapping the same object on both sides.

A caller that changes code already mapped as executable has to make the
instruction cache see it, as it would for code of its own.

## Running and leaving

The thread stays the same thread. It is scheduled, preempted and interrupted as
at any other time, and none of that ends the call. The kernel also resolves
faults that the mappings allow. The thread leaves in two cases, which
`ThreadState::reason` tells apart:

- `LEAVE_TRAP`: it took any other synchronous exception. `syndrome` and `address`
  hold ESR_EL1 and FAR_EL1 as the hardware reported them.
- `LEAVE_REQUESTED`: `AddressSpaceLeave` was called for it, or an event is
  waiting that it can only handle in its own address space. This can also happen
  without either, so a caller checks its own conditions and enters again.

A system call instruction is an exception like any other. The kernel does not
carry it out; the caller decides what it means. No code inside can therefore
make a system call of the kernel, `AddressSpaceEnter` included.

A request to leave is kept until it ends a stay. If it comes before the thread
has entered, the next stay ends at once, so a caller needs no lock between
checking for work and entering. The request names one thread, by the ID that
`Getpid` returns in it. Others in the same address space stay.

`AddressSpaceEnter` fails without entering if the handle is not an address space
or the state cannot be read. It also fails if the state cannot be written on
return, and the registers are then lost.

## Trust

Code inside reaches the memory that was mapped and nothing else. It can still
choose much of what the caller gets back, and this is for the caller to check:

- All registers are the code's. So is the immediate of a system call or
  breakpoint in `syndrome`, and the address of a fault.
- Memory mapped writable can change while the caller reads it, if another thread
  is inside. Copy a value before checking it.
- Code can run forever without an exception. A caller that needs a limit has
  another thread call `AddressSpaceLeave`.

The separation is that of page tables. The kernel takes no measures against side
channels, such as timing or shared caches, when a thread enters or leaves.

## Availability

| Kernel | Address spaces |
| --- | --- |
| Bare-metal AArch64 | Yes |
| Hosted on Scarlet | Yes, using the address spaces of its host |
| Hosted on macOS | Only with Hypervisor.framework |
| Hosted on Linux or iOS | No |
| RISC-V, unikernel | No |

Where there are none, `AddressSpaceCreate` fails. The object needs no
virtualization extension on bare metal. A virtual machine, which runs a whole
system with its kernel, is the business of the
[hypervisor](../hypervisor/README.md).

`address-space-test` checks the behavior described here and measures what a
round trip costs ([source](../../user/std-bin/src/address_space_test.rs)).

## Users

[User-mode Scarlet on Scarlet](../architecture/user-mode-kernel.md#scarlet-as-the-host)
runs its user tasks this way.
