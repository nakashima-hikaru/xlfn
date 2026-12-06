//! The Win32 functions used to load an XLL and observe the process.

use std::ffi::c_void;

pub type Handle = *mut c_void;
pub type Module = *mut c_void;

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct FileTime {
    pub low: u32,
    pub high: u32,
}

impl FileTime {
    /// FILETIME counts 100-nanosecond intervals.
    pub fn seconds(self) -> f64 {
        ((u64::from(self.high) << 32) | u64::from(self.low)) as f64 * 1e-7
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct ProcessMemoryCountersEx {
    pub cb: u32,
    pub page_fault_count: u32,
    pub peak_working_set_size: usize,
    pub working_set_size: usize,
    pub quota_peak_paged_pool_usage: usize,
    pub quota_paged_pool_usage: usize,
    pub quota_peak_non_paged_pool_usage: usize,
    pub quota_non_paged_pool_usage: usize,
    pub pagefile_usage: usize,
    pub peak_pagefile_usage: usize,
    pub private_usage: usize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct ThreadEntry32 {
    pub size: u32,
    pub usage: u32,
    pub thread_id: u32,
    pub owner_process_id: u32,
    pub base_priority: i32,
    pub delta_priority: i32,
    pub flags: u32,
}

pub const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
pub const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
pub const SEM_FAILCRITICALERRORS: u32 = 0x0001;
pub const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn LoadLibraryW(file_name: *const u16) -> Module;
    pub fn GetProcAddress(module: Module, name: *const u8) -> *mut c_void;
    pub fn GetLastError() -> u32;
    pub fn GetCurrentProcess() -> Handle;
    pub fn GetCurrentProcessId() -> u32;
    pub fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
    pub fn CloseHandle(handle: Handle) -> i32;
    pub fn SetErrorMode(mode: u32) -> u32;
    pub fn GetProcessTimes(
        process: Handle,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    pub fn K32GetProcessMemoryInfo(
        process: Handle,
        counters: *mut ProcessMemoryCountersEx,
        size: u32,
    ) -> i32;
    pub fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
    pub fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
    pub fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
}

#[link(name = "ole32")]
unsafe extern "system" {
    pub fn OleInitialize(reserved: *mut c_void) -> i32;
}
