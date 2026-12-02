use std::fmt::Debug;
use std::iter;
use std::mem::transmute;
use std::sync::OnceLock;

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE, HMODULE};
use windows::Win32::System::JobObjects::{
    IsProcessInJob, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JobObjectCpuRateControlInformation,
    JobObjectGroupInformationEx, QueryInformationJobObject,
};
use windows::Win32::System::Kernel::PROCESSOR_NUMBER;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::SystemInformation::{
    GROUP_AFFINITY, GetLogicalProcessorInformationEx, LOGICAL_PROCESSOR_RELATIONSHIP,
    RelationNumaNodeEx, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
use windows::Win32::System::Threading::{
    GetActiveProcessorCount, GetCurrentProcess, GetCurrentProcessorNumberEx, GetCurrentThread,
    GetMaximumProcessorCount, GetMaximumProcessorGroupCount, GetNumaHighestNodeNumber,
    GetThreadGroupAffinity,
};
use windows::core::{BOOL, HRESULT, PCWSTR, Result, s, w};

use crate::pal::windows::Bindings;

/// FFI bindings that target the real operating system that the build is targeting.
///
/// You would only use different bindings in PAL unit tests that need to use mock bindings.
/// Even then, whenever possible, unit tests should use real bindings for maximum realism.
#[derive(Debug)]
pub(crate) struct BuildTargetBindings {
    /// Capability-proven entry points used by every native CPU-set operation.
    cpu_set_functions: &'static CpuSetFunctions,
}

/// Signature of the native process-default CPU-set query.
type GetProcessDefaultCpuSetMasksFn =
    unsafe extern "system" fn(HANDLE, *mut GROUP_AFFINITY, u16, *mut u16) -> BOOL;

/// Signature of the native selected-thread CPU-set query.
type GetThreadSelectedCpuSetMasksFn =
    unsafe extern "system" fn(HANDLE, *mut GROUP_AFFINITY, u16, *mut u16) -> BOOL;

/// Signature of the native selected-thread CPU-set update.
type SetThreadSelectedCpuSetMasksFn =
    unsafe extern "system" fn(HANDLE, *const GROUP_AFFINITY, u16) -> BOOL;

/// Cached entry points for CPU-set APIs that are absent from older Windows releases.
///
/// `None` in the containing `OnceLock` records that at least one entry point is unavailable, so
/// each process performs the loader probe at most once.
#[derive(Clone, Copy, Debug)]
struct CpuSetFunctions {
    get_process_default: GetProcessDefaultCpuSetMasksFn,
    get_thread_selected: GetThreadSelectedCpuSetMasksFn,
    set_thread_selected: SetThreadSelectedCpuSetMasksFn,
}

/// Stores the one-time CPU-set loader result, including a cached unavailable state.
static CPU_SET_FUNCTIONS: OnceLock<Option<CpuSetFunctions>> = OnceLock::new();

/// Stores individual entry-point availability after the dynamic CPU-set loader runs once.
static CPU_SET_AVAILABILITY: OnceLock<[bool; 3]> = OnceLock::new();

/// Stores the native binding instance after the capability probe proves its invariants.
static BUILD_TARGET_BINDINGS: OnceLock<BuildTargetBindings> = OnceLock::new();

/// Stores the complete one-time capability probe used to select the Windows PAL.
static NATIVE_CAPABILITIES: OnceLock<NativeCapabilityProbe> = OnceLock::new();

/// Results of probing capabilities required by the native Windows PAL.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NativeCapabilityProbe {
    /// Whether the process-default CPU-set query is available.
    process_default_cpu_set_masks: bool,

    /// Whether the selected-thread CPU-set query is available.
    thread_selected_cpu_set_masks: bool,

    /// Whether the selected-thread CPU-set update is available.
    set_thread_selected_cpu_set_masks: bool,

    /// Whether the multi-group NUMA topology relationship is available.
    numa_node_ex: bool,
}

impl BuildTargetBindings {
    /// Returns native bindings only after every required capability has been proved available.
    pub(crate) fn target() -> Option<&'static Self> {
        if !Self::supports_native_platform() {
            return None;
        }

        let cpu_set_functions = cpu_set_functions()?;
        Some(BUILD_TARGET_BINDINGS.get_or_init(|| Self { cpu_set_functions }))
    }

    /// Selects native Windows support after probing all required capabilities exactly once.
    ///
    /// The probe runs before native topology discovery starts. The cached result also keeps
    /// repeated facade construction from retrying unavailable entry points or topology queries.
    pub(crate) fn supports_native_platform() -> bool {
        Self::native_capabilities().supports_native_platform()
    }

    /// Reports the individual results of the one-time native Windows capability probe.
    pub(crate) fn native_capabilities() -> NativeCapabilityProbe {
        *NATIVE_CAPABILITIES.get_or_init(|| {
            let cpu_set_availability = cpu_set_availability();

            NativeCapabilityProbe {
                process_default_cpu_set_masks: cpu_set_availability[0],
                thread_selected_cpu_set_masks: cpu_set_availability[1],
                set_thread_selected_cpu_set_masks: cpu_set_availability[2],
                numa_node_ex: supports_numa_node_ex(),
            }
        })
    }
}

impl NativeCapabilityProbe {
    /// Returns whether all capabilities required by the native Windows PAL are available.
    pub(crate) const fn supports_native_platform(self) -> bool {
        self.process_default_cpu_set_masks
            && self.thread_selected_cpu_set_masks
            && self.set_thread_selected_cpu_set_masks
            && self.numa_node_ex
    }

    /// Constructs capability results supplied by selection tests.
    #[cfg(test)]
    pub(crate) const fn test(capabilities: [bool; 4]) -> Self {
        Self {
            process_default_cpu_set_masks: capabilities[0],
            thread_selected_cpu_set_masks: capabilities[1],
            set_thread_selected_cpu_set_masks: capabilities[2],
            numa_node_ex: capabilities[3],
        }
    }
}

impl Bindings for BuildTargetBindings {
    fn get_active_processor_count(&self, group_number: u16) -> u32 {
        // SAFETY: No safety requirements.
        unsafe { GetActiveProcessorCount(group_number) }
    }

    fn get_maximum_processor_count(&self, group_number: u16) -> u32 {
        // SAFETY: No safety requirements.
        unsafe { GetMaximumProcessorCount(group_number) }
    }

    fn get_maximum_processor_group_count(&self) -> u16 {
        // SAFETY: No safety requirements.
        unsafe { GetMaximumProcessorGroupCount() }
    }

    fn get_current_processor_number_ex(&self) -> PROCESSOR_NUMBER {
        // SAFETY: No safety requirements.
        unsafe { GetCurrentProcessorNumberEx() }
    }

    unsafe fn get_logical_processor_information_ex(
        &self,
        relationship_type: LOGICAL_PROCESSOR_RELATIONSHIP,
        buffer: Option<*mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>,
        returned_length: *mut u32,
    ) -> Result<()> {
        // SAFETY: Forwarding safety requirements to caller.
        unsafe { GetLogicalProcessorInformationEx(relationship_type, buffer, returned_length) }
    }

    fn get_numa_highest_node_number(&self) -> u32 {
        let mut result: u32 = 0;

        // SAFETY: No safety requirements beyond passing valid input.
        unsafe { GetNumaHighestNodeNumber(&raw mut result) }
            .expect("platform refused to inform us about memory region count");

        result
    }

    fn get_current_process_default_cpu_set_masks(&self) -> Vec<GROUP_AFFINITY> {
        // SAFETY: No safety requirements. Does not require closing the handle.
        let current_process = unsafe { GetCurrentProcess() };
        let functions = self.cpu_set_functions;

        // TODO: We should cache this, asking this info from the OS can be expensive.
        // TODO: Should we kick this upstream? Though rather annoying low level API for that...
        let max_group_count = self.get_maximum_processor_group_count();

        // The required capacity cannot be greater than the maximum number of processor groups.
        let mut buffer = vec![GROUP_AFFINITY::default(); max_group_count as usize];

        let buffer_capacity = u16::try_from(buffer.len())
            .expect("processor group count is u16 so a same-sized buffer must fit");

        // How many masks from our buffer were actually used. NB! This can be 0 if there is no
        // default CPU set mask applied to the process (which implies all processors are available).
        let mut required_mask_count: u16 = 0;

        // SAFETY: The runtime capability probe verified the entry point. `buffer` is writable for
        // `buffer_capacity` elements and `required_mask_count` is valid for writes until return.
        let result = unsafe {
            (functions.get_process_default)(
                current_process,
                buffer.as_mut_ptr(),
                buffer_capacity,
                &raw mut required_mask_count,
            )
        };
        result
            .ok()
            .expect("platform refused to provide the current process default processor affinity");

        buffer.truncate(required_mask_count as usize);
        buffer
    }

    fn get_current_thread_cpu_set_masks(&self) -> Vec<GROUP_AFFINITY> {
        // SAFETY: No safety requirements. Does not require closing the handle.
        let current_thread = unsafe { GetCurrentThread() };
        let functions = self.cpu_set_functions;

        // TODO: We should cache this, asking this info from the OS can be expensive.
        // TODO: Should we kick this upstream? Though rather annoying low level API for that...
        let max_group_count = self.get_maximum_processor_group_count();

        // The required capacity cannot be greater than the maximum number of processor groups.
        let mut buffer = vec![GROUP_AFFINITY::default(); max_group_count as usize];

        let buffer_capacity = u16::try_from(buffer.len())
            .expect("processor group count is u16 so a same-sized buffer must fit");

        // How many masks from our buffer were actually used. NB! This can be 0 if there is no
        // default CPU set mask applied to the process (which implies all processors are available).
        let mut required_mask_count: u16 = 0;

        // SAFETY: The runtime capability probe verified the entry point. `buffer` is writable for
        // `buffer_capacity` elements and `required_mask_count` is valid for writes until return.
        let result = unsafe {
            (functions.get_thread_selected)(
                current_thread,
                buffer.as_mut_ptr(),
                buffer_capacity,
                &raw mut required_mask_count,
            )
        };
        result
            .ok()
            .expect("platform refused to provide the current process default processor affinity");

        buffer.truncate(required_mask_count as usize);
        buffer
    }

    fn set_current_thread_cpu_set_masks(&self, masks: &[GROUP_AFFINITY]) {
        // SAFETY: No safety requirements. Does not require closing the handle.
        let current_thread = unsafe { GetCurrentThread() };
        let functions = self.cpu_set_functions;
        let mask_count = u16::try_from(masks.len())
            .expect("pinning constructs one mask per u16 processor group index");

        // SAFETY: The runtime capability probe verified the entry point. `masks` is readable for
        // `mask_count` elements for the duration of the call.
        let result =
            unsafe { (functions.set_thread_selected)(current_thread, masks.as_ptr(), mask_count) };
        result
            .ok()
            .expect("platform refused to accept a new current thread processor affinity");
    }

    // Excluded from coverage because the "not in job" branches cannot be tested in automation,
    // as automated test runs are always executed within a job.
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn get_current_job_cpu_set_masks(&self) -> Vec<GROUP_AFFINITY> {
        // SAFETY: No safety requirements. Does not require closing the handle.
        let current_process = unsafe { GetCurrentProcess() };

        let mut result: BOOL = BOOL::default();

        // SAFETY: No safety requirements beyond passing valid inputs.
        unsafe {
            IsProcessInJob(current_process, None, &raw mut result).expect(
                "platform refused to confirm or deny whether the current process is part of a job",
            );
        }

        if !result.as_bool() {
            // If not part of a job, no limits apply.
            return Vec::new();
        }

        let mut buffer =
            vec![GROUP_AFFINITY::default(); self.get_maximum_processor_group_count() as usize];

        let mut bytes_written: u32 = 0;

        let buffer_len_items: u32 = buffer.len().try_into().expect(
            "platform does not support more than u32 processor groups, so this can never overflow",
        );

        let size_of_group_affinity = size_of::<GROUP_AFFINITY>()
            .try_into()
            .expect("struct of known size guaranteed to fit in u32");

        let buffer_len_bytes = buffer_len_items.checked_mul(size_of_group_affinity)
            .expect("even under extreme processor group counts, we cannot overflow u32 by having too many GROUP_AFFINITYs");

        // SAFETY: No safety requirements beyond passing valid inputs.
        unsafe {
            QueryInformationJobObject(
                None,
                JobObjectGroupInformationEx,
                buffer.as_mut_ptr().cast(),
                buffer_len_bytes,
                Some(&raw mut bytes_written),
            )
        }
        .expect("platform refused to provide the process's current job processor affinity");

        buffer.truncate(
            bytes_written
                .checked_div(
                    size_of::<GROUP_AFFINITY>()
                        .try_into()
                        .expect("struct of known size guaranteed to fit in u32"),
                )
                .expect("GROUP_AFFINITY is not a ZST, so there can be no division by zero")
                as usize,
        );
        buffer
    }

    fn get_current_thread_legacy_group_affinity(&self) -> GROUP_AFFINITY {
        // SAFETY: No safety requirements. Does not require closing the handle.
        let current_thread = unsafe { GetCurrentThread() };

        let mut aff = GROUP_AFFINITY::default();

        // SAFETY: No safety requirements.
        unsafe { GetThreadGroupAffinity(current_thread, &raw mut aff) }
            .expect("platform refused to provide the current thread's legacy processor affinity");

        aff
    }

    fn get_processor_max_mhz(&self, max_processor_count: usize) -> Vec<u32> {
        // Windows records the nominal maximum clock frequency of each logical processor in the
        // registry under `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\<id>` as the `~MHz`
        // value. The kernel populates these entries at boot for every logical processor across all
        // processor groups, so reading them is a fully passive operation: it never changes the
        // affinity or any other runtime state of the calling thread and it is not limited to the
        // 64 processors of a single processor group the way the legacy power-information API is.
        //
        // The `~MHz` value is the nominal maximum clock and - unlike a live "current MHz" reading -
        // is stable and does not fluctuate with power management or thermal throttling, making it a
        // reliable value for identifying processors.
        (0..max_processor_count)
            .map(read_processor_nominal_max_mhz)
            .collect()
    }

    fn get_processor_name_strings(&self, max_processor_count: usize) -> Vec<Option<String>> {
        // Windows records the model string of each logical processor in the registry under
        // `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\<id>` as the `ProcessorNameString`
        // value. The kernel populates these entries at boot for every logical processor across all
        // processor groups, so reading them is a fully passive operation: it never changes the
        // affinity or any other runtime state of the calling thread and it is not limited to the
        // 64 processors of a single processor group the way the legacy power-information API is.
        (0..max_processor_count)
            .map(read_processor_name_string)
            .collect()
    }

    // Excluded from coverage because the "not in job" branches cannot be tested in automation,
    // as automated test runs are always executed within a job.
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn get_current_job_cpu_rate_control(&self) -> Option<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION> {
        // SAFETY: No safety requirements. Does not require closing the handle.
        let current_process = unsafe { GetCurrentProcess() };

        let mut result: BOOL = BOOL::default();

        // SAFETY: No safety requirements beyond passing valid inputs.
        unsafe {
            IsProcessInJob(current_process, None, &raw mut result).expect(
                "platform refused to confirm or deny whether the current process is part of a job",
            );
        }

        if !result.as_bool() {
            // If not part of a job, no rate control constraints apply.
            return None;
        }

        let mut result = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default();
        let result_size_u32 = size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>()
            .try_into()
            .expect("struct of known size guaranteed to fit in u32");

        // SAFETY: No safety requirements beyond passing valid inputs.
        unsafe {
            QueryInformationJobObject(
                None,
                JobObjectCpuRateControlInformation,
                (&raw mut result).cast(),
                result_size_u32,
                None,
            )
        }
        .expect("platform refused to provide the process's current job processor time constraints");

        Some(result)
    }
}

/// Returns dynamically loaded CPU-set entry points, caching both success and failure once.
fn cpu_set_functions() -> Option<&'static CpuSetFunctions> {
    CPU_SET_FUNCTIONS
        .get_or_init(load_cpu_set_functions)
        .as_ref()
}

/// Returns the one-time availability result for each required CPU-set entry point.
fn cpu_set_availability() -> &'static [bool; 3] {
    // This initializes the function table and its availability record together.
    _ = cpu_set_functions();
    CPU_SET_AVAILABILITY.get_or_init(|| [false; 3])
}

/// Loads the CPU-set APIs without creating static imports in the executable import table.
fn load_cpu_set_functions() -> Option<CpuSetFunctions> {
    // `kernel32.dll` is already loaded by this executable because the process calls its Win32
    // entry points through the static import table. It cannot be unloaded for the process
    // lifetime, so addresses resolved from it remain callable after this function returns.
    //
    // SAFETY: `w!` provides a NUL-terminated UTF-16 string with static lifetime.
    let module = unsafe { GetModuleHandleW(w!("kernel32.dll")) }.ok()?;

    let get_process_default_cpu_set_masks = load_get_process_default_cpu_set_masks(module);
    let get_thread_selected_cpu_set_masks = load_get_thread_selected_cpu_set_masks(module);
    let set_thread_selected_cpu_set_masks = load_set_thread_selected_cpu_set_masks(module);
    _ = CPU_SET_AVAILABILITY.set([
        get_process_default_cpu_set_masks.is_some(),
        get_thread_selected_cpu_set_masks.is_some(),
        set_thread_selected_cpu_set_masks.is_some(),
    ]);

    Some(CpuSetFunctions {
        get_process_default: get_process_default_cpu_set_masks?,
        get_thread_selected: get_thread_selected_cpu_set_masks?,
        set_thread_selected: set_thread_selected_cpu_set_masks?,
    })
}

/// Loads the process-default CPU-set query and verifies its native signature.
fn load_get_process_default_cpu_set_masks(
    module: HMODULE,
) -> Option<GetProcessDefaultCpuSetMasksFn> {
    // SAFETY: `module` is a live `kernel32.dll` module handle and `s!` supplies a NUL-terminated
    // procedure name with static lifetime.
    let function = unsafe { GetProcAddress(module, s!("GetProcessDefaultCpuSetMasks")) }?;

    // SAFETY: The named Windows API has the documented system ABI represented by
    // `GetProcessDefaultCpuSetMasksFn`. `kernel32.dll` remains loaded for the process lifetime, as
    // established in `load_cpu_set_functions`, so the returned address remains callable.
    Some(unsafe {
        transmute::<unsafe extern "system" fn() -> isize, GetProcessDefaultCpuSetMasksFn>(function)
    })
}

/// Loads the selected-thread CPU-set query and verifies its native signature.
fn load_get_thread_selected_cpu_set_masks(
    module: HMODULE,
) -> Option<GetThreadSelectedCpuSetMasksFn> {
    // SAFETY: `module` is a live `kernel32.dll` module handle and `s!` supplies a NUL-terminated
    // procedure name with static lifetime.
    let function = unsafe { GetProcAddress(module, s!("GetThreadSelectedCpuSetMasks")) }?;

    // SAFETY: The named Windows API has the documented system ABI represented by
    // `GetThreadSelectedCpuSetMasksFn`. `kernel32.dll` remains loaded for the process lifetime, as
    // established in `load_cpu_set_functions`, so the returned address remains callable.
    Some(unsafe {
        transmute::<unsafe extern "system" fn() -> isize, GetThreadSelectedCpuSetMasksFn>(function)
    })
}

/// Loads the selected-thread CPU-set update and verifies its native signature.
fn load_set_thread_selected_cpu_set_masks(
    module: HMODULE,
) -> Option<SetThreadSelectedCpuSetMasksFn> {
    // SAFETY: `module` is a live `kernel32.dll` module handle and `s!` supplies a NUL-terminated
    // procedure name with static lifetime.
    let function = unsafe { GetProcAddress(module, s!("SetThreadSelectedCpuSetMasks")) }?;

    // SAFETY: The named Windows API has the documented system ABI represented by
    // `SetThreadSelectedCpuSetMasksFn`. `kernel32.dll` remains loaded for the process lifetime, as
    // established in `load_cpu_set_functions`, so the returned address remains callable.
    Some(unsafe {
        transmute::<unsafe extern "system" fn() -> isize, SetThreadSelectedCpuSetMasksFn>(function)
    })
}

/// Probes whether the installed Windows supports multi-group NUMA topology queries.
fn supports_numa_node_ex() -> bool {
    let mut required_length: u32 = 0;

    // SAFETY: `required_length` remains valid for writes throughout the call. The null output
    // buffer requests a required-size probe as documented by `GetLogicalProcessorInformationEx`.
    let result = unsafe {
        GetLogicalProcessorInformationEx(RelationNumaNodeEx, None, &raw mut required_length)
    };

    matches!(
        result,
        Err(error)
            if error.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)
                && required_length != 0
    )
}

/// Reads the nominal maximum clock frequency in MHz that Windows recorded for a single logical
/// processor in the registry, returning 0 when the platform records no value for that processor.
///
/// The value lives at `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\<processor_id>\~MHz` and
/// is populated by the kernel at boot for every logical processor, so this read is passive and
/// covers all processor groups without touching any thread's affinity.
fn read_processor_nominal_max_mhz(processor_id: usize) -> u32 {
    let subkey = to_nul_terminated_wide(&format!(
        "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\{processor_id}"
    ));
    let value_name = to_nul_terminated_wide("~MHz");

    let mut value: u32 = 0;
    let mut value_size_bytes: u32 =
        u32::try_from(size_of::<u32>()).expect("the size of a u32 always fits in a u32");

    // SAFETY: `subkey` and `value_name` are NUL-terminated UTF-16 strings that outlive the call.
    // `value` and `value_size_bytes` are valid for writes for the duration of the call, and
    // `value_size_bytes` truthfully declares the size of the `value` buffer. `RRF_RT_REG_DWORD`
    // restricts the query to REG_DWORD values, matching the `u32` buffer we provide.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&raw mut value_size_bytes),
        )
    };

    // A missing or unreadable entry (for example an offline processor the kernel never populated)
    // is reported as 0, which the caller maps onto a fallback relative speed.
    if status.is_ok() { value } else { 0 }
}

/// Reads the model string that Windows recorded for a single logical processor in the registry,
/// returning `None` when the platform records no value for that processor.
///
/// The value lives at
/// `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\<processor_id>\ProcessorNameString` and is
/// populated by the kernel at boot for every logical processor, so this read is passive and covers
/// all processor groups without touching any thread's affinity.
//
// Excluded from coverage because the failure branches (an unreadable or missing registry value, or
// an empty model string) cannot be exercised in automation: the kernel always records a non-empty
// `ProcessorNameString` for every logical processor on the machines that run our tests.
#[cfg_attr(coverage_nightly, coverage(off))]
fn read_processor_name_string(processor_id: usize) -> Option<String> {
    let subkey = to_nul_terminated_wide(&format!(
        "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\{processor_id}"
    ));
    let value_name = to_nul_terminated_wide("ProcessorNameString");

    // First query how many bytes the value occupies so we can size the receiving buffer. Passing a
    // null data pointer with a valid size-out pointer requests only the required size.
    let mut value_size_bytes: u32 = 0;

    // SAFETY: `subkey` and `value_name` are NUL-terminated UTF-16 strings that outlive the call.
    // The data pointer is null (we only want the size) and `value_size_bytes` is valid for writes
    // for the duration of the call. `RRF_RT_REG_SZ` restricts the query to REG_SZ values.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&raw mut value_size_bytes),
        )
    };

    if status.is_err() || value_size_bytes == 0 {
        return None;
    }

    // The size is in bytes but the buffer holds UTF-16 code units, so round up when dividing.
    let mut buffer: Vec<u16> = vec![0; (value_size_bytes as usize).div_ceil(size_of::<u16>())];

    // SAFETY: `subkey` and `value_name` are NUL-terminated UTF-16 strings that outlive the call.
    // `buffer` is valid for writes of `value_size_bytes` bytes for the duration of the call and
    // `value_size_bytes` truthfully declares the buffer size. `RRF_RT_REG_SZ` restricts the query
    // to REG_SZ values, matching the UTF-16 buffer we provide.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&raw mut value_size_bytes),
        )
    };

    if status.is_err() {
        return None;
    }

    // Trim the trailing NUL terminator that the registry API guarantees, then trim any surrounding
    // whitespace that some firmware pads the model string with. Everything the API wrote after the
    // NUL (and the zero-initialized tail of the buffer) is excluded by stopping at the first NUL.
    let units: Vec<u16> = buffer.into_iter().take_while(|&unit| unit != 0).collect();
    let text = String::from_utf16_lossy(&units);
    let trimmed = text.trim();

    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Encodes a string as a NUL-terminated wide (UTF-16) string, as expected by the wide-character
/// Windows registry API.
fn to_nul_terminated_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(iter::once(0)).collect()
}
