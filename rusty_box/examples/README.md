# x86 examples

[All runnable examples including Arm](../../examples/README.md) · [Boot a PC](boot.md) · [Device events](../../docs/events.md)

## Run code with your own RAM

[borrowed_memory.rs](borrowed_memory.rs) uses `MemorySession` to borrow the CPU and storage exclusively.
End the session to access the original bytes or replace the map. A new session clears decoded code and translations.

- `DirectMemory` accepts 1–16 nonempty regions in ascending physical address order. Use disjoint whole 4 KiB guest pages and one `u32` code stamp per page. Host slices need no special alignment. Check `DirectMemory::MAX_REGION_LEN`. ROM supports fetch and ignores guest writes.
- `with_indirect_ram` adds one disjoint range. Its provider must support infallible data access and satisfy `Send + Sync`. Keep code in direct storage. [Compare providers](../../examples/execution_workflows/README.md#lend-custom-ram-to-the-x86-interpreter)
- Use `memory().write_phys` for host edits so modified code gets refetched. A checked host transfer must fit one backing. After editing page tables call `invalidate_translations()` before resuming.
- A checked host read can fail where a guest data read sees open bus. Unavailable fetch can cause a host exit. Guest page faults follow architectural exception delivery.

## Resume a CPU session

[owned_memory.rs](owned_memory.rs) services port output once and continues to `hlt`.
Check [`SessionStop`](../src/cpu/memory_session/control.rs) after each step or run.
The budget counts engine work. Repeated string operations and exception restarts can change the number of instructions retired.

| Stop | Next action |
| --- | --- |
| `Budget` | Inspect results or supply another budget. |
| `Breakpoint` or `Observer` | Adjust the breakpoint or hook before resuming. |
| `Inactive` | Check the activity. A halted CPU needs a wakeup or reset. |
| `Exit(error)` | Check the error. For supported scalar port I/O, use `service_scalar_io` to finish the operation once. |
| `Yielded` | Check progress before trying again. |

For a PC with devices, [hardware_topology.rs](hardware_topology.rs) shows how a committed store can request a stop and how to resume at the next instruction.
