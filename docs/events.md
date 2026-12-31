# Handle device writes while the guest runs

[1. Run code](README.md) → **2. Handle device writes** → [3. Connect Arm boards](aarch64-composable-machines.md)

Build a virtual LED with one brightness register. The guest controls the LED by writing
a byte to address `0x90000`. This is **memory-mapped I/O** (MMIO). The board recognizes
the address and calls a Rust method on the device instead of storing the byte in RAM.

## Follow one write

```text
Guest CPU                 LED                    Application
store 25 at 0x90000  →    save 25           →    show(BrightnessSet(25), …)
store 80 at 0x90000  →    save 80           →    show(BrightnessSet(80), …)
load from 0x90000    ←    return 80
```

The LED remembers its brightness. The application remembers how many writes it saw.
The CPU continues after each handler returns. No breakpoint, polling loop or second run is needed.

## Register handlers

Define the event as an ordinary Rust type. A function's first argument tells `route` which
event to match. The second argument here borrows the app's counter for one invocation.

```rust
struct BrightnessSet(u8);

fn show(&BrightnessSet(level): &BrightnessSet, writes: &mut u32) {
    *writes += 1;
    println!("Write {writes} set brightness to {level}");
}
```

1. `.route(show)` stores the function. You can register more handlers before creating state.
2. `.with_state(0)` moves the initial counter into the app. A struct that doesn't implement `Clone` works too.
3. `.with_events(app)` connects that app to one device. Each `Some(BrightnessSet(value))` returned by the device delivers one notification. `None` skips delivery.

## Run it

Use the dependency from [the first program](README.md#create-the-project) for your chosen
architecture. Expand one listing, replace `src/main.rs` and run `cargo run`.

### x86 PC

Use `Emulator` for the PC device bus. `MmioWindow::registers` takes an LED and two
ordinary methods. `install` maps one 4 KiB page. The address `0x90000` arrives as
offset zero, and `0x90001` would arrive as offset one. This model accepts only a
single byte at offset zero. No device trait is needed.

Use `App::new()` for handlers like `show`. If a handler can fail, use
`App::fallible()` and return a `Result<ExecutionRequest, SubscriberError>`.
The installed model and handlers must be `Send + 'static` because the PC owns them.

<details>
<summary>Complete x86 program</summary>

```rust
use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::CpuSetupMode;
use rusty_box::cpu::instrumentation::EmuStopReason;
use rusty_box::cpu::registers::{EAX, EDI};
use rusty_box::emulator::hardware::{MmioWindow, MmioWrite, WindowOffset};
use rusty_box::events::App;
use rusty_box::{Emulator, EmulatorConfig};

const LED: u32 = 0x90000;

// The device keeps the last brightness. The app counts writes separately.
struct Led(u8);
struct BrightnessSet(u8);

fn show(&BrightnessSet(level): &BrightnessSet, writes: &mut u32) {
    *writes += 1;
    println!("Write {writes} set brightness to {level}");
}

impl Led {
    // The PC maps a whole page. Only the first byte belongs to our LED.
    fn read(&mut self, offset: WindowOffset, len: usize) -> u64 {
        match (offset.get(), len) {
            (0, 1) => u64::from(self.0),
            _ => 0,
        }
    }

    fn write(&mut self, access: MmioWrite) -> Option<BrightnessSet> {
        if access.offset.get() != 0 || access.len != 1 {
            return None;
        }
        self.0 = access.value as u8;
        Some(BrightnessSet(self.0))
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut pc = Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatProtected32)?;
    let app = App::new().route(show).with_state(0);

    // Loads and stores at LED now call our device's read and write methods.
    MmioWindow::registers(Led(0), Led::read, Led::write)
        .with_events(app)
        .install(&mut pc, BxPhyAddress::new(LED.into()))?;

    let code = [
        0xC6, 0x07, 25, // mov byte [edi], 25
        0xC6, 0x07, 80, // mov byte [edi], 80
        0x0F, 0xB6, 0x07, // movzx eax, byte [edi]
    ];
    pc.regs().write(EDI, LED);
    pc.mem_write(BxPhyAddress::new(0x10000), &code)?;
    let stop = pc.emu_start(0x10000, None, None, Some(3))?;
    if stop != EmuStopReason::CountExhausted {
        return Err(format!("Unexpected stop: {stop:?}").into());
    }
    println!("Guest read {}", pc.regs().read(EAX));
    Ok(())
}
```

</details>

### Arm custom board

`MappedDevice::registers` takes the address range, access width, device and three
ordinary methods. The board checks that each access touches exactly one byte at
the LED address. The reset method turns the LED off when the host resets the
machine. The app keeps its count across resets.

This board takes an infallible app, so start with `App::new()`. Pass the mapped
device as the third argument of `AddressSpace::new` where the first lesson used `()`.

<details>
<summary>Complete AArch64 program</summary>

```rust
use rusty_box_aarch64::board::address_space::{
    AddressRange, AddressSpace, MappedDevice, MmioWrite, Ram, WindowOffset,
};
use rusty_box_aarch64::events::App;
use rusty_box_aarch64::{
    Aarch64Machine, AccessWidth, ClockHz, Cpu, CpuConfig, CpuModel, NoEl2, PhysAddr, Reg,
    RunBudget, StopReason,
};

const LED: u64 = 0x90000;

// The device keeps the last brightness. The app counts writes separately.
struct Led(u8);
struct BrightnessSet(u8);

fn show(&BrightnessSet(level): &BrightnessSet, writes: &mut u32) {
    *writes += 1;
    println!("Write {writes} set brightness to {level}");
}

// The board accepts exactly one byte at LED.
impl Led {
    fn read(&mut self, _: WindowOffset, _: usize) -> u64 {
        u64::from(self.0)
    }

    fn write(&mut self, access: MmioWrite) -> Option<BrightnessSet> {
        self.0 = access.value as u8;
        Some(BrightnessSet(self.0))
    }

    fn reset(&mut self) {
        self.0 = 0;
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::new().route(show).with_state(0);
    let address = AddressRange::new(PhysAddr::new(LED), 1)?;
    let led = MappedDevice::registers(
        address,
        AccessWidth::Byte,
        Led(0),
        Led::read,
        Led::write,
        Led::reset,
    )?
    .with_events(app);

    let code = [
        0x5280_0320u32, // mov w0, #25
        0x3900_0020,    // strb w0, [x1]
        0x5280_0A00,    // mov w0, #80
        0x3900_0020,    // strb w0, [x1]
        0x3940_0022,    // ldrb w2, [x1]
    ];
    let mut bytes = [0; 4096];
    for (slot, word) in bytes.chunks_exact_mut(4).zip(code) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    let ram = Ram::new(PhysAddr::new(0), &mut bytes)?;
    let board = AddressSpace::new(ram, None, led).map_err(|error| error.reason)?;
    let config = CpuConfig {
        ips: ClockHz::new(1_000_000).ok_or("invalid tick rate")?,
        reset_pc: 0, // Start at the first instruction in RAM.
    };
    // This guest needs no hypervisor, so leave exception level 2 disabled.
    let cpu = Cpu::<NoEl2>::new(CpuModel::CortexA57, config);
    let mut machine = Aarch64Machine::new(cpu, board);
    machine.reg_write(Reg::X1, LED);
    let run = machine.step(RunBudget::Instructions(rusty_box_aarch64::InstructionCount::new(code.len() as u64)))?;
    if run.stop != StopReason::BudgetExhausted {
        return Err(format!("Unexpected stop: {:?}", run.stop).into());
    }
    println!("Guest read {}", machine.reg_read(Reg::X2));
    Ok(())
}
```

</details>

### Read the result

```text
Write 1 set brightness to 25
Write 2 set brightness to 80
Guest read 80
```

The first two lines come from `show` during execution. After execution the host prints
the guest's load result from `EAX` on x86 or `X2` on Arm.

**Try it.** Replace `Some(BrightnessSet(self.0))` with `None`. Both notifications
disappear. The last line still says `Guest read 80` because the device saved the value.

## Add a second handler

Restore the notifications. Add this function and insert `.route(warn)` immediately
after `.route(show)`. The new line appears after the second write and before the guest read.

```rust
fn warn(&BrightnessSet(level): &BrightnessSet) {
    if level >= 75 {
        println!("High brightness");
    }
}
```

Matching handlers run synchronously in registration order. Each handler that asks
for `&mut State` gets a fresh exclusive borrow. Use `.with_state(())` if no handler
needs state. If you own a `ReadyApp` you can read `state()` or recover it with
`into_state()`. In these programs the mapping owns the app after `with_events`.

## Extract data on demand

An **extractor** prepares a value when a matching handler asks for it. For example,
a handler might want a calibrated brightness reading. The event can cache that
reading so two handlers share one conversion. The cache lasts for one write.

<details>
<summary>Try a lazy extractor in the Arm program</summary>

In the Arm listing, replace `struct BrightnessSet(u8);` with these definitions.
The conversion maps the byte range 0–255 to a percentage.

```rust
use std::cell::OnceCell;
use std::convert::Infallible;
use rusty_box_aarch64::events::FromEvent;

struct BrightnessSet(u8, OnceCell<Percent>);
struct Percent(u16);

impl FromEvent<BrightnessSet> for Percent {
    type Error = Infallible;

    fn from_event<'a>(
        event: &'a BrightnessSet,
        _: &'a mut (),
    ) -> Result<&'a Self, Self::Error> {
        Ok(event.1.get_or_init(|| {
            println!("Converting {}", event.0);
            Percent(u16::from(event.0) * 100 / 255)
        }))
    }
}

fn display(_: &BrightnessSet, &Percent(value): &Percent, _: &mut u32) {
    println!("Panel shows {value}%");
}

fn log(_: &BrightnessSet, &Percent(value): &Percent, writes: &mut u32) {
    println!("Write {writes} logged at {value}%");
}
```

- In `write`, return `Some(BrightnessSet(self.0, OnceCell::new()))`.
- In `show` (and `warn` if you kept it), change `BrightnessSet(level)` to `BrightnessSet(level, _)`.
- Change the app to `App::new().route(show).route(display).route(log).with_state(0)`.

`display` accepts the app's `&mut u32` as `_` because it only needs the percentage.
Both handlers use the extractor that borrows from the event alone. This leaves
the counter available to `log`.

You should see one `Converting` line per write. The panel shows `9%` and then
`31%`. The router calls the extractor twice per write, but `OnceCell` computes
the value only on the first call. Remove both extra routes to skip the conversion.

</details>

| Arguments after `&Event` | What to implement |
| --- | --- |
| Nothing or `&mut State` | An ordinary function or closure |
| `&Value` | `FromEvent<Event, State>` on `Value`. It may borrow the event or state. |
| `&Value, &mut State` | `FromEvent<Event>` on `Value`. It receives `&mut ()` so the handler can borrow the real state exclusively. |

A handler accepts one extractor. A reference into state cannot coexist with an
exclusive borrow of that state. Use separate handlers if you need both operations.

## Stops and errors

A handler can return `()`, an `ExecutionRequest` or a compatible `Result`.
A stop request lets later handlers finish. The publisher decides when execution returns.
The first handler or extractor error skips remaining handlers and takes precedence
over a pending stop. Completed device writes and state changes remain committed.

Use `App` for events with a `'static` type. The event value itself lives only as long
as the publisher needs it. Use `Subscriptions` for events carrying short-lived borrows
or a handler that needs a capability such as a device's interrupt line.

## Reuse a device on both architectures

The [printer](../examples/portable_printer/src/main.rs) uses the same read and write
methods and the same handler on both machines. Each guest copies `Hello\n` from RAM
to offset 0. The handler prints the line as soon as the newline arrives. The guest
then reads the count at offset 1 into `EAX` on x86 or `X2` on Arm.

```sh
cargo run --locked -p rusty_box_portable_printer
```

```text
Printed Hello
x86 guest counted 6 bytes
Printed Hello
Arm guest counted 6 bytes
```

Implement `RegisterBlock` for a device with fixed-width registers. The printer
declares two `U8` registers and implements `read`, `write` and `reset`. The board
checks the width and alignment before calling it. Offsets count bytes.

| Board | Mount | Unsupported access |
| --- | --- | --- |
| x86 PC | `MmioWindow::from_block(printer)` | Reads return zero and writes are ignored, including page padding |
| Arm | `MappedDevice::from_block(base, printer)` | The bus reports an unmapped access |

Both mounts accept `.with_events(app)`. Each machine owns its printer and line
buffer. Hardware reset resets the printer and keeps its subscribers. A PC
software reset leaves the printer alone. Use `IrqMmioModel` when the device
needs to drive an interrupt line.

**Try it.** Change `MESSAGE` to `b"Hi!\n"`. Both counts become four. Remove the
newline and each guest counts three bytes, but the handler keeps the unfinished
line in its buffer.

[Examples with DMA and CPU hooks](../examples/README.md#x86) · [Handle Linux serial reports](../examples/execution_workflows/README.md#handle-reports-during-execution)
