use rusty_box_devices::api::IoLen;
use rusty_box_devices::pci::{
    ConfigAccess, ConfigOffset, ConfigValue, DevFn, PciAddressFault, PciDeviceNumber,
    PciFunctionNumber,
};

#[test]
fn devfn_validates_components_and_round_trips_config_address_bits() {
    assert!(matches!(
        PciDeviceNumber::from_encoded(32),
        Err(PciAddressFault::Device(found)) if found.bits() == 32,
    ));
    assert!(matches!(
        PciFunctionNumber::from_encoded(8),
        Err(PciAddressFault::Function(found)) if found.bits() == 8,
    ));

    let device = PciDeviceNumber::from_encoded(31).unwrap();
    let function = PciFunctionNumber::from_encoded(7).unwrap();
    let address = DevFn::new(device, function);
    assert_eq!(address.encoded(), 0xFF);
    let restored = DevFn::from_register(address.encoded());
    assert_eq!(restored.device(), device);
    assert_eq!(restored.function(), function);
}

#[test]
fn config_access_and_value_preserve_the_port_width() {
    let access = ConfigAccess::new(ConfigOffset::new(0x3C), IoLen::Word);
    let value = ConfigValue::from_bus(0x1234_ABCD, access.width());
    assert!(matches!(value, ConfigValue::Word(0xABCD)));
    assert_eq!(u32::from(access.offset().get()), 0x3C);
    assert_eq!(value.width(), IoLen::Word);
    assert_eq!(value.bits(), 0xABCD);
}
