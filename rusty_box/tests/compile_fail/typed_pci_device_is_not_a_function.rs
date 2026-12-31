use rusty_box_devices::pci::{DevFn, PciDeviceNumber, PciFunctionNumber};

fn main() {
    let _constructor: fn(PciFunctionNumber, PciDeviceNumber) -> DevFn = DevFn::new;
}
