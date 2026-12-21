use thiserror::Error;
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;

const SINGLE_INSTANCE_MUTEX_NAME: windows::core::PCWSTR = w!("Local\\AuraBar_SingleInstance_Mutex");

#[derive(Debug, Error)]
pub enum SingleInstanceError {
    #[error("AuraBar is already running in this session")]
    AlreadyRunning,
    #[error("failed to create single-instance mutex: {0}")]
    Win32(#[from] windows::core::Error),
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    pub fn acquire() -> Result<Self, SingleInstanceError> {
        // SAFETY: Named session-local mutex with static null-terminated UTF-16 name.
        let handle = unsafe { CreateMutexW(None, false, SINGLE_INSTANCE_MUTEX_NAME)? };
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(SingleInstanceError::AlreadyRunning);
        }
        Ok(Self { handle })
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}
