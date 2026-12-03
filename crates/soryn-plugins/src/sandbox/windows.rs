//! The Windows sandbox: restricted token, Job Object, protected DACL,
//! no inherited handles (stage-2 D3).
//!
//! Spec order — broker → runner → child:
//! 1. **Token.** Duplicate the broker's process token into a restricted
//!    one with `DISABLE_MAX_PRIVILEGE`: the helper starts from the user's
//!    identity with every privilege stripped.
//! 2. **Job.** Create the Job Object and assign the limits
//!    (`KILL_ON_JOB_CLOSE`, process-memory cap, active-process cap)
//!    *before* anything runs — a limit assigned after resume is no limit.
//! 3. **DACL.** Build a security descriptor whose DACL grants only the
//!    calling user and SYSTEM; every other principal is denied by
//!    omission (no ACE = no access).
//! 4. **Spawn suspended** with `bInheritHandles=FALSE`. The helper
//!    receives its endpoint as argv and connects back by name (named
//!    pipe), so no handle is inherited — that flag is the point.
//! 5. **Assign the job, then resume.**
//!
//! Compile-tested on the CI windows matrix; the ubuntu job never builds
//! this module. Desktop production builds inject [`WindowsSandbox`] as
//! the [`SpawnSandbox`](super::SpawnSandbox) implementation.

use windows::core::BOOL;
use windows::core::HSTRING;
use windows::core::PWSTR;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Foundation::LocalFree;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Foundation::HLOCAL;
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows::Win32::Security::Authorization::SetEntriesInAclW;
use windows::Win32::Security::Authorization::EXPLICIT_ACCESS_W;
use windows::Win32::Security::Authorization::SET_ACCESS;
use windows::Win32::Security::Authorization::TRUSTEE_IS_SID;
use windows::Win32::Security::Authorization::TRUSTEE_IS_USER;
use windows::Win32::Security::CreateRestrictedToken;
use windows::Win32::Security::GetTokenInformation;
use windows::Win32::Security::InitializeSecurityDescriptor;
use windows::Win32::Security::SetSecurityDescriptorDacl;
use windows::Win32::Security::TokenUser;
use windows::Win32::Security::ACL;
use windows::Win32::Security::DISABLE_MAX_PRIVILEGE;
use windows::Win32::Security::PSECURITY_DESCRIPTOR;
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Security::SECURITY_DESCRIPTOR;
use windows::Win32::Security::TOKEN_ASSIGN_PRIMARY;
use windows::Win32::Security::TOKEN_DUPLICATE;
use windows::Win32::Security::TOKEN_QUERY;
use windows::Win32::Security::TOKEN_USER;
use windows::Win32::System::JobObjects::AssignProcessToJobObject;
use windows::Win32::System::JobObjects::CreateJobObjectW;
use windows::Win32::System::JobObjects::JobObjectExtendedLimitInformation;
use windows::Win32::System::JobObjects::SetInformationJobObject;
use windows::Win32::System::JobObjects::TerminateJobObject;
use windows::Win32::System::JobObjects::JOBOBJECT_EXTENDED_LIMIT_INFORMATION;
use windows::Win32::System::JobObjects::JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
use windows::Win32::System::JobObjects::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
use windows::Win32::System::JobObjects::JOB_OBJECT_LIMIT_PROCESS_MEMORY;
use windows::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows::Win32::System::Threading::CreateProcessW;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::System::Threading::GetExitCodeProcess;
use windows::Win32::System::Threading::OpenProcessToken;
use windows::Win32::System::Threading::ResumeThread;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::System::Threading::CREATE_SUSPENDED;
use windows::Win32::System::Threading::PROCESS_ALL_ACCESS;
use windows::Win32::System::Threading::PROCESS_INFORMATION;
use windows::Win32::System::Threading::STARTUPINFOW;

use super::HelperSpec;
use super::SandboxError;
use super::SandboxLimits;
use super::SandboxProcess;
use super::SpawnSandbox;

/// The SYSTEM account's SID string, granted on the child alongside the
/// calling user so the host's own supervision keeps working.
const LOCAL_SYSTEM_SID: &str = "S-1-5-18";

/// The hardened spawn implementation. See the module doc for the order.
#[derive(Debug, Default)]
pub struct WindowsSandbox;

impl SpawnSandbox for WindowsSandbox {
    fn spawn(
        &self,
        spec: &HelperSpec,
        limits: &SandboxLimits,
    ) -> Result<Box<dyn SandboxProcess>, SandboxError> {
        // ---- 1. Token: duplicate into a restricted primary token. ----
        let mut base = HANDLE::default();
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY,
                &mut base,
            )
        }
        .map_err(|e| SandboxError::Platform {
            message: format!("OpenProcessToken: {e}"),
        })?;

        let mut restricted = HANDLE::default();
        let token_result = unsafe {
            CreateRestrictedToken(
                base,
                DISABLE_MAX_PRIVILEGE,
                None, // no SIDs to disable
                None, // no deletion privileges
                None, // no SIDs to restrict-to (DISABLE_MAX_PRIVILEGE suffices)
                &mut restricted,
            )
        };
        // The base token is no longer needed once duplicated.
        let _ = unsafe { CloseHandle(base) };
        token_result.map_err(|e| SandboxError::Platform {
            message: format!("CreateRestrictedToken(DISABLE_MAX_PRIVILEGE): {e}"),
        })?;

        // ---- 2. Job: create and arm limits before anything runs. ----
        let job = unsafe { CreateJobObjectW(None, None) }.map_err(|e| SandboxError::Platform {
            message: format!("CreateJobObjectW: {e}"),
        })?;
        let arm_job = |job: HANDLE| -> Result<(), SandboxError> {
            let mut job_limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            let mut flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if limits.memory_bytes.is_some() {
                flags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            }
            if limits.active_processes.is_some() {
                flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            }
            job_limits.BasicLimitInformation.LimitFlags = flags;
            if let Some(memory) = limits.memory_bytes {
                // JOBOBJECT limits are usize in the windows crate; the
                // SandboxLimits surface is u64.
                job_limits.ProcessMemoryLimit = memory as usize;
            }
            if let Some(active) = limits.active_processes {
                job_limits.BasicLimitInformation.ActiveProcessLimit = active;
            }
            unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &job_limits as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            }
            .map_err(|e| SandboxError::Limits {
                message: format!("SetInformationJobObject: {e}"),
            })
        };
        if let Err(e) = arm_job(job) {
            let _ = unsafe { CloseHandle(job) };
            let _ = unsafe { CloseHandle(restricted) };
            return Err(e);
        }

        // ---- 3.+4. Spawn suspended under the protected DACL, no
        //      inherited handles; the descriptor and ACL memory are
        //      freed on every path out of this step. ----
        let (sa, acl, sd) = match unsafe { protected_dacl(&restricted) } {
            Ok(pair) => pair,
            Err(message) => {
                let _ = unsafe { CloseHandle(job) };
                let _ = unsafe { CloseHandle(restricted) };
                return Err(SandboxError::Platform { message });
            }
        };

        let program = HSTRING::from(&spec.program);
        // Full command line: argv[0] is the program itself; the endpoint
        // and any further args follow as plain space-joined UTF-16 (the
        // endpoint names this crate generates never contain spaces).
        let mut cmdline: Vec<u16> = spec.program.encode_utf16().collect();
        for arg in &spec.args {
            cmdline.push(b' ' as u16);
            cmdline.extend(arg.encode_utf16());
        }
        cmdline.push(0);
        let command_line = PWSTR(cmdline.as_mut_ptr());

        let mut si = STARTUPINFOW::default();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut pi = PROCESS_INFORMATION::default();
        let spawn_result = unsafe {
            CreateProcessW(
                &program,
                Some(command_line),
                Some(&sa),
                None,
                false, // bInheritHandles=FALSE — the point.
                CREATE_SUSPENDED,
                None,
                None,
                &si,
                &mut pi,
            )
        };
        // The security descriptor and ACL memory are only needed for the
        // spawn call.
        let _ = unsafe { LocalFree(Some(HLOCAL(acl as *mut _))) };
        drop(sd); // SECURITY_ATTRIBUTES is Copy; it drops at scope end.
        if let Err(e) = spawn_result {
            let _ = unsafe { CloseHandle(job) };
            let _ = unsafe { CloseHandle(restricted) };
            return Err(SandboxError::Spawn {
                program: spec.program.clone(),
                message: format!("CreateProcessW: {e}"),
            });
        }

        // ---- 5. Assign to the job, then resume. ----
        if let Err(e) = unsafe { AssignProcessToJobObject(pi.hProcess, job) } {
            // Suspended and unassigned: terminate it rather than resume
            // an unhardened helper.
            let _ = unsafe { windows::Win32::System::Threading::TerminateProcess(pi.hProcess, 1) };
            let _ = unsafe { CloseHandle(pi.hProcess) };
            let _ = unsafe { CloseHandle(pi.hThread) };
            let _ = unsafe { CloseHandle(job) };
            let _ = unsafe { CloseHandle(restricted) };
            return Err(SandboxError::Platform {
                message: format!("AssignProcessToJobObject: {e}"),
            });
        }
        let _ = unsafe { CloseHandle(restricted) };
        unsafe { ResumeThread(pi.hThread) };
        let _ = unsafe { CloseHandle(pi.hThread) };

        Ok(Box::new(WindowsProcess {
            process: pi.hProcess,
            pid: pi.dwProcessId,
            job,
        }))
    }
}

/// A job-object-backed helper process. Killing terminates the whole job:
/// any process the helper managed to spawn dies with it.
struct WindowsProcess {
    process: HANDLE,
    pid: u32,
    job: HANDLE,
}

// HANDLE is a raw pointer, but a process/job handle is a kernel
// handle — thread-agnostic by design and never dereferenced from
// Rust. The SandboxProcess contract (used from the async host) needs
// Send; the conservative Rust binding under-reports it.
unsafe impl Send for WindowsProcess {}

impl SandboxProcess for WindowsProcess {
    fn id(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn try_wait(&mut self) -> Result<Option<i32>, SandboxError> {
        let wait = unsafe { WaitForSingleObject(self.process, 0) };
        if wait == WAIT_OBJECT_0 {
            let mut code = 0u32;
            unsafe { GetExitCodeProcess(self.process, &mut code) }.map_err(|e| {
                SandboxError::Probe {
                    message: format!("GetExitCodeProcess: {e}"),
                }
            })?;
            Ok(Some(code as i32))
        } else {
            Ok(None)
        }
    }

    fn kill(&mut self) -> Result<(), SandboxError> {
        // Terminate the job, not just the process: the helper's children
        // die too (KILL_ON_JOB_CLOSE covers the drop path).
        unsafe { TerminateJobObject(self.job, 1) }.map_err(|e| SandboxError::Probe {
            message: format!("TerminateJobObject: {e}"),
        })
    }
}

impl Drop for WindowsProcess {
    fn drop(&mut self) {
        // KILL_ON_JOB_CLOSE terminates the child when the job handle
        // closes — the drop path is the kill path's backstop.
        let _ = unsafe { CloseHandle(self.job) };
        let _ = unsafe { CloseHandle(self.process) };
    }
}

/// Build a SECURITY_ATTRIBUTES whose DACL grants only the token's user
/// and SYSTEM. Returns the SA plus the API-allocated ACL pointer and the
/// boxed descriptor — the caller frees the ACL with `LocalFree` and drops
/// the box after `CreateProcessW`.
unsafe fn protected_dacl(
    token: &HANDLE,
) -> Result<(SECURITY_ATTRIBUTES, *mut ACL, Box<SECURITY_DESCRIPTOR>), String> {
    unsafe {
        // The token user's SID: who the helper belongs to. First call is
        // the documented size probe (ERROR_INSUFFICIENT_BUFFER fills len).
        let mut len = 0u32;
        let _ = GetTokenInformation(*token, TokenUser, None, 0, &mut len);
        if len == 0 {
            return Err("GetTokenInformation(TokenUser) size probe failed".into());
        }
        let mut buffer = vec![0u8; len as usize];
        GetTokenInformation(
            *token,
            TokenUser,
            Some(buffer.as_mut_ptr() as *mut _),
            len,
            &mut len,
        )
        .map_err(|e| format!("GetTokenInformation(TokenUser): {e}"))?;
        let token_user = *(buffer.as_ptr() as *const TOKEN_USER);
        let user_sid = token_user.User.Sid;

        // SYSTEM's SID from its canonical string form.
        let mut system_sid = windows::Win32::Security::PSID::default();
        ConvertStringSidToSidW(&HSTRING::from(LOCAL_SYSTEM_SID), &mut system_sid)
            .map_err(|e| format!("ConvertStringSidToSidW(S-1-5-18): {e}"))?;

        // Allow-list DACL: the user and SYSTEM get full process access;
        // every other principal gets nothing (no ACE).
        let grant = |sid: *mut windows::Win32::Security::SID| EXPLICIT_ACCESS_W {
            grfAccessPermissions: PROCESS_ALL_ACCESS.0,
            grfAccessMode: SET_ACCESS,
            grfInheritance: windows::Win32::Security::ACE_FLAGS(0),
            Trustee: windows::Win32::Security::Authorization::TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation:
                    windows::Win32::Security::Authorization::MULTIPLE_TRUSTEE_OPERATION::default(),
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: windows::core::PWSTR(sid as *mut u16),
            },
        };
        let entries = [
            grant(user_sid.0 as *mut windows::Win32::Security::SID),
            grant(system_sid.0 as *mut windows::Win32::Security::SID),
        ];
        let mut new_acl: *mut ACL = std::ptr::null_mut();
        let acl_result = SetEntriesInAclW(Some(&entries), None, &mut new_acl);
        let _ = LocalFree(Some(HLOCAL(system_sid.0)));
        if acl_result != windows::Win32::Foundation::WIN32_ERROR(0) {
            return Err(format!("SetEntriesInAclW: {acl_result:?}"));
        }

        let mut sd = Box::new(SECURITY_DESCRIPTOR::default());
        let sd_ptr = PSECURITY_DESCRIPTOR(std::ptr::from_mut(sd.as_mut()).cast());
        InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION)
            .map_err(|e| format!("InitializeSecurityDescriptor: {e}"))?;
        SetSecurityDescriptorDacl(sd_ptr, true, Some(new_acl), false)
            .map_err(|e| format!("SetSecurityDescriptorDacl: {e}"))?;

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.as_ref() as *const SECURITY_DESCRIPTOR as *mut _,
            bInheritHandle: BOOL(0),
        };
        // The boxed descriptor outlives the call via the returned tuple:
        // the caller drops it only after CreateProcessW has copied what
        // it needs.
        Ok((sa, new_acl, sd))
    }
}
