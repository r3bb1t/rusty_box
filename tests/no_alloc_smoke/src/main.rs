#![no_std]
#![no_main]

use core::mem::MaybeUninit;
use core::panic::PanicInfo;
mod disks;

use rusty_box::config::BxPhyAddress;
use rusty_box::cpu::BxCpuC;
use rusty_box::cpu::memory_session::{EntryMode, MemorySession, SessionRun};
use rusty_box::cpu::registers::AX;
use rusty_box::emulator::hardware::{
    EventEndpoint, InterruptOutput, IrqMmioModel, IrqWindow, IsaIrq, MmioBusAttachRefusal,
    MmioWindow, MmioWrite, PcAttachment, PcDevice, PcDeviceAttachError, RegisterWindow,
    SubscriberError, Subscriptions, WindowOffset, WindowPair,
};
use rusty_box::memory::direct::{DirectMemory, DirectRegion};
use rusty_box::memory::indirect::{IndirectRam, IndirectRamRange};
use rusty_box::memory::mapped::RegionKind;
use rusty_box::memory::mmio::{MmioAttachError, MmioDevice};

fn consume<T>(_value: T) {}

struct StackRam([u8; 4096]);

impl IndirectRam for StackRam {
    fn read(&mut self, offset: u64, out: &mut [u8]) {
        let start = offset as usize;
        out.copy_from_slice(&self.0[start..start + out.len()]);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let start = offset as usize;
        self.0[start..start + data.len()].copy_from_slice(data);
    }
}

// This target checks that both the public map and its execution entry point
// compile with allocation disabled. The host selects and places the CPU.
fn execute(cpu: &mut BxCpuC) -> rusty_box::Result<SessionRun> {
    let mut code = [0; 4096];
    let mut stack = [0; 4096];
    let mut code_stamps = [0];
    let mut stack_stamps = [0];
    let mut regions = [
        DirectRegion {
            guest_start: BxPhyAddress::new(0x1000),
            bytes: &mut code,
            stamps: &mut code_stamps,
            kind: RegionKind::Ram,
        },
        DirectRegion {
            guest_start: BxPhyAddress::new(0x3000),
            bytes: &mut stack,
            stamps: &mut stack_stamps,
            kind: RegionKind::Ram,
        },
    ];
    let mut memory = DirectMemory::new(&mut regions).unwrap();
    let mut independent = StackRam([0; 4096]);
    let range = IndirectRamRange {
        start: BxPhyAddress::new(0x2000),
        len: 4096,
    };
    let loan = memory
        .loan()
        .with_indirect_ram(range, &mut independent)
        .unwrap();
    let mut session = MemorySession::new(cpu, loan);
    session.reset_at(EntryMode::Real16, 0x1000, 0x3FF0)?;
    session.regs().write(AX, 0x42);
    session
        .memory()
        .write_phys(BxPhyAddress::new(0x1000), &[0xA0, 0x00, 0x20])?; // mov al,[0x2000]
    session.write_ram(BxPhyAddress::new(0x2000), &[0x12])?;
    let mut opcode = [0];
    session
        .memory()
        .read_phys(BxPhyAddress::new(0x1000), &mut opcode)?;
    Ok(session.step())
}

fn attach(
    machine: &mut rusty_box::Emulator,
    device: &'static mut dyn MmioDevice,
) -> Result<(), MmioAttachError> {
    machine.attach_mmio_device(BxPhyAddress::new(0x90000), device)
}

struct Pulse;

impl IrqMmioModel for Pulse {
    type Events = Option<()>;

    fn read(&mut self, _: WindowOffset, _: usize) -> u64 {
        0
    }

    fn write(&mut self, _: MmioWrite, irq: &mut impl InterruptOutput) -> Self::Events {
        irq.set_level(true);
        Some(())
    }
}

fn attach_composed(
    machine: &mut rusty_box::Emulator,
    storage: &'static mut MaybeUninit<EventEndpoint<Pulse>>,
) -> Result<(), PcDeviceAttachError> {
    let (page, line, endpoint) =
        PcAttachment::with_model(BxPhyAddress::new(0x91000), IsaIrq::new(5).unwrap(), Pulse)
            .into_parts();
    machine.attach_composed_mmio(page, line, PcDevice::Borrowed(storage.write(endpoint)))
}

fn read_byte(state: &mut u8, _: WindowOffset, _: usize) -> u64 {
    u64::from(*state)
}

fn write_byte(state: &mut u8, access: MmioWrite) -> Option<()> {
    *state = access.value as u8;
    None
}

type Register = RegisterWindow<
    u8,
    fn(&mut u8, WindowOffset, usize) -> u64,
    fn(&mut u8, MmioWrite) -> Option<()>,
    Subscriptions<(), SubscriberError>,
>;
type Bus = MmioWindow<WindowPair<Register, IrqWindow<EventEndpoint<Pulse>>>>;

fn attach_bus(
    machine: &mut rusty_box::Emulator,
    storage: &'static mut MaybeUninit<Bus>,
) -> Result<(), MmioBusAttachRefusal> {
    let register: MmioWindow<Register> = MmioWindow::registers(0, read_byte, write_byte);
    let irq = MmioWindow::with_model(IsaIrq::new(5).unwrap(), Pulse);
    let bus = register.then(irq).unwrap();
    storage
        .write(bus)
        .install_borrowed(machine, BxPhyAddress::new(0x90000))
        .map_err(|error| error.reason)
}

fn publish(input: u8, state: &mut u8) {
    use rusty_box::events::{Emit, ExecutionRequest, Subscriptions};
    let mut subscriptions = Subscriptions::<u8, core::convert::Infallible>::new().on_with(
        |data: &u8, state: &mut u8| {
            *state = state.wrapping_add(*data);
            Ok(ExecutionRequest::None)
        },
    );
    let _ = subscriptions.emit(&input, state).unwrap();
}

fn publish_app(input: u8) -> u8 {
    use rusty_box::events::{App, ExecutionRequest};

    struct RegisterChanged(u8);
    struct DeviceReset;
    let mut app = App::new()
        .route(|event: &RegisterChanged, state: &mut u8| *state = event.0)
        .route(|_: &DeviceReset, state: &mut u8| *state = 0)
        .with_state(0);
    assert_eq!(
        app.dispatch(&RegisterChanged(input)),
        Ok(ExecutionRequest::None)
    );
    app.into_state()
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    consume(rusty_box::EmulatorConfig::default());
    let mut image_storage = [0; 32 * 1024];
    disks::exercise_image(core::hint::black_box(&mut image_storage));
    consume(core::hint::black_box(disks::attach_arm as fn(_, _)));
    consume(core::hint::black_box(disks::attach_pc as fn(_, _, _, _)));
    #[cfg(feature = "qemu-state")]
    disks::exercise_qemu();
    let mut bytes = [0; 4097];
    let mut stamps = [0; 2];
    let mut ram = rusty_box::memory::flat::FlatMemory::new(&mut bytes, &mut stamps).unwrap();
    ram.write(rusty_box::config::BxPhyAddress::new(4096), &[0x90])
        .unwrap();
    consume(ram);
    consume(core::hint::black_box(execute as fn(&mut BxCpuC) -> _));
    consume(core::hint::black_box(
        attach as fn(&mut rusty_box::Emulator, &'static mut dyn MmioDevice) -> _,
    ));
    consume(core::hint::black_box(
        attach_composed
            as fn(&mut rusty_box::Emulator, &'static mut MaybeUninit<EventEndpoint<Pulse>>) -> _,
    ));
    consume(core::hint::black_box(
        attach_bus as fn(&mut rusty_box::Emulator, &'static mut MaybeUninit<Bus>) -> _,
    ));
    consume(core::hint::black_box(publish as fn(u8, &mut u8)));
    consume(core::hint::black_box(publish_app as fn(u8) -> u8));
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
