# Linux/i386 user-mode execution

`rusty_box_linux_user` runs a static ELF32/i386 executable with the x86 interpreter. The adapter supplies an initial process stack, page tables and the `exit`, `read`, and `write` calls through `int $0x80`. It uses the CPU-only owner and requires no firmware, Linux kernel or PC devices. The library is `no_std` with `alloc`.

```rust
use rusty_box_linux_user::{BufferedIo, DispatchBudget, Image, Launch, Stop};

let image = Image::parse(&elf_bytes)?;
let mut process = image.launch(
    Launch { args: &[b"filter"], env: &[b"LANG=C"] },
    BufferedIo::new(b"hello from rusty_box\n"),
)?;
let run = process.run(DispatchBudget::new(50_000))?;
if let Stop::Exited(exit) = run.stop {
    println!("Exit status {}", exit.status);
    println!("{}", String::from_utf8_lossy(process.into_io().stdout()));
}
```

Implement `Io` to provide your own standard streams. Short transfers and errors go back to the program through EAX. A `Stop::Budget` result preserves the process for another `run`. Every other stop or error ends it. Reuse the parsed `Image` to construct another process with fresh state and different input. `ProgramStarted` and `ProgramExited` are ordinary event types that the embedding application can publish to `App::route()` handlers.

## Build and run the two guest executables

From the repository root, use GCC with i386 code generation and a GNU-compatible linker that supports `elf_i386`. The test fixtures link without a C library.

```sh
export RB_USER_FIXTURES="$(mktemp -d)"
sh rusty_box_linux_user/tests/guest/build.sh "$RB_USER_FIXTURES"
printf 'hello from rusty_box\n' > "$RB_USER_FIXTURES/input"
cargo run --locked --release -p rusty_box_linux_user --example run -- \
  "$RB_USER_FIXTURES/compute" "$RB_USER_FIXTURES/filter" "$RB_USER_FIXTURES/input"
```

`compute` checks its argument and environment pointers, reads the auxiliary vector, verifies zero-initialized BSS and checks a computed sum of 34. `filter` reads the supplied input in short chunks, uppercases ASCII letters and writes the result. Both exit with status 0. The Rust example supplies the streams and recovers its non-`Clone` application state after publishing both lifecycle event types.

```sh
cargo test --locked --release -p rusty_box_linux_user
cargo test --locked --release -p rusty_box_linux_user --test programs -- --ignored
cargo test --locked --release -p rusty_box_linux_user --lib measure_user_mode -- --ignored --nocapture
```

The second command exercises the independently compiled programs with partial reads and writes, repeated process construction, and different caller inputs. The third measures the user-mode stages separately and runs an identical guest loop through the CPU-only and user-mode APIs. Both commands use `RB_USER_FIXTURES` from the build above.

## Supported ABI

- Validate little-endian `ELFCLASS32`, `EM_386`, fixed-address `ET_EXEC`, up to 64 program headers, readable nonoverlapping `PT_LOAD` pages, offset/address congruence, and an entry inside executable file bytes. The program header table must be part of a loaded segment. Segment memory is limited to 32 MiB. `PT_INTERP`, `PT_DYNAMIC`, `PT_TLS`, executable stacks and writable/executable segments are refused. Memory outside copied file bytes starts at zero, including BSS. [ELF loader](src/elf.rs)
- Start at the ELF entry with zeroed general-purpose registers except ESP. The 16-byte-aligned initial stack contains `argc`, `argv`, `envp`, and a minimal auxiliary vector with a mapped `AT_PHDR`, `AT_ENTRY`, and `AT_PAGESZ`. No VDSO, TLS or loader entropy is supplied. The stack has 64 KiB of writable, non-executable memory with a guard below it. [Stack builder](src/stack.rs)
- Use normal x86 page checks for unmapped pages, user/supervisor access, writes, and instruction fetch. The host's static region map checks user spans for syscalls and debug reads. It does not implement a second CPU virtual memory engine. Physical loading and host writes go through the existing tracked `CpuEmulator` memory access. [Process memory](src/memory.rs)
- Support Linux i386 `exit(1)`, `read(3)` on fd 0 and `write(4)` on fd 1 or 2. Return the low eight exit-status bits, actual transfer counts, zero at EOF, or negative errno in EAX. A single call offers up to 4 KiB to the host provider. The adapter checks that whole offered span before I/O and returns `EFAULT` for an invalid span. Guest code can retry short transfers with adjusted pointers. The built-in provider has sequential input and bounded, independent output streams. Unsupported syscall numbers return a terminal `UnsupportedSystemCall` result. [I/O contract](src/io.rs)
