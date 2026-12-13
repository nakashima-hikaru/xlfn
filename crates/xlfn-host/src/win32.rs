#![allow(
    non_snake_case,
    non_upper_case_globals,
    non_camel_case_types,
    dead_code,
    unreachable_pub,
    clippy::all,
    reason = "Generated code from windows-bindgen"
)]

windows_link::link!("kernel32.dll" "system" fn CloseHandle(hobject : HANDLE) -> BOOL);
windows_link::link!("ole32.dll" "system" fn CoCreateGuid(pguid : *mut GUID) -> HRESULT);
windows_link::link!("ole32.dll" "system" fn CoCreateInstance(rclsid : *const IID, punkouter : LPUNKNOWN, dwclscontext : DWORD, riid : *const IID, ppv : *mut LPVOID) -> HRESULT);
windows_link::link!("ole32.dll" "system" fn CoInitializeEx(pvreserved : LPVOID, dwcoinit : DWORD) -> HRESULT);
windows_link::link!("ole32.dll" "system" fn CoTaskMemFree(pv : LPVOID));
windows_link::link!("ole32.dll" "system" fn CoUninitialize());
windows_link::link!("ole32.dll" "system" fn CoWaitForMultipleHandles(dwflags : DWORD, dwtimeout : DWORD, chandles : ULONG, phandles : LPHANDLE, lpdwindex : LPDWORD) -> HRESULT);
windows_link::link!("advapi32.dll" "system" fn ConvertSecurityDescriptorToStringSecurityDescriptorW(securitydescriptor : PSECURITY_DESCRIPTOR, requestedstringsdrevision : DWORD, securityinformation : SECURITY_INFORMATION, stringsecuritydescriptor : *mut PWSTR, stringsecuritydescriptorlen : PULONG) -> BOOL);
windows_link::link!("advapi32.dll" "system" fn ConvertSidToStringSidW(sid : PSID, stringsid : *mut PWSTR) -> BOOL);
windows_link::link!("advapi32.dll" "system" fn ConvertStringSecurityDescriptorToSecurityDescriptorW(stringsecuritydescriptor : PCWSTR, stringsdrevision : DWORD, securitydescriptor : *mut PSECURITY_DESCRIPTOR, securitydescriptorsize : PULONG) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn CreateEventW(lpeventattributes : LPSECURITY_ATTRIBUTES, bmanualreset : BOOL, binitialstate : BOOL, lpname : PCWSTR) -> HANDLE);
windows_link::link!("kernel32.dll" "system" fn CreateMutexW(lpmutexattributes : LPSECURITY_ATTRIBUTES, binitialowner : BOOL, lpname : PCWSTR) -> HANDLE);
windows_link::link!("kernel32.dll" "system" fn DuplicateHandle(hsourceprocesshandle : HANDLE, hsourcehandle : HANDLE, htargetprocesshandle : HANDLE, lptargethandle : LPHANDLE, dwdesiredaccess : DWORD, binherithandle : BOOL, dwoptions : DWORD) -> BOOL);
windows_link::link!("advapi32.dll" "system" fn EqualSid(psid1 : PSID, psid2 : PSID) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn FreeLibrary(hlibmodule : HMODULE) -> BOOL);
windows_link::link!("advapi32.dll" "system" fn GetAce(pacl : PACL, dwaceindex : DWORD, pace : *mut LPVOID) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn GetCurrentProcess() -> HANDLE);
windows_link::link!("kernel32.dll" "system" fn GetCurrentThread() -> HANDLE);
windows_link::link!("kernel32.dll" "system" fn GetFileInformationByHandle(hfile : HANDLE, lpfileinformation : LPBY_HANDLE_FILE_INFORMATION) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn GetLastError() -> DWORD);
windows_link::link!("kernel32.dll" "system" fn GetModuleHandleExW(dwflags : DWORD, lpmodulename : PCWSTR, phmodule : *mut HMODULE) -> BOOL);
windows_link::link!("advapi32.dll" "system" fn GetSecurityDescriptorSacl(psecuritydescriptor : PSECURITY_DESCRIPTOR, lpbsaclpresent : LPBOOL, psacl : *mut PACL, lpbsacldefaulted : LPBOOL) -> BOOL);
windows_link::link!("advapi32.dll" "system" fn GetSecurityInfo(handle : HANDLE, objecttype : SE_OBJECT_TYPE, securityinfo : SECURITY_INFORMATION, ppsidowner : *mut PSID, ppsidgroup : *mut PSID, ppdacl : *mut PACL, ppsacl : *mut PACL, ppsecuritydescriptor : *mut PSECURITY_DESCRIPTOR) -> DWORD);
windows_link::link!("advapi32.dll" "system" fn GetTokenInformation(tokenhandle : HANDLE, tokeninformationclass : TOKEN_INFORMATION_CLASS, tokeninformation : LPVOID, tokeninformationlength : DWORD, returnlength : PDWORD) -> BOOL);
windows_link::link!("advapi32.dll" "system" fn IsValidSid(psid : PSID) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn LocalFree(hmem : HLOCAL) -> HLOCAL);
windows_link::link!("advapi32.dll" "system" fn OpenProcessToken(processhandle : HANDLE, desiredaccess : DWORD, tokenhandle : PHANDLE) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn OutputDebugStringW(lpoutputstring : PCWSTR));
windows_link::link!("advapi32.dll" "system" fn RegCloseKey(hkey : HKEY) -> LSTATUS);
windows_link::link!("advapi32.dll" "system" fn RegCreateKeyExW(hkey : HKEY, lpsubkey : PCWSTR, reserved : DWORD, lpclass : PCWSTR, dwoptions : DWORD, samdesired : REGSAM, lpsecurityattributes : LPSECURITY_ATTRIBUTES, phkresult : PHKEY, lpdwdisposition : LPDWORD) -> LSTATUS);
windows_link::link!("advapi32.dll" "system" fn RegDeleteTreeW(hkey : HKEY, lpsubkey : PCWSTR) -> LSTATUS);
windows_link::link!("advapi32.dll" "system" fn RegEnumKeyExW(hkey : HKEY, dwindex : DWORD, lpname : PWSTR, lpcchname : LPDWORD, lpreserved : LPDWORD, lpclass : PWSTR, lpcchclass : LPDWORD, lpftlastwritetime : PFILETIME) -> LSTATUS);
windows_link::link!("advapi32.dll" "system" fn RegOpenKeyExW(hkey : HKEY, lpsubkey : PCWSTR, uloptions : DWORD, samdesired : REGSAM, phkresult : PHKEY) -> LSTATUS);
windows_link::link!("advapi32.dll" "system" fn RegQueryValueExW(hkey : HKEY, lpvaluename : PCWSTR, lpreserved : LPDWORD, lptype : LPDWORD, lpdata : LPBYTE, lpcbdata : LPDWORD) -> LSTATUS);
windows_link::link!("advapi32.dll" "system" fn RegSetValueExW(hkey : HKEY, lpvaluename : PCWSTR, reserved : DWORD, dwtype : DWORD, lpdata : *const BYTE, cbdata : DWORD) -> LSTATUS);
windows_link::link!("kernel32.dll" "system" fn ReleaseMutex(hmutex : HANDLE) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn ResetEvent(hevent : HANDLE) -> BOOL);
windows_link::link!("shell32.dll" "system" fn SHGetKnownFolderPath(rfid : *const KNOWNFOLDERID, dwflags : DWORD, htoken : HANDLE, ppszpath : *mut PWSTR) -> HRESULT);
windows_link::link!("oleaut32.dll" "system" fn SafeArrayAccessData(psa : *const SAFEARRAY, ppvdata : *mut *mut core::ffi::c_void) -> HRESULT);
windows_link::link!("oleaut32.dll" "system" fn SafeArrayCreate(vt : VARTYPE, cdims : UINT, rgsabound : *const SAFEARRAYBOUND) -> *mut SAFEARRAY);
windows_link::link!("oleaut32.dll" "system" fn SafeArrayDestroy(psa : *const SAFEARRAY) -> HRESULT);
windows_link::link!("oleaut32.dll" "system" fn SafeArrayGetDim(psa : *const SAFEARRAY) -> UINT);
windows_link::link!("oleaut32.dll" "system" fn SafeArrayGetElement(psa : *const SAFEARRAY, rgindices : *mut LONG, pv : *mut core::ffi::c_void) -> HRESULT);
windows_link::link!("oleaut32.dll" "system" fn SafeArrayGetLBound(psa : *const SAFEARRAY, ndim : UINT, pllbound : *mut LONG) -> HRESULT);
windows_link::link!("oleaut32.dll" "system" fn SafeArrayGetUBound(psa : *const SAFEARRAY, ndim : UINT, plubound : *mut LONG) -> HRESULT);
windows_link::link!("oleaut32.dll" "system" fn SafeArrayGetVartype(psa : *const SAFEARRAY, pvt : *mut VARTYPE) -> HRESULT);
windows_link::link!("oleaut32.dll" "system" fn SafeArrayPutElement(psa : *const SAFEARRAY, rgindices : *mut LONG, pv : *const core::ffi::c_void) -> HRESULT);
windows_link::link!("oleaut32.dll" "system" fn SafeArrayUnaccessData(psa : *const SAFEARRAY) -> HRESULT);
windows_link::link!("kernel32.dll" "system" fn SetEvent(hevent : HANDLE) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn SetFileInformationByHandle(hfile : HANDLE, fileinformationclass : FILE_INFO_BY_HANDLE_CLASS, lpfileinformation : LPVOID, dwbuffersize : DWORD) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn SetLastError(dwerrcode : DWORD));
windows_link::link!("oleaut32.dll" "system" fn SysAllocStringLen(strin : *const OLECHAR, ui : UINT) -> BSTR);
windows_link::link!("oleaut32.dll" "system" fn SysFreeString(bstrstring : BSTR));
windows_link::link!("oleaut32.dll" "system" fn SysStringLen(pbstr : BSTR) -> UINT);
windows_link::link!("oleaut32.dll" "system" fn VariantClear(pvarg : *mut VARIANTARG) -> HRESULT);
windows_link::link!("kernel32.dll" "system" fn VirtualQuery(lpaddress : LPCVOID, lpbuffer : PMEMORY_BASIC_INFORMATION, dwlength : SIZE_T) -> SIZE_T);
windows_link::link!("kernel32.dll" "system" fn WaitForSingleObject(hhandle : HANDLE, dwmilliseconds : DWORD) -> DWORD);
pub type ACCESS_MASK = u32;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ACE_HEADER {
    pub AceType: BYTE,
    pub AceFlags: BYTE,
    pub AceSize: WORD,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ACL {
    pub AclRevision: BYTE,
    pub Sbz1: BYTE,
    pub AclSize: WORD,
    pub AceCount: WORD,
    pub Sbz2: WORD,
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct ARRAYDESC {
    pub tdescElem: TYPEDESC,
    pub cDims: USHORT,
    pub rgbounds: [SAFEARRAYBOUND; 1],
}
impl Default for ARRAYDESC {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub union BINDPTR {
    pub lpfuncdesc: *mut FUNCDESC,
    pub lpvardesc: *mut VARDESC,
    pub lptcomp: *mut core::ffi::c_void,
}
impl Default for BINDPTR {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub type BOOL = i32;
pub type BOOLEAN = u8;
pub type BSTR = *const u16;
pub type BYTE = u8;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BY_HANDLE_FILE_INFORMATION {
    pub dwFileAttributes: DWORD,
    pub ftCreationTime: FILETIME,
    pub ftLastAccessTime: FILETIME,
    pub ftLastWriteTime: FILETIME,
    pub dwVolumeSerialNumber: DWORD,
    pub nFileSizeHigh: DWORD,
    pub nFileSizeLow: DWORD,
    pub nNumberOfLinks: DWORD,
    pub nFileIndexHigh: DWORD,
    pub nFileIndexLow: DWORD,
}
pub type CALLCONV = i32;
pub const CC_CDECL: CALLCONV = 1;
pub const CC_FASTCALL: CALLCONV = 0;
pub const CC_FPFASTCALL: CALLCONV = 5;
pub const CC_MACPASCAL: CALLCONV = 3;
pub const CC_MAX: CALLCONV = 9;
pub const CC_MPWCDECL: CALLCONV = 7;
pub const CC_MPWPASCAL: CALLCONV = 8;
pub const CC_MSCPASCAL: CALLCONV = 2;
pub const CC_PASCAL: CALLCONV = 2;
pub const CC_STDCALL: CALLCONV = 4;
pub const CC_SYSCALL: CALLCONV = 6;
pub type CHAR = i8;
pub const CLASS_E_CLASSNOTAVAILABLE: HRESULT = 0x80040111_u32 as _;
pub const CLASS_E_NOAGGREGATION: HRESULT = 0x80040110_u32 as _;
pub type CLSCTX = i32;
pub const CLSCTX_INPROC_SERVER: CLSCTX = 1;
pub type COINIT = i32;
pub const COINIT_MULTITHREADED: COINIT = 0;
pub const COWAIT_DISPATCH_CALLS: COWAIT_FLAGS = 8;
pub type COWAIT_FLAGS = i32;
pub const CO_E_SERVER_STOPPING: HRESULT = 0x80080008_u32 as _;
#[repr(C)]
#[derive(Clone, Copy)]
pub union CY {
    pub Anonymous: CY_0,
    pub int64: LONGLONG,
}
impl Default for CY {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CY_0 {
    pub Lo: ULONG,
    pub Hi: LONG,
}
pub const DACL_SECURITY_INFORMATION: i32 = 4;
pub type DATE = f64;
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DECIMAL {
    pub wReserved: USHORT,
    pub Anonymous: DECIMAL_0,
    pub Hi32: ULONG,
    pub Anonymous2: DECIMAL_1,
}
impl Default for DECIMAL {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Clone, Copy)]
pub union DECIMAL_0 {
    pub Anonymous: DECIMAL_0_0,
    pub signscale: USHORT,
}
impl Default for DECIMAL_0 {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DECIMAL_0_0 {
    pub scale: BYTE,
    pub sign: BYTE,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub union DECIMAL_1 {
    pub Anonymous: DECIMAL_1_0,
    pub Lo64: ULONGLONG,
}
impl Default for DECIMAL_1 {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DECIMAL_1_0 {
    pub Lo32: ULONG,
    pub Mid32: ULONG,
}
pub const DELETE: i32 = 65536;
pub type DESCKIND = i32;
pub const DESCKIND_FUNCDESC: DESCKIND = 1;
pub const DESCKIND_IMPLICITAPPOBJ: DESCKIND = 4;
pub const DESCKIND_MAX: DESCKIND = 5;
pub const DESCKIND_NONE: DESCKIND = 0;
pub const DESCKIND_TYPECOMP: DESCKIND = 3;
pub const DESCKIND_VARDESC: DESCKIND = 2;
pub const DISPATCH_METHOD: i32 = 1;
pub type DISPID = i32;
pub const DISPID_UNKNOWN: i32 = -1;
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct DISPPARAMS {
    pub rgvarg: *mut VARIANTARG,
    pub rgdispidNamedArgs: *mut DISPID,
    pub cArgs: UINT,
    pub cNamedArgs: UINT,
}
impl Default for DISPPARAMS {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub const DISP_E_BADINDEX: HRESULT = 0x8002000B_u32 as _;
pub const DISP_E_BADPARAMCOUNT: HRESULT = 0x8002000E_u32 as _;
pub const DISP_E_MEMBERNOTFOUND: HRESULT = 0x80020003_u32 as _;
pub const DISP_E_PARAMNOTFOUND: HRESULT = 0x80020004_u32 as _;
pub const DISP_E_TYPEMISMATCH: HRESULT = 0x80020005_u32 as _;
pub const DISP_E_UNKNOWNINTERFACE: HRESULT = 0x80020001_u32 as _;
pub const DISP_E_UNKNOWNNAME: HRESULT = 0x80020006_u32 as _;
pub type DOUBLE = f64;
pub type DWORD = u32;
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct ELEMDESC {
    pub tdesc: TYPEDESC,
    pub Anonymous: ELEMDESC_0,
}
impl Default for ELEMDESC {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub union ELEMDESC_0 {
    pub idldesc: IDLDESC,
    pub paramdesc: PARAMDESC,
}
impl Default for ELEMDESC_0 {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub const ERROR_FILE_NOT_FOUND: i32 = 2;
pub const ERROR_INVALID_FUNCTION: i32 = 1;
pub const ERROR_INVALID_PARAMETER: i32 = 87;
pub const ERROR_NOT_SUPPORTED: i32 = 50;
pub const ERROR_NO_MORE_ITEMS: i32 = 259;
pub const ERROR_SUCCESS: i32 = 0;
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct EXCEPINFO {
    pub wCode: WORD,
    pub wReserved: WORD,
    pub bstrSource: BSTR,
    pub bstrDescription: BSTR,
    pub bstrHelpFile: BSTR,
    pub dwHelpContext: DWORD,
    pub pvReserved: PVOID,
    pub pfnDeferredFillIn: Option<unsafe extern "system" fn(*mut Self) -> HRESULT>,
    pub scode: SCODE,
}
impl Default for EXCEPINFO {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub const E_FAIL: HRESULT = 0x80004005_u32 as _;
pub const E_INVALIDARG: HRESULT = 0x80070057_u32 as _;
pub const E_NOINTERFACE: HRESULT = 0x80004002_u32 as _;
pub const E_NOTIMPL: HRESULT = 0x80004001_u32 as _;
pub const E_OUTOFMEMORY: HRESULT = 0x8007000E_u32 as _;
pub const E_POINTER: HRESULT = 0x80004003_u32 as _;
pub const E_UNEXPECTED: HRESULT = 0x8000FFFF_u32 as _;
pub const FADF_BSTR: i32 = 256;
pub const FADF_DISPATCH: i32 = 1024;
pub const FADF_HAVEIID: i32 = 64;
pub const FADF_RECORD: i32 = 32;
pub const FADF_UNKNOWN: i32 = 512;
pub const FADF_VARIANT: i32 = 2048;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FILETIME {
    pub dwLowDateTime: DWORD,
    pub dwHighDateTime: DWORD,
}
pub const FILE_ATTRIBUTE_REPARSE_POINT: i32 = 1024;
pub const FILE_DISPOSITION_FLAG_DELETE: i32 = 1;
pub const FILE_DISPOSITION_FLAG_POSIX_SEMANTICS: i32 = 2;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FILE_DISPOSITION_INFO {
    pub DeleteFile: BOOLEAN,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FILE_DISPOSITION_INFO_EX {
    pub Flags: DWORD,
}
pub const FILE_FLAG_BACKUP_SEMANTICS: i32 = 33554432;
pub const FILE_FLAG_OPEN_REPARSE_POINT: i32 = 2097152;
pub type FILE_INFO_BY_HANDLE_CLASS = i32;
pub const FILE_READ_ATTRIBUTES: i32 = 128;
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FILE_RENAME_INFO {
    pub Anonymous: FILE_RENAME_INFO_0,
    pub RootDirectory: HANDLE,
    pub FileNameLength: DWORD,
    pub FileName: [WCHAR; 1],
}
impl Default for FILE_RENAME_INFO {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Clone, Copy)]
pub union FILE_RENAME_INFO_0 {
    pub ReplaceIfExists: BOOLEAN,
    pub Flags: DWORD,
}
impl Default for FILE_RENAME_INFO_0 {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub const FILE_SHARE_DELETE: i32 = 4;
pub const FILE_SHARE_READ: i32 = 1;
pub const FILE_SHARE_WRITE: i32 = 2;
pub const FILE_TRAVERSE: i32 = 32;
pub type FLOAT = f32;
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct FUNCDESC {
    pub memid: MEMBERID,
    pub lprgscode: *mut SCODE,
    pub lprgelemdescParam: *mut ELEMDESC,
    pub funckind: FUNCKIND,
    pub invkind: INVOKEKIND,
    pub callconv: CALLCONV,
    pub cParams: SHORT,
    pub cParamsOpt: SHORT,
    pub oVft: SHORT,
    pub cScodes: SHORT,
    pub elemdescFunc: ELEMDESC,
    pub wFuncFlags: WORD,
}
impl Default for FUNCDESC {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub type FUNCFLAGS = i32;
pub const FUNCFLAG_FBINDABLE: FUNCFLAGS = 4;
pub const FUNCFLAG_FDEFAULTBIND: FUNCFLAGS = 32;
pub const FUNCFLAG_FDEFAULTCOLLELEM: FUNCFLAGS = 256;
pub const FUNCFLAG_FDISPLAYBIND: FUNCFLAGS = 16;
pub const FUNCFLAG_FHIDDEN: FUNCFLAGS = 64;
pub const FUNCFLAG_FIMMEDIATEBIND: FUNCFLAGS = 4096;
pub const FUNCFLAG_FNONBROWSABLE: FUNCFLAGS = 1024;
pub const FUNCFLAG_FREPLACEABLE: FUNCFLAGS = 2048;
pub const FUNCFLAG_FREQUESTEDIT: FUNCFLAGS = 8;
pub const FUNCFLAG_FRESTRICTED: FUNCFLAGS = 1;
pub const FUNCFLAG_FSOURCE: FUNCFLAGS = 2;
pub const FUNCFLAG_FUIDEFAULT: FUNCFLAGS = 512;
pub const FUNCFLAG_FUSESGETLASTERROR: FUNCFLAGS = 128;
pub type FUNCKIND = i32;
pub const FUNC_DISPATCH: FUNCKIND = 4;
pub const FUNC_NONVIRTUAL: FUNCKIND = 2;
pub const FUNC_PUREVIRTUAL: FUNCKIND = 1;
pub const FUNC_STATIC: FUNCKIND = 3;
pub const FUNC_VIRTUAL: FUNCKIND = 0;
pub const FileDispositionInfo: FILE_INFO_BY_HANDLE_CLASS = 4;
pub const FileDispositionInfoEx: FILE_INFO_BY_HANDLE_CLASS = 21;
pub const FileRenameInfo: FILE_INFO_BY_HANDLE_CLASS = 3;
pub const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: i32 = 4;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct GUID {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}
pub type HANDLE = *mut core::ffi::c_void;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HINSTANCE__ {
    pub unused: i32,
}
pub type HKEY = *mut HKEY__;
pub const HKEY_CURRENT_USER: HKEY = -2147483647 as _;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HKEY__ {
    pub unused: i32,
}
pub type HLOCAL = *mut core::ffi::c_void;
pub type HMODULE = *mut HINSTANCE__;
pub type HREFTYPE = u32;
pub type HRESULT = i32;
#[repr(C, packed(8))]
#[derive(Clone, Copy, Default)]
pub struct IDLDESC {
    pub dwReserved: ULONG_PTR,
    pub wIDLFlags: USHORT,
}
pub const IID_IDispatch: GUID = GUID {
    data1: 0x00020400,
    data2: 0x0000,
    data3: 0x0000,
    data4: [192, 0, 0, 0, 0, 0, 0, 70],
};
#[repr(C)]
pub struct IDispatch_Vtbl {
    pub base__: IUnknown_Vtbl,
    GetTypeInfoCount: usize,
    GetTypeInfo: usize,
    GetIDsOfNames: usize,
    Invoke: usize,
}
pub type IID = GUID;
pub const INFINITE: u32 = 4294967295;
pub type INT = i32;
pub type INVOKEKIND = i32;
pub const INVOKE_FUNC: INVOKEKIND = 1;
pub const INVOKE_PROPERTYGET: INVOKEKIND = 2;
pub const INVOKE_PROPERTYPUT: INVOKEKIND = 4;
pub const INVOKE_PROPERTYPUTREF: INVOKEKIND = 8;
pub const IID_IRecordInfo: GUID = GUID {
    data1: 0x0000002f,
    data2: 0x0000,
    data3: 0x0000,
    data4: [192, 0, 0, 0, 0, 0, 0, 70],
};
#[repr(C)]
pub struct IRecordInfo_Vtbl {
    pub base__: IUnknown_Vtbl,
    RecordInit: usize,
    RecordClear: usize,
    RecordCopy: usize,
    GetGuid: usize,
    GetName: usize,
    GetSize: usize,
    GetTypeInfo: usize,
    GetField: usize,
    GetFieldNoCopy: usize,
    PutField: usize,
    PutFieldNoCopy: usize,
    GetFieldNames: usize,
    IsMatchingType: usize,
    RecordCreate: usize,
    RecordCreateCopy: usize,
    RecordDestroy: usize,
}
pub const IID_ITypeComp: GUID = GUID {
    data1: 0x00020403,
    data2: 0x0000,
    data3: 0x0000,
    data4: [192, 0, 0, 0, 0, 0, 0, 70],
};
#[repr(C)]
pub struct ITypeComp_Vtbl {
    pub base__: IUnknown_Vtbl,
    pub Bind: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        LPOLESTR,
        ULONG,
        WORD,
        *mut *mut core::ffi::c_void,
        *mut DESCKIND,
        *mut BINDPTR,
    ) -> HRESULT,
    pub BindType: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        LPOLESTR,
        ULONG,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> HRESULT,
}
pub const IID_ITypeInfo: GUID = GUID {
    data1: 0x00020401,
    data2: 0x0000,
    data3: 0x0000,
    data4: [192, 0, 0, 0, 0, 0, 0, 70],
};
#[repr(C)]
pub struct ITypeInfo_Vtbl {
    pub base__: IUnknown_Vtbl,
    pub GetTypeAttr:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut *mut TYPEATTR) -> HRESULT,
    pub GetTypeComp:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut *mut core::ffi::c_void) -> HRESULT,
    pub GetFuncDesc:
        unsafe extern "system" fn(*mut core::ffi::c_void, UINT, *mut *mut FUNCDESC) -> HRESULT,
    pub GetVarDesc:
        unsafe extern "system" fn(*mut core::ffi::c_void, UINT, *mut *mut VARDESC) -> HRESULT,
    pub GetNames: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MEMBERID,
        *mut BSTR,
        UINT,
        *mut UINT,
    ) -> HRESULT,
    pub GetRefTypeOfImplType:
        unsafe extern "system" fn(*mut core::ffi::c_void, UINT, *mut HREFTYPE) -> HRESULT,
    pub GetImplTypeFlags:
        unsafe extern "system" fn(*mut core::ffi::c_void, UINT, *mut INT) -> HRESULT,
    pub GetIDsOfNames: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut LPOLESTR,
        UINT,
        *mut MEMBERID,
    ) -> HRESULT,
    pub Invoke: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        PVOID,
        MEMBERID,
        WORD,
        *mut DISPPARAMS,
        *mut VARIANT,
        *mut EXCEPINFO,
        *mut UINT,
    ) -> HRESULT,
    pub GetDocumentation: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MEMBERID,
        *mut BSTR,
        *mut BSTR,
        *mut DWORD,
        *mut BSTR,
    ) -> HRESULT,
    pub GetDllEntry: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MEMBERID,
        INVOKEKIND,
        *mut BSTR,
        *mut BSTR,
        *mut WORD,
    ) -> HRESULT,
    pub GetRefTypeInfo: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        HREFTYPE,
        *mut *mut core::ffi::c_void,
    ) -> HRESULT,
    pub AddressOfMember: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MEMBERID,
        INVOKEKIND,
        *mut PVOID,
    ) -> HRESULT,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *const IID,
        *mut PVOID,
    ) -> HRESULT,
    pub GetMops: unsafe extern "system" fn(*mut core::ffi::c_void, MEMBERID, *mut BSTR) -> HRESULT,
    pub GetContainingTypeLib: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut UINT,
    ) -> HRESULT,
    pub ReleaseTypeAttr: unsafe extern "system" fn(*mut core::ffi::c_void, *mut TYPEATTR),
    pub ReleaseFuncDesc: unsafe extern "system" fn(*mut core::ffi::c_void, *mut FUNCDESC),
    pub ReleaseVarDesc: unsafe extern "system" fn(*mut core::ffi::c_void, *mut VARDESC),
}
pub const IID_ITypeLib: GUID = GUID {
    data1: 0x00020402,
    data2: 0x0000,
    data3: 0x0000,
    data4: [192, 0, 0, 0, 0, 0, 0, 70],
};
#[repr(C)]
pub struct ITypeLib_Vtbl {
    pub base__: IUnknown_Vtbl,
    pub GetTypeInfoCount: unsafe extern "system" fn(*mut core::ffi::c_void) -> UINT,
    pub GetTypeInfo: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        UINT,
        *mut *mut core::ffi::c_void,
    ) -> HRESULT,
    pub GetTypeInfoType:
        unsafe extern "system" fn(*mut core::ffi::c_void, UINT, *mut TYPEKIND) -> HRESULT,
    pub GetTypeInfoOfGuid: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *mut *mut core::ffi::c_void,
    ) -> HRESULT,
    pub GetLibAttr:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut *mut TLIBATTR) -> HRESULT,
    pub GetTypeComp:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut *mut core::ffi::c_void) -> HRESULT,
    pub GetDocumentation: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        INT,
        *mut BSTR,
        *mut BSTR,
        *mut DWORD,
        *mut BSTR,
    ) -> HRESULT,
    pub IsName:
        unsafe extern "system" fn(*mut core::ffi::c_void, LPOLESTR, ULONG, *mut BOOL) -> HRESULT,
    pub FindName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        LPOLESTR,
        ULONG,
        *mut *mut core::ffi::c_void,
        *mut MEMBERID,
        *mut USHORT,
    ) -> HRESULT,
    pub ReleaseTLibAttr: unsafe extern "system" fn(*mut core::ffi::c_void, *mut TLIBATTR),
}
pub const IID_IUnknown: GUID = GUID {
    data1: 0x00000000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [192, 0, 0, 0, 0, 0, 0, 70],
};
#[repr(C)]
pub struct IUnknown_Vtbl {
    pub QueryInterface: unsafe extern "system" fn(
        this: *mut core::ffi::c_void,
        iid: *const GUID,
        interface: *mut *mut core::ffi::c_void,
    ) -> HRESULT,
    pub AddRef: unsafe extern "system" fn(this: *mut core::ffi::c_void) -> u32,
    pub Release: unsafe extern "system" fn(this: *mut core::ffi::c_void) -> u32,
}
pub const KEY_READ: i32 = 131097;
pub const KEY_WRITE: i32 = 131078;
pub type KNOWNFOLDERID = GUID;
pub const LABEL_SECURITY_INFORMATION: i32 = 16;
pub type LCID = u32;
pub type LONG = i32;
pub type LONGLONG = i64;
pub type LPBOOL = *mut i32;
pub type LPBYTE = *mut u8;
pub type LPBY_HANDLE_FILE_INFORMATION = *mut BY_HANDLE_FILE_INFORMATION;
pub type LPCVOID = *const core::ffi::c_void;
pub type LPDWORD = *mut u32;
pub type LPHANDLE = *mut *mut core::ffi::c_void;
pub type LPOLESTR = *mut u16;
pub type LPPARAMDESCEX = *mut PARAMDESCEX;
pub type LPSECURITY_ATTRIBUTES = *mut SECURITY_ATTRIBUTES;
pub type LPUNKNOWN = *mut core::ffi::c_void;
pub type LPVOID = *mut core::ffi::c_void;
pub type LSTATUS = i32;
pub type MEMBERID = i32;
#[repr(C)]
#[cfg(target_arch = "x86")]
#[derive(Clone, Copy)]
pub struct MEMORY_BASIC_INFORMATION {
    pub BaseAddress: PVOID,
    pub AllocationBase: PVOID,
    pub AllocationProtect: DWORD,
    pub RegionSize: SIZE_T,
    pub State: DWORD,
    pub Protect: DWORD,
    pub Type: DWORD,
}
#[cfg(target_arch = "x86")]
impl Default for MEMORY_BASIC_INFORMATION {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C)]
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "arm64ec",
    target_arch = "x86_64"
))]
#[derive(Clone, Copy)]
pub struct MEMORY_BASIC_INFORMATION {
    pub BaseAddress: PVOID,
    pub AllocationBase: PVOID,
    pub AllocationProtect: DWORD,
    pub PartitionId: WORD,
    pub RegionSize: SIZE_T,
    pub State: DWORD,
    pub Protect: DWORD,
    pub Type: DWORD,
}
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "arm64ec",
    target_arch = "x86_64"
))]
impl Default for MEMORY_BASIC_INFORMATION {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub const MEM_COMMIT: i32 = 4096;
pub const MEM_MAPPED: i32 = 262144;
pub type NTSTATUS = i32;
pub type OLECHAR = u16;
pub const OWNER_SECURITY_INFORMATION: i32 = 1;
pub type PACL = *mut ACL;
pub const PAGE_READWRITE: i32 = 4;
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct PARAMDESC {
    pub pparamdescex: LPPARAMDESCEX,
    pub wParamFlags: USHORT,
}
impl Default for PARAMDESC {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct PARAMDESCEX {
    pub cBytes: ULONG,
    pub varDefaultValue: VARIANTARG,
}
impl Default for PARAMDESCEX {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub type PCWSTR = *const u16;
pub type PDWORD = *mut u32;
pub type PFILETIME = *mut FILETIME;
pub type PHANDLE = *mut *mut core::ffi::c_void;
pub type PHKEY = *mut *mut HKEY__;
pub type PMEMORY_BASIC_INFORMATION = *mut MEMORY_BASIC_INFORMATION;
pub type PSECURITY_DESCRIPTOR = *mut core::ffi::c_void;
pub type PSID = *mut core::ffi::c_void;
pub type PULONG = *mut u32;
pub type PVOID = *mut core::ffi::c_void;
pub type PWSTR = *mut u16;
pub type REGSAM = u32;
pub const REG_OPTION_NON_VOLATILE: i32 = 0;
pub const REG_OPTION_VOLATILE: i32 = 1;
pub const REG_SZ: u32 = 1;
pub const RPC_E_CHANGED_MODE: HRESULT = 0x80010106_u32 as _;
pub const RPC_S_CALLPENDING: HRESULT = 0x80010115_u32 as _;
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct SAFEARRAY {
    pub cDims: USHORT,
    pub fFeatures: USHORT,
    pub cbElements: ULONG,
    pub cLocks: ULONG,
    pub pvData: PVOID,
    pub rgsabound: [SAFEARRAYBOUND; 1],
}
impl Default for SAFEARRAY {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy, Default)]
pub struct SAFEARRAYBOUND {
    pub cElements: ULONG,
    pub lLbound: LONG,
}
pub type SCODE = i32;
pub const SDDL_REVISION_1: i32 = 1;
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SECURITY_ATTRIBUTES {
    pub nLength: DWORD,
    pub lpSecurityDescriptor: LPVOID,
    pub bInheritHandle: BOOL,
}
impl Default for SECURITY_ATTRIBUTES {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub type SECURITY_INFORMATION = u32;
pub const SE_KERNEL_OBJECT: SE_OBJECT_TYPE = 6;
pub type SE_OBJECT_TYPE = i32;
pub type SHORT = i16;
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SID {
    pub Revision: BYTE,
    pub SubAuthorityCount: BYTE,
    pub IdentifierAuthority: SID_IDENTIFIER_AUTHORITY,
    pub SubAuthority: [DWORD; 1],
}
impl Default for SID {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SID_AND_ATTRIBUTES {
    pub Sid: PSID,
    pub Attributes: DWORD,
}
impl Default for SID_AND_ATTRIBUTES {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SID_IDENTIFIER_AUTHORITY {
    pub Value: [BYTE; 6],
}
impl Default for SID_IDENTIFIER_AUTHORITY {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub type SIZE_T = usize;
pub const SYNCHRONIZE: i32 = 1048576;
pub type SYSKIND = i32;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SYSTEM_MANDATORY_LABEL_ACE {
    pub Header: ACE_HEADER,
    pub Mask: ACCESS_MASK,
    pub SidStart: DWORD,
}
pub const SYSTEM_MANDATORY_LABEL_ACE_TYPE: i32 = 17;
pub const SYS_MAC: SYSKIND = 2;
pub const SYS_WIN16: SYSKIND = 0;
pub const SYS_WIN32: SYSKIND = 1;
pub const SYS_WIN64: SYSKIND = 3;
pub const S_FALSE: HRESULT = 0x1_u32 as _;
pub const S_OK: HRESULT = 0x0_u32 as _;
pub const TKIND_ALIAS: TYPEKIND = 6;
pub const TKIND_COCLASS: TYPEKIND = 5;
pub const TKIND_DISPATCH: TYPEKIND = 4;
pub const TKIND_ENUM: TYPEKIND = 0;
pub const TKIND_INTERFACE: TYPEKIND = 3;
pub const TKIND_MAX: TYPEKIND = 8;
pub const TKIND_MODULE: TYPEKIND = 2;
pub const TKIND_RECORD: TYPEKIND = 1;
pub const TKIND_UNION: TYPEKIND = 7;
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct TLIBATTR {
    pub guid: GUID,
    pub lcid: LCID,
    pub syskind: SYSKIND,
    pub wMajorVerNum: WORD,
    pub wMinorVerNum: WORD,
    pub wLibFlags: WORD,
}
pub type TOKEN_INFORMATION_CLASS = i32;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TOKEN_MANDATORY_LABEL {
    pub Label: SID_AND_ATTRIBUTES,
}
pub const TOKEN_QUERY: i32 = 8;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TOKEN_USER {
    pub User: SID_AND_ATTRIBUTES,
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct TYPEATTR {
    pub guid: GUID,
    pub lcid: LCID,
    pub dwReserved: DWORD,
    pub memidConstructor: MEMBERID,
    pub memidDestructor: MEMBERID,
    pub lpstrSchema: LPOLESTR,
    pub cbSizeInstance: ULONG,
    pub typekind: TYPEKIND,
    pub cFuncs: WORD,
    pub cVars: WORD,
    pub cImplTypes: WORD,
    pub cbSizeVft: WORD,
    pub cbAlignment: WORD,
    pub wTypeFlags: WORD,
    pub wMajorVerNum: WORD,
    pub wMinorVerNum: WORD,
    pub tdescAlias: TYPEDESC,
    pub idldescType: IDLDESC,
}
impl Default for TYPEATTR {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct TYPEDESC {
    pub Anonymous: TYPEDESC_0,
    pub vt: VARTYPE,
}
impl Default for TYPEDESC {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub union TYPEDESC_0 {
    pub lptdesc: *mut TYPEDESC,
    pub lpadesc: *mut ARRAYDESC,
    pub hreftype: HREFTYPE,
}
impl Default for TYPEDESC_0 {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub type TYPEKIND = i32;
pub const TokenIntegrityLevel: TOKEN_INFORMATION_CLASS = 25;
pub const TokenUser: TOKEN_INFORMATION_CLASS = 1;
pub type UINT = u32;
pub type ULONG = u32;
pub type ULONGLONG = u64;
pub type ULONG_PTR = usize;
pub type USHORT = u16;
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct VARDESC {
    pub memid: MEMBERID,
    pub lpstrSchema: LPOLESTR,
    pub Anonymous: VARDESC_0,
    pub elemdescVar: ELEMDESC,
    pub wVarFlags: WORD,
    pub varkind: VARKIND,
}
impl Default for VARDESC {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub union VARDESC_0 {
    pub oInst: ULONG,
    pub lpvarValue: *mut VARIANT,
}
impl Default for VARDESC_0 {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
pub type VARENUM = i32;
pub type VARFLAGS = i32;
pub const VARFLAG_FBINDABLE: VARFLAGS = 4;
pub const VARFLAG_FDEFAULTBIND: VARFLAGS = 32;
pub const VARFLAG_FDEFAULTCOLLELEM: VARFLAGS = 256;
pub const VARFLAG_FDISPLAYBIND: VARFLAGS = 16;
pub const VARFLAG_FHIDDEN: VARFLAGS = 64;
pub const VARFLAG_FIMMEDIATEBIND: VARFLAGS = 4096;
pub const VARFLAG_FNONBROWSABLE: VARFLAGS = 1024;
pub const VARFLAG_FREADONLY: VARFLAGS = 1;
pub const VARFLAG_FREPLACEABLE: VARFLAGS = 2048;
pub const VARFLAG_FREQUESTEDIT: VARFLAGS = 8;
pub const VARFLAG_FRESTRICTED: VARFLAGS = 128;
pub const VARFLAG_FSOURCE: VARFLAGS = 2;
pub const VARFLAG_FUIDEFAULT: VARFLAGS = 512;
pub type VARIANT = tagVARIANT;
pub type VARIANTARG = tagVARIANT;
pub type VARIANT_BOOL = i16;
pub const VARIANT_FALSE: VARIANT_BOOL = 0;
pub const VARIANT_TRUE: VARIANT_BOOL = -1;
pub type VARKIND = i32;
pub type VARTYPE = u16;
pub const VAR_CONST: VARKIND = 2;
pub const VAR_DISPATCH: VARKIND = 3;
pub const VAR_PERINSTANCE: VARKIND = 0;
pub const VAR_STATIC: VARKIND = 1;
pub const VT_ARRAY: VARENUM = 8192;
pub const VT_BOOL: VARENUM = 11;
pub const VT_BSTR: VARENUM = 8;
pub const VT_BYREF: VARENUM = 16384;
pub const VT_DISPATCH: VARENUM = 9;
pub const VT_EMPTY: VARENUM = 0;
pub const VT_ERROR: VARENUM = 10;
pub const VT_I4: VARENUM = 3;
pub const VT_R8: VARENUM = 5;
pub const VT_UNKNOWN: VARENUM = 13;
pub const VT_VARIANT: VARENUM = 12;
pub const WAIT_ABANDONED: NTSTATUS = 0x80_u32 as _;
pub const WAIT_FAILED: DWORD = 4294967295;
pub const WAIT_OBJECT_0: NTSTATUS = 0x0_u32 as _;
pub type WCHAR = u16;
pub type WORD = u16;
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct tagVARIANT {
    pub Anonymous: tagVARIANT_0,
}
impl Default for tagVARIANT {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub union tagVARIANT_0 {
    pub Anonymous: tagVARIANT_0_0,
    pub decVal: DECIMAL,
}
impl Default for tagVARIANT_0 {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct tagVARIANT_0_0 {
    pub vt: VARTYPE,
    pub wReserved1: WORD,
    pub wReserved2: WORD,
    pub wReserved3: WORD,
    pub Anonymous: tagVARIANT_0_0_0,
}
impl Default for tagVARIANT_0_0 {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub union tagVARIANT_0_0_0 {
    pub llVal: LONGLONG,
    pub lVal: LONG,
    pub bVal: BYTE,
    pub iVal: SHORT,
    pub fltVal: FLOAT,
    pub dblVal: DOUBLE,
    pub boolVal: VARIANT_BOOL,
    pub __OBSOLETE__VARIANT_BOOL: VARIANT_BOOL,
    pub scode: SCODE,
    pub cyVal: CY,
    pub date: DATE,
    pub bstrVal: BSTR,
    pub punkVal: *mut core::ffi::c_void,
    pub pdispVal: *mut core::ffi::c_void,
    pub parray: *mut SAFEARRAY,
    pub pbVal: *mut BYTE,
    pub piVal: *mut SHORT,
    pub plVal: *mut LONG,
    pub pllVal: *mut LONGLONG,
    pub pfltVal: *mut FLOAT,
    pub pdblVal: *mut DOUBLE,
    pub pboolVal: *mut VARIANT_BOOL,
    pub __OBSOLETE__VARIANT_PBOOL: *mut VARIANT_BOOL,
    pub pscode: *mut SCODE,
    pub pcyVal: *mut CY,
    pub pdate: *mut DATE,
    pub pbstrVal: *mut BSTR,
    pub ppunkVal: *mut *mut core::ffi::c_void,
    pub ppdispVal: *mut *mut core::ffi::c_void,
    pub pparray: *mut *mut SAFEARRAY,
    pub pvarVal: *mut VARIANT,
    pub byref: PVOID,
    pub cVal: CHAR,
    pub uiVal: USHORT,
    pub ulVal: ULONG,
    pub ullVal: ULONGLONG,
    pub intVal: INT,
    pub uintVal: UINT,
    pub pdecVal: *mut DECIMAL,
    pub pcVal: *mut CHAR,
    pub puiVal: *mut USHORT,
    pub pulVal: *mut ULONG,
    pub pullVal: *mut ULONGLONG,
    pub pintVal: *mut INT,
    pub puintVal: *mut UINT,
    pub Anonymous: tagVARIANT_0_0_0_0,
}
impl Default for tagVARIANT_0_0_0 {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct tagVARIANT_0_0_0_0 {
    pub pvRecord: PVOID,
    pub pRecInfo: *mut core::ffi::c_void,
}
impl Default for tagVARIANT_0_0_0_0 {
    fn default() -> Self {
        // SAFETY: this SDK record admits an all-zero Rust representation.
        unsafe { core::mem::zeroed() }
    }
}
