use rusty_box_core::{BackendCode, EngineFault, EngineFaultKind, EngineOperation};

#[test]
fn an_explicit_backend_code_is_distinct_from_no_code() {
    let code = BackendCode::from_status(0);
    let explicit =
        EngineFault::with_code(EngineFaultKind::Vcpu, EngineOperation::RunProcessor, code);
    let absent = EngineFault::new(EngineFaultKind::Vcpu, EngineOperation::RunProcessor);

    assert_eq!(explicit.operation(), EngineOperation::RunProcessor);
    assert_eq!(explicit.backend_code(), Some(code));
    assert_eq!(code.status(), 0);
    assert_eq!(absent.backend_code(), None);
    assert_ne!(explicit, absent);
}

#[test]
fn dirty_tracking_requires_a_writable_mapping() {
    use rusty_box_core::{DirtyTracking, GpaAccess, GpaPerms, PermissionFault};

    assert!(matches!(
        GpaPerms::new(GpaAccess::Read, DirtyTracking::Enabled),
        Err(PermissionFault::DirtyTrackingRequiresWrite {
            access: GpaAccess::Read,
        })
    ));
    let tracked = GpaPerms::new(GpaAccess::ReadWriteExecute, DirtyTracking::Enabled).unwrap();
    assert_eq!(tracked, GpaPerms::RWX_TRACKED);
    assert!(tracked.allows_write());
}
