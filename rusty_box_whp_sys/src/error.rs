//! The one error type every entry point across the WHP seam returns.

use core::fmt;

/// What went wrong, coarsely enough that a caller can branch on it without
/// knowing a single `HRESULT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhpErrorKind {
    /// The platform is not there at all: a non-Windows build, or a Windows one
    /// where `winhvplatform.dll` reports no hypervisor. Distinguished from
    /// every other kind because it is the one a caller is expected to handle by
    /// choosing a different engine rather than by failing.
    Unsupported,
    /// The hypervisor rejected the call. Carries the raw `HRESULT` so the exact
    /// refusal survives to a log.
    Platform,
    /// A handle the platform returned failed its own validity test, or a
    /// buffer it filled had a size the API contract forbids.
    Contract,
    /// The host allocation backing a guest-physical range could not be made.
    HostMemory,
}

/// The exact platform or wrapper operation that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhpOperation {
    GetCapability,
    GetCapabilityFeaturesBanks,
    GetPartitionProperty,
    SetPartitionPropertyBytes,
    GetVirtualProcessorState,
    SetVirtualProcessorState,
    CreatePartition,
    SetPartitionProperty,
    SetPartitionPropertyCpuidExitList,
    MapGpaRange,
    QueryGpaRangeDirtyBitmap,
    RunVirtualProcessor,
    GetVirtualProcessorCounters,
    GetVirtualProcessorXsaveState,
    SetVirtualProcessorXsaveState,
    GetVirtualProcessorRegisters,
    SetVirtualProcessorRegisters,
    TranslateGva,
    CreateWaitableTimerExW,
    SetWaitableTimer,
    SetEvent,
    WaitForMultipleObjects,
    LoadPlatform,
    AllocatePages,
    MapOwnedPages,
    MapBorrowedPages,
    RemapPages,
    UnmapPages,
    GetCanceller,
    TakeProcessor,
    ReadProcessorCounters,
    GetVirtualProcessorStateInterruptControllerState2,
    GetVirtualProcessorRegisters128Bit,
    SetVirtualProcessorRegisters128Bit,
    GetVirtualProcessorCountersIntercepts,
    GetVirtualProcessorCountersRuntime,
    SuspendPartitionTime,
    ResumePartitionTime,
    SetupPartition,
    UnmapGpaRange,
    CreateVirtualProcessor,
    CancelRunVirtualProcessor,
    RequestInterrupt,
    CreateEventW,
}

impl fmt::Display for WhpOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::GetCapability => "WHvGetCapability",
            Self::GetCapabilityFeaturesBanks => "WHvGetCapability(FeaturesBanks)",
            Self::GetPartitionProperty => "WHvGetPartitionProperty",
            Self::SetPartitionPropertyBytes => "WHvSetPartitionProperty(bytes)",
            Self::GetVirtualProcessorState => "WHvGetVirtualProcessorState",
            Self::SetVirtualProcessorState => "WHvSetVirtualProcessorState",
            Self::CreatePartition => "WHvCreatePartition",
            Self::SetPartitionProperty => "WHvSetPartitionProperty",
            Self::SetPartitionPropertyCpuidExitList => "WHvSetPartitionProperty(CpuidExitList)",
            Self::MapGpaRange => "WHvMapGpaRange",
            Self::QueryGpaRangeDirtyBitmap => "WHvQueryGpaRangeDirtyBitmap",
            Self::RunVirtualProcessor => "WHvRunVirtualProcessor",
            Self::GetVirtualProcessorCounters => "WHvGetVirtualProcessorCounters",
            Self::GetVirtualProcessorXsaveState => "WHvGetVirtualProcessorXsaveState",
            Self::SetVirtualProcessorXsaveState => "WHvSetVirtualProcessorXsaveState",
            Self::GetVirtualProcessorRegisters => "WHvGetVirtualProcessorRegisters",
            Self::SetVirtualProcessorRegisters => "WHvSetVirtualProcessorRegisters",
            Self::TranslateGva => "WHvTranslateGva",
            Self::CreateWaitableTimerExW => "CreateWaitableTimerExW",
            Self::SetWaitableTimer => "SetWaitableTimer",
            Self::SetEvent => "SetEvent",
            Self::WaitForMultipleObjects => "WaitForMultipleObjects",
            Self::LoadPlatform => "WinHvPlatform",
            Self::AllocatePages => "HostPages::new",
            Self::MapOwnedPages => "Partition::map",
            Self::MapBorrowedPages => "Partition::map_borrowed",
            Self::RemapPages => "Partition::remap",
            Self::UnmapPages => "Partition::unmap",
            Self::GetCanceller => "Partition::canceller",
            Self::TakeProcessor => "Partition::take_vcpu",
            Self::ReadProcessorCounters => "Partition::vp_counters",
            Self::GetVirtualProcessorStateInterruptControllerState2 => {
                "WHvGetVirtualProcessorState(InterruptControllerState2)"
            }
            Self::GetVirtualProcessorRegisters128Bit => "WHvGetVirtualProcessorRegisters(128-bit)",
            Self::SetVirtualProcessorRegisters128Bit => "WHvSetVirtualProcessorRegisters(128-bit)",
            Self::GetVirtualProcessorCountersIntercepts => {
                "WHvGetVirtualProcessorCounters(Intercepts)"
            }
            Self::GetVirtualProcessorCountersRuntime => "WHvGetVirtualProcessorCounters(Runtime)",
            Self::SuspendPartitionTime => "WHvSuspendPartitionTime",
            Self::ResumePartitionTime => "WHvResumePartitionTime",
            Self::SetupPartition => "WHvSetupPartition",
            Self::UnmapGpaRange => "WHvUnmapGpaRange",
            Self::CreateVirtualProcessor => "WHvCreateVirtualProcessor",
            Self::CancelRunVirtualProcessor => "WHvCancelRunVirtualProcessor",
            Self::RequestInterrupt => "WHvRequestInterrupt",
            Self::CreateEventW => "CreateEventW",
        })
    }
}

/// A status received at the Windows ABI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HResult(i32);

impl HResult {
    pub(crate) const fn from_abi(raw: i32) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> i32 {
        self.0
    }

    pub const fn backend_code(self) -> rusty_box_core::BackendCode {
        rusty_box_core::BackendCode::from_status(self.raw())
    }
}

/// A failed Windows Hypervisor Platform call.
///
/// Keeps a private field so adding context later is not a breaking change.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WhpError {
    kind: WhpErrorKind,
    hresult: Option<HResult>,
    operation: WhpOperation,
}

impl WhpError {
    /// The refusal reported by a platform call.
    pub(crate) const fn platform(operation: WhpOperation, hresult: i32) -> Self {
        Self {
            kind: WhpErrorKind::Platform,
            hresult: Some(HResult::from_abi(hresult)),
            operation,
        }
    }

    /// This build, or this machine, has no Windows Hypervisor Platform.
    pub(crate) const fn unsupported(operation: WhpOperation) -> Self {
        Self {
            kind: WhpErrorKind::Unsupported,
            hresult: None,
            operation,
        }
    }

    /// The platform answered, but with something its own contract forbids.
    pub const fn contract(operation: WhpOperation) -> Self {
        Self {
            kind: WhpErrorKind::Contract,
            hresult: None,
            operation,
        }
    }

    /// Host memory for a guest-physical range could not be obtained.
    pub const fn host_memory(operation: WhpOperation) -> Self {
        Self {
            kind: WhpErrorKind::HostMemory,
            hresult: None,
            operation,
        }
    }

    /// Which of the four kinds this is.
    #[must_use]
    pub const fn kind(&self) -> WhpErrorKind {
        self.kind
    }

    /// The platform status, when the failure came from an ABI call.
    #[must_use]
    pub const fn hresult(&self) -> Option<HResult> {
        self.hresult
    }

    /// The platform API that refused.
    #[must_use]
    pub const fn operation(&self) -> WhpOperation {
        self.operation
    }
}

impl fmt::Display for WhpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            WhpErrorKind::Unsupported => {
                write!(
                    f,
                    "{}: no Windows Hypervisor Platform on this build or host",
                    self.operation
                )
            }
            WhpErrorKind::Platform => {
                write!(f, "{} failed", self.operation)?;
                if let Some(code) = self.hresult {
                    write!(f, ": HRESULT {:#010x}", code.raw() as u32)?;
                }
                Ok(())
            }
            WhpErrorKind::Contract => {
                write!(f, "{} answered outside its own contract", self.operation)
            }
            WhpErrorKind::HostMemory => {
                write!(
                    f,
                    "{}: host memory for the guest-physical range could not be allocated",
                    self.operation
                )
            }
        }
    }
}

impl fmt::Debug for WhpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for WhpError {}

/// Every fallible verb across the WHP seam returns this.
pub type WhpResult<T> = Result<T, WhpError>;
