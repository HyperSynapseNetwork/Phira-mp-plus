//! Windows Service Control Manager (SCM) hosting for `pmpd`.
//!
//! The installer registers the daemon as a Windows service whose binary command
//! line is:
//!
//! ```text
//! "<prefix>\bin\pmpd.exe" --service --config "<data>\server_config.yml" --work-dir "<data>"
//! ```
//!
//! In service mode the process main thread connects to the SCM dispatcher, the
//! service main callback reports `RUNNING` and runs the normal server lifecycle
//! (`crate::run`), and an SCM STOP/SHUTDOWN control is forwarded to the same
//! graceful shutdown path as SIGTERM on Unix. Foreground runs do not use this
//! module at all.
//!
//! Only a small set of stable Win32 calls is declared directly so the
//! dependency graph and `Cargo.lock` stay unchanged.

use anyhow::{anyhow, Result};
use core::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::Mutex;
use tokio::sync::Notify;

use crate::Args;

const SERVICE_NAME: &str = "pmpd";
const SERVICE_WIN32_OWN_PROCESS: u32 = 0x0000_0010;
const SERVICE_STOPPED: u32 = 0x0000_0001;
const SERVICE_START_PENDING: u32 = 0x0000_0002;
const SERVICE_STOP_PENDING: u32 = 0x0000_0003;
const SERVICE_RUNNING: u32 = 0x0000_0004;
const SERVICE_ACCEPT_STOP: u32 = 0x0000_0001;
const SERVICE_ACCEPT_SHUTDOWN: u32 = 0x0000_0004;
const SERVICE_CONTROL_STOP: u32 = 0x0000_0001;
const SERVICE_CONTROL_INTERROGATE: u32 = 0x0000_0004;
const SERVICE_CONTROL_SHUTDOWN: u32 = 0x0000_0005;
const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: u32 = 1063;
const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;
const NO_ERROR: u32 = 0;

type Handle = *mut c_void;
type Bool = i32;
type Dword = u32;

#[repr(C)]
struct ServiceStatus {
    service_type: Dword,
    current_state: Dword,
    controls_accepted: Dword,
    win32_exit_code: Dword,
    service_specific_exit_code: Dword,
    check_point: Dword,
    wait_hint: Dword,
}

#[repr(C)]
struct ServiceTableEntry {
    service_name: *const u16,
    service_proc: Option<extern "system" fn(Dword, *mut *mut u16)>,
}

#[link(name = "advapi32")]
extern "system" {
    fn StartServiceCtrlDispatcherW(table: *const ServiceTableEntry) -> Bool;
    fn RegisterServiceCtrlHandlerExW(
        service_name: *const u16,
        handler: extern "system" fn(Dword, Dword, *mut c_void, *mut c_void) -> Dword,
        context: *mut c_void,
    ) -> Handle;
    fn SetServiceStatus(handle: Handle, status: *const ServiceStatus) -> Bool;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetLastError() -> Dword;
}

/// True while this process runs under the Windows Service Control Manager.
static SERVICE_MODE: AtomicBool = AtomicBool::new(false);
/// Set once the SCM asks the service to stop/shut down.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Handle registered for `SetServiceStatus` (null until registered).
static STATUS_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// Last reported service state (used for `SERVICE_CONTROL_INTERROGATE`).
static CURRENT_STATE: AtomicU32 = AtomicU32::new(SERVICE_START_PENDING);
/// Monotonic checkpoint for pending transitions.
static CHECKPOINT: AtomicU32 = AtomicU32::new(0);
/// Stop notification consumed by `crate::run`'s shutdown select loop.
static SHUTDOWN: Notify = Notify::const_new();
/// Parsed CLI arguments handed from `main` to the SCM service-main callback.
static SERVICE_ARGS: Mutex<Option<Args>> = Mutex::new(None);

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Whether the current process is running in Windows service mode.
pub fn is_service_mode() -> bool {
    SERVICE_MODE.load(Ordering::SeqCst)
}

/// Resolves once the SCM requests a stop or system shutdown.
///
/// `Notify::notify_one` stores a permit, so a stop request that arrives before
/// the server loop starts waiting is not lost.
pub async fn wait_for_stop() {
    SHUTDOWN.notified().await;
}

fn report_state(state: Dword, win32_exit_code: Dword, checkpoint: Dword) {
    CURRENT_STATE.store(state, Ordering::SeqCst);
    let handle = STATUS_HANDLE.load(Ordering::SeqCst);
    if handle.is_null() {
        return;
    }
    let status = ServiceStatus {
        service_type: SERVICE_WIN32_OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        win32_exit_code,
        service_specific_exit_code: if win32_exit_code == ERROR_SERVICE_SPECIFIC_ERROR {
            1
        } else {
            0
        },
        check_point: checkpoint,
        wait_hint: if state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING {
            5_000
        } else {
            0
        },
    };
    // SAFETY: `handle` is the non-null handle returned by
    // RegisterServiceCtrlHandlerExW for this service and remains valid until
    // the service reports SERVICE_STOPPED; `status` is a valid, fully
    // initialized SERVICE_STATUS value for the duration of the call.
    unsafe {
        SetServiceStatus(handle, &status);
    }
}

extern "system" fn service_control_handler(
    control: Dword,
    _event_type: Dword,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> Dword {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            let checkpoint = CHECKPOINT.fetch_add(1, Ordering::SeqCst) + 1;
            report_state(SERVICE_STOP_PENDING, 0, checkpoint);
            SHUTDOWN.notify_one();
        }
        SERVICE_CONTROL_INTERROGATE => {
            report_state(
                CURRENT_STATE.load(Ordering::SeqCst),
                0,
                CHECKPOINT.load(Ordering::SeqCst),
            );
        }
        _ => {}
    }
    NO_ERROR
}

extern "system" fn service_main(_argc: Dword, _argv: *mut *mut u16) {
    SERVICE_MODE.store(true, Ordering::SeqCst);
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    let name = wide(SERVICE_NAME);
    // SAFETY: `name` is a NUL-terminated UTF-16 service name that outlives the
    // call; the handler has the required `extern "system"` signature.
    let handle = unsafe {
        RegisterServiceCtrlHandlerExW(name.as_ptr(), service_control_handler, std::ptr::null_mut())
    };
    if handle.is_null() {
        eprintln!("pmpd service: RegisterServiceCtrlHandlerExW failed");
        return;
    }
    STATUS_HANDLE.store(handle, Ordering::SeqCst);
    report_state(SERVICE_START_PENDING, 0, 1);

    let args = match SERVICE_ARGS.lock() {
        Ok(mut guard) => guard.take(),
        Err(_) => None,
    };
    let Some(args) = args else {
        eprintln!("pmpd service: service arguments missing");
        report_state(SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR, 0);
        STATUS_HANDLE.store(std::ptr::null_mut(), Ordering::SeqCst);
        return;
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("pmpd service: cannot start async runtime: {error}");
            report_state(SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR, 0);
            STATUS_HANDLE.store(std::ptr::null_mut(), Ordering::SeqCst);
            return;
        }
    };

    report_state(SERVICE_RUNNING, 0, 0);
    let result = runtime.block_on(crate::run(args));
    match result {
        Ok(()) => report_state(SERVICE_STOPPED, 0, 0),
        Err(error) => {
            eprintln!("pmpd service: server exited with error: {error}");
            report_state(SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR, 0);
        }
    }
    STATUS_HANDLE.store(std::ptr::null_mut(), Ordering::SeqCst);
}

/// Run `pmpd` under the Windows Service Control Manager.
///
/// Must be called from the process main thread. Returns an error when the
/// process was not started by the SCM (for example a user runs `pmpd --service`
/// interactively).
pub fn run(args: Args) -> Result<()> {
    SERVICE_MODE.store(true, Ordering::SeqCst);
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    *SERVICE_ARGS
        .lock()
        .map_err(|_| anyhow!("service argument slot is poisoned"))? = Some(args);

    let name = wide(SERVICE_NAME);
    let table = [
        ServiceTableEntry {
            service_name: name.as_ptr(),
            service_proc: Some(service_main),
        },
        ServiceTableEntry {
            service_name: std::ptr::null(),
            service_proc: None,
        },
    ];
    // SAFETY: `table` is a NUL-terminated array of service table entries whose
    // name string outlives the call; StartServiceCtrlDispatcherW blocks until
    // the service stops (service_main runs the server loop).
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        // SAFETY: GetLastError reads the calling thread's last-error value.
        let error = unsafe { GetLastError() };
        if error == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT {
            return Err(anyhow!(
                "pmpd --service must be started by the Windows Service Control Manager; \
                 run `pmpd --config <file>` for foreground mode"
            ));
        }
        return Err(anyhow!(
            "StartServiceCtrlDispatcherW failed with Win32 error {error}"
        ));
    }
    Ok(())
}
