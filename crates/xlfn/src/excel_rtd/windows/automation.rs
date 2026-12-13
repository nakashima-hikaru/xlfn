use super::com_abi::{
    DISPATCH_METHOD, IUnknown_Vtbl, VT_ARRAY, VT_BOOL, VT_BSTR, VT_BYREF, VT_DISPATCH, VT_I4,
    VT_UNKNOWN, VT_VARIANT,
};
use super::update_event::{OwnedRtdUpdateEvent, RtdUpdateEvent};
use super::{
    IID_IRTD_UPDATE_EVENT, RtdServer, com_boundary, connect_data, disconnect_data, guid_eq,
    heartbeat, refresh_data, server_start, server_terminate,
};
use crate::error::InputError;
use crate::subscription::{RtdUpdate, StoredRtdValue};
use crate::win32::{
    DISP_E_BADPARAMCOUNT, DISP_E_MEMBERNOTFOUND, DISP_E_PARAMNOTFOUND, DISP_E_TYPEMISMATCH,
    DISP_E_UNKNOWNINTERFACE, DISP_E_UNKNOWNNAME, DISPID_UNKNOWN, DISPPARAMS, E_INVALIDARG,
    E_POINTER, EXCEPINFO, FADF_BSTR, FADF_DISPATCH, FADF_HAVEIID, FADF_RECORD, FADF_UNKNOWN,
    FADF_VARIANT, GUID, S_OK, SAFEARRAY, SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetDim,
    SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayGetVartype, SafeArrayUnaccessData,
    SysStringLen, VARIANT, VARIANT_BOOL, VariantClear,
};
use crate::{XllError, XllResult};
use std::ptr::{self, NonNull};
use xlfn_host::com_transport::automation::{
    VariantArray, VariantArraySource, VariantValue, write_variant,
};

pub(super) const IID_NULL: super::GUID = super::GUID {
    data1: 0,
    data2: 0,
    data3: 0,
    data4: [0; 8],
};

pub(super) const DISPID_SERVER_START: i32 = 10;
pub(super) const DISPID_CONNECT_DATA: i32 = 11;
pub(super) const DISPID_REFRESH_DATA: i32 = 12;
pub(super) const DISPID_DISCONNECT_DATA: i32 = 13;
pub(super) const DISPID_HEARTBEAT: i32 = 14;
pub(super) const DISPID_SERVER_TERMINATE: i32 = 15;

pub(super) unsafe extern "system" fn server_get_ids_of_names<
    E: crate::RtdSubscription,
    C: crate::RtdSourceCatalog<E>,
>(
    this: *mut RtdServer<E, C>,
    riid: *const GUID,
    names: *const *const u16,
    count: u32,
    _locale: u32,
    ids: *mut i32,
) -> i32 {
    if !ids.is_null() {
        for index in 0..count as usize {
            // SAFETY: COM supplies count writable DISPID output slots.
            unsafe { ids.wrapping_add(index).write(DISPID_UNKNOWN) };
        }
    }
    com_boundary("IDispatch::GetIDsOfNames", || {
        // SAFETY: raw COM arguments are validated before the inner function
        // dereferences them.
        unsafe { server_get_ids_of_names_inner(this, riid, names, count, ids) }
    })
}

unsafe fn server_get_ids_of_names_inner<
    E: crate::RtdSubscription,
    C: crate::RtdSourceCatalog<E>,
>(
    this: *mut RtdServer<E, C>,
    riid: *const GUID,
    names: *const *const u16,
    count: u32,
    ids: *mut i32,
) -> i32 {
    if this.is_null() || riid.is_null() || names.is_null() || ids.is_null() {
        return E_POINTER;
    }

    if count == 0 {
        return E_INVALIDARG;
    }

    // SAFETY: `riid` was validated as non-null and points to the IID supplied
    // by COM for this call.
    if !guid_eq(unsafe { riid.read_unaligned() }, IID_NULL) {
        return DISP_E_UNKNOWNINTERFACE;
    }

    // Initialize every result before inspecting the supplied names so partial
    // name-resolution failure never leaves stale DISPIDs behind.
    for index in 0..count as usize {
        // SAFETY: COM guarantees `ids` points to `count` writable elements.
        unsafe { *ids.add(index) = DISPID_UNKNOWN };
    }

    // SAFETY: `names` points to `count` readable name pointers.
    let member = unsafe { dispatch_member_id(*names) };
    // SAFETY: `ids` points to at least one writable element.
    unsafe { *ids = member.unwrap_or(DISPID_UNKNOWN) };

    let mut all_known = member.is_some();
    if let Some(member) = member {
        for index in 1..count as usize {
            // SAFETY: `names` and `ids` each point to `count` elements. Name
            // matching reads only the expected ASCII name length plus its NUL.
            let parameter = unsafe { dispatch_parameter_id(member, *names.add(index)) };
            // SAFETY: `ids` points to `count` writable elements.
            unsafe { *ids.add(index) = parameter.unwrap_or(DISPID_UNKNOWN) };
            all_known &= parameter.is_some();
        }
    }

    if all_known { S_OK } else { DISP_E_UNKNOWNNAME }
}

pub(super) unsafe extern "system" fn server_invoke<
    E: crate::RtdSubscription,
    C: crate::RtdSourceCatalog<E>,
>(
    this: *mut RtdServer<E, C>,
    id: i32,
    riid: *const GUID,
    _locale: u32,
    flags: u16,
    parameters: *mut DISPPARAMS,
    result: *mut VARIANT,
    exception: *mut EXCEPINFO,
    argument_error: *mut u32,
) -> i32 {
    if !result.is_null() {
        // SAFETY: COM supplies writable output storage for this entrypoint.
        unsafe { result.write(VARIANT::default()) };
    }
    if !exception.is_null() {
        // SAFETY: COM supplies writable output storage for this entrypoint.
        unsafe { exception.write(EXCEPINFO::default()) };
    }
    if !argument_error.is_null() {
        // SAFETY: COM supplies writable output storage for this entrypoint.
        unsafe { argument_error.write(0) };
    }
    com_boundary("IDispatch::Invoke", || {
        // SAFETY: raw COM arguments are validated before the inner function
        // dereferences them.
        unsafe {
            server_invoke_inner(
                this,
                id,
                riid,
                flags,
                parameters,
                result,
                exception,
                argument_error,
            )
        }
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "COM IDispatch::Invoke ABI signature"
)]
unsafe fn server_invoke_inner<E: crate::RtdSubscription, C: crate::RtdSourceCatalog<E>>(
    this: *mut RtdServer<E, C>,
    id: i32,
    riid: *const GUID,
    flags: u16,
    parameters: *mut DISPPARAMS,
    result: *mut VARIANT,
    exception: *mut EXCEPINFO,
    argument_error: *mut u32,
) -> i32 {
    if !result.is_null() {
        // SAFETY: COM supplied an optional writable VARIANT result. The caller
        // initializes it before Invoke and transfers the empty slot to us.
        unsafe { ptr::write(result, VARIANT::default()) };
    }
    if !exception.is_null() {
        // SAFETY: COM supplied optional writable exception storage.
        unsafe { ptr::write(exception, EXCEPINFO::default()) };
    }
    if !argument_error.is_null() {
        // SAFETY: COM supplied optional writable argument-index storage.
        unsafe { *argument_error = 0 };
    }

    if this.is_null() || riid.is_null() || parameters.is_null() {
        return E_POINTER;
    }

    // SAFETY: `riid` was validated as non-null and points to a readable GUID.
    if !guid_eq(unsafe { riid.read_unaligned() }, IID_NULL) {
        return DISP_E_UNKNOWNINTERFACE;
    }

    if flags & DISPATCH_METHOD == 0 {
        return DISP_E_MEMBERNOTFOUND;
    }

    let Some(expected_arguments) = dispatch_argument_count(id) else {
        return DISP_E_MEMBERNOTFOUND;
    };

    // SAFETY: `parameters` was validated as non-null and COM keeps the
    // DISPPARAMS and its argument arrays live throughout Invoke.
    let parameters = unsafe { &mut *parameters };
    // SAFETY: the DISPPARAMS pointer arrays are validated by the helper before
    // they are dereferenced.
    let arguments =
        match unsafe { collect_dispatch_arguments(parameters, expected_arguments, argument_error) }
        {
            Ok(arguments) => arguments,
            Err(status) => return status,
        };

    match id {
        DISPID_SERVER_START => {
            // SAFETY: argument zero was obtained from the validated DISPPARAMS.
            let Some(callback) = (unsafe { query_rtd_update_event(arguments[0]) }) else {
                // SAFETY: argument zero belongs to `parameters.rgvarg`.
                unsafe { set_dispatch_argument_error(parameters, arguments[0], argument_error) };
                return DISP_E_TYPEMISMATCH;
            };

            let mut value = 0;
            // SAFETY: `callback` owns one queried IRTDUpdateEvent reference for
            // this call and `value` is writable.
            let status = unsafe { server_start(this, callback.as_ptr().cast(), &mut value) };

            if status == S_OK {
                // SAFETY: the optional result was initialized above.
                unsafe { write_i4_dispatch_result(result, value) };
            }
            status
        }
        DISPID_CONNECT_DATA => {
            // SAFETY: all argument pointers were obtained from validated
            // DISPPARAMS storage.
            let Some(topic_id) = (unsafe { dispatch_i4_value(arguments[0]) }) else {
                // SAFETY: argument zero belongs to `parameters.rgvarg`.
                unsafe { set_dispatch_argument_error(parameters, arguments[0], argument_error) };
                return DISP_E_TYPEMISMATCH;
            };
            // SAFETY: see above.
            let Some(strings) = (unsafe { dispatch_array_argument(arguments[1]) }) else {
                // SAFETY: argument one belongs to `parameters.rgvarg`.
                unsafe { set_dispatch_argument_error(parameters, arguments[1], argument_error) };
                return DISP_E_TYPEMISMATCH;
            };
            // SAFETY: see above.
            let Some(new_values) = (unsafe { dispatch_bool_reference(arguments[2]) }) else {
                // SAFETY: argument two belongs to `parameters.rgvarg`.
                unsafe { set_dispatch_argument_error(parameters, arguments[2], argument_error) };
                return DISP_E_TYPEMISMATCH;
            };

            let mut by_value_array;
            let strings = match strings {
                DispatchArrayArgument::ByReference(strings) => strings.as_ptr(),
                DispatchArrayArgument::ByValue(strings) => {
                    by_value_array = strings.as_ptr();
                    &mut by_value_array
                }
            };
            let mut ignored_result = VARIANT::default();
            let result_slot = if result.is_null() {
                &mut ignored_result
            } else {
                result
            };

            // SAFETY: each typed argument was validated above and remains live
            // for the duration of the vtable call.
            let status =
                unsafe { connect_data(this, topic_id, strings, new_values.as_ptr(), result_slot) };

            if result.is_null() {
                // SAFETY: connect_data either left the initialized local empty
                // or populated it with a valid owned VARIANT.
                unsafe { VariantClear(&mut ignored_result) };
            }
            status
        }
        DISPID_REFRESH_DATA => {
            // SAFETY: argument zero was obtained from validated DISPPARAMS.
            let Some(topic_count) = (unsafe { dispatch_i4_reference(arguments[0]) }) else {
                // SAFETY: argument zero belongs to `parameters.rgvarg`.
                unsafe { set_dispatch_argument_error(parameters, arguments[0], argument_error) };
                return DISP_E_TYPEMISMATCH;
            };

            let mut array = ptr::null_mut();
            // SAFETY: `topic_count` and `array` are writable for the call.
            let status = unsafe { refresh_data(this, topic_count.as_ptr(), &mut array) };
            if status == S_OK && !result.is_null() {
                // SAFETY: the optional result was initialized above and takes
                // ownership of the returned SAFEARRAY.
                unsafe { write_array_dispatch_result(result, array) };
            } else if !array.is_null() {
                // SAFETY: no caller-visible VARIANT took ownership of the
                // SAFEARRAY, so this branch destroys it exactly once.
                unsafe { SafeArrayDestroy(array) };
            }
            status
        }
        DISPID_DISCONNECT_DATA => {
            // SAFETY: argument zero was obtained from validated DISPPARAMS.
            let Some(topic_id) = (unsafe { dispatch_i4_value(arguments[0]) }) else {
                // SAFETY: argument zero belongs to `parameters.rgvarg`.
                unsafe { set_dispatch_argument_error(parameters, arguments[0], argument_error) };
                return DISP_E_TYPEMISMATCH;
            };

            // SAFETY: the scalar argument was validated above.
            unsafe { disconnect_data(this, topic_id) }
        }
        DISPID_HEARTBEAT => {
            let mut value = 0;
            // SAFETY: `value` is writable for the typed RTD method.
            let status = unsafe { heartbeat(this, &mut value) };
            if status == S_OK {
                // SAFETY: the optional result was initialized above.
                unsafe { write_i4_dispatch_result(result, value) };
            }
            status
        }
        DISPID_SERVER_TERMINATE => {
            // SAFETY: `this` was validated above and COM holds it live for
            // Invoke.
            unsafe { server_terminate(this) }
        }
        _ => DISP_E_MEMBERNOTFOUND,
    }
}

fn dispatch_argument_count(id: i32) -> Option<usize> {
    match id {
        DISPID_SERVER_START | DISPID_REFRESH_DATA | DISPID_DISCONNECT_DATA => Some(1),
        DISPID_CONNECT_DATA => Some(3),
        DISPID_HEARTBEAT | DISPID_SERVER_TERMINATE => Some(0),
        _ => None,
    }
}

unsafe fn collect_dispatch_arguments(
    parameters: &mut DISPPARAMS,
    expected: usize,
    argument_error: *mut u32,
) -> Result<[*mut VARIANT; 3], i32> {
    let argument_count = parameters.cArgs as usize;
    let named_count = parameters.cNamedArgs as usize;

    if argument_count != expected || named_count > argument_count {
        return Err(DISP_E_BADPARAMCOUNT);
    }
    if expected != 0 && parameters.rgvarg.is_null() {
        return Err(E_POINTER);
    }
    if named_count != 0 && parameters.rgdispidNamedArgs.is_null() {
        return Err(E_POINTER);
    }

    let named_dispid_slice: &[i32] = if named_count != 0 {
        // SAFETY: `parameters.rgdispidNamedArgs` is non-null and points to
        // `named_count` DISPIDs (i32) kept live by COM for the duration of Invoke.
        unsafe { std::slice::from_raw_parts(parameters.rgdispidNamedArgs, named_count) }
    } else {
        &[]
    };

    let mut arguments: [*mut VARIANT; 3] = [ptr::null_mut(); 3];

    for (named_index, &parameter_id) in named_dispid_slice.iter().enumerate() {
        let Ok(parameter_index) = usize::try_from(parameter_id) else {
            if !argument_error.is_null() {
                // SAFETY: `argument_error` is an optional writable output.
                unsafe { *argument_error = named_index as u32 };
            }
            return Err(DISP_E_PARAMNOTFOUND);
        };

        if parameter_index >= expected || !arguments[parameter_index].is_null() {
            if !argument_error.is_null() {
                // SAFETY: `argument_error` is an optional writable output.
                unsafe { *argument_error = named_index as u32 };
            }
            return Err(DISP_E_PARAMNOTFOUND);
        }

        arguments[parameter_index] = parameters.rgvarg.wrapping_add(named_index);
    }

    let mut value_index = named_count;
    for parameter_index in (0..expected).rev() {
        if arguments[parameter_index].is_null() {
            arguments[parameter_index] = parameters.rgvarg.wrapping_add(value_index);
            value_index += 1;
        }
    }

    Ok(arguments)
}

unsafe fn set_dispatch_argument_error(
    parameters: &DISPPARAMS,
    argument: *mut VARIANT,
    argument_error: *mut u32,
) {
    if argument_error.is_null() || argument.is_null() {
        return;
    }
    let count = parameters.cArgs as usize;
    if count == 0 || parameters.rgvarg.is_null() {
        return;
    }
    if let Some(index) = (0..count).find(|&index| parameters.rgvarg.wrapping_add(index) == argument)
    {
        // SAFETY: COM supplies a writable optional argument-error slot.
        unsafe { *argument_error = index as u32 };
    }
}

unsafe fn dispatch_i4_value(argument: *mut VARIANT) -> Option<i32> {
    // SAFETY: the caller supplies a readable argument VARIANT.
    let argument = unsafe { unwrap_dispatch_variant(argument)? };
    // SAFETY: `argument` is a readable VARIANT and the discriminant is checked
    // before selecting the corresponding union field.
    if unsafe { (*argument.as_ptr()).Anonymous.Anonymous.vt } == VT_I4 {
        // SAFETY: the checked discriminant selects lVal.
        Some(unsafe { (*argument.as_ptr()).Anonymous.Anonymous.Anonymous.lVal })
    } else {
        None
    }
}

unsafe fn dispatch_i4_reference(argument: *mut VARIANT) -> Option<NonNull<i32>> {
    // SAFETY: the caller supplies a readable argument VARIANT.
    let argument = unsafe { unwrap_dispatch_variant(argument)? };
    // SAFETY: the discriminant is checked before selecting the by-reference
    // union field.
    if unsafe { (*argument.as_ptr()).Anonymous.Anonymous.vt } == (VT_BYREF | VT_I4) {
        // SAFETY: the checked discriminant selects plVal.
        NonNull::new(unsafe { (*argument.as_ptr()).Anonymous.Anonymous.Anonymous.plVal })
    } else {
        None
    }
}

unsafe fn dispatch_bool_reference(argument: *mut VARIANT) -> Option<NonNull<VARIANT_BOOL>> {
    // SAFETY: the caller supplies a readable argument VARIANT.
    let argument = unsafe { unwrap_dispatch_variant(argument)? };
    // SAFETY: the discriminant is checked before selecting the by-reference
    // union field.
    if unsafe { (*argument.as_ptr()).Anonymous.Anonymous.vt } == (VT_BYREF | VT_BOOL) {
        // SAFETY: the checked discriminant selects pboolVal.
        NonNull::new(unsafe { (*argument.as_ptr()).Anonymous.Anonymous.Anonymous.pboolVal })
    } else {
        None
    }
}

enum DispatchArrayArgument {
    ByValue(NonNull<SAFEARRAY>),
    ByReference(NonNull<*mut SAFEARRAY>),
}

unsafe fn dispatch_array_argument(argument: *mut VARIANT) -> Option<DispatchArrayArgument> {
    // SAFETY: the caller supplies a readable argument VARIANT.
    let argument = unsafe { unwrap_dispatch_variant(argument)? };
    // SAFETY: `argument` is readable for the discriminant and matching union
    // field selected below.
    let variant_type = unsafe { (*argument.as_ptr()).Anonymous.Anonymous.vt };
    match variant_type {
        value if value == (VT_ARRAY | VT_VARIANT) => {
            // SAFETY: the checked discriminant selects parray.
            let array = unsafe { (*argument.as_ptr()).Anonymous.Anonymous.Anonymous.parray };
            NonNull::new(array).map(DispatchArrayArgument::ByValue)
        }
        value if value == (VT_BYREF | VT_ARRAY | VT_VARIANT) => {
            // SAFETY: the checked discriminant selects pparray.
            let array = unsafe { (*argument.as_ptr()).Anonymous.Anonymous.Anonymous.pparray };
            NonNull::new(array).map(DispatchArrayArgument::ByReference)
        }
        _ => None,
    }
}

unsafe fn query_rtd_update_event(argument: *mut VARIANT) -> Option<OwnedRtdUpdateEvent> {
    // SAFETY: the caller supplies a readable argument VARIANT.
    let argument = unsafe { unwrap_dispatch_variant(argument)? };
    // SAFETY: the discriminant is checked before reading its matching interface
    // pointer field.
    let variant_type = unsafe { (*argument.as_ptr()).Anonymous.Anonymous.vt };
    // SAFETY: each match arm reads only the union field selected by the checked
    // discriminant; by-reference arms also reject null before dereferencing.
    let unknown = unsafe {
        match variant_type {
            VT_DISPATCH => (*argument.as_ptr()).Anonymous.Anonymous.Anonymous.pdispVal,
            VT_UNKNOWN => (*argument.as_ptr()).Anonymous.Anonymous.Anonymous.punkVal,
            value if value == (VT_BYREF | VT_DISPATCH) => {
                let pointer = (*argument.as_ptr()).Anonymous.Anonymous.Anonymous.ppdispVal;
                NonNull::new(pointer).map(|pointer| *pointer.as_ptr())?
            }
            value if value == (VT_BYREF | VT_UNKNOWN) => {
                let pointer = (*argument.as_ptr()).Anonymous.Anonymous.Anonymous.ppunkVal;
                NonNull::new(pointer).map(|pointer| *pointer.as_ptr())?
            }
            _ => return None,
        }
    };
    let unknown = NonNull::new(unknown)?;

    // SAFETY: every COM interface begins with a readable IUnknown vtable
    // pointer, and `unknown` was obtained from a matching VARIANT arm.
    let vtable = unsafe { *unknown.as_ptr().cast::<*const IUnknown_Vtbl>() };
    let vtable = NonNull::new(vtable as *mut IUnknown_Vtbl)?;
    let mut output = ptr::null_mut();

    // SAFETY: the queried object is live for the VARIANT argument's lifetime,
    // the IID is readable, and `output` is writable.
    let status = unsafe {
        ((*vtable.as_ptr()).QueryInterface)(unknown.as_ptr(), &IID_IRTD_UPDATE_EVENT, &mut output)
    };

    if status == S_OK {
        NonNull::new(output.cast::<RtdUpdateEvent>()).map(|pointer| {
            // SAFETY: QueryInterface returned S_OK and one owned
            // IRTDUpdateEvent reference in `output`.
            unsafe { OwnedRtdUpdateEvent::from_raw(pointer) }
        })
    } else {
        None
    }
}

pub(super) unsafe fn unwrap_dispatch_variant(argument: *mut VARIANT) -> Option<NonNull<VARIANT>> {
    let argument = NonNull::new(argument)?;
    // SAFETY: the caller supplies a readable argument VARIANT.
    if unsafe { (*argument.as_ptr()).Anonymous.Anonymous.vt } != (VT_BYREF | VT_VARIANT) {
        return Some(argument);
    }

    // SAFETY: the checked discriminant selects pvarVal.
    let referenced =
        NonNull::new(unsafe { (*argument.as_ptr()).Anonymous.Anonymous.Anonymous.pvarVal })?;

    // Automation permits only one level of VT_BYREF | VT_VARIANT indirection.
    // Reject malformed nested references instead of following arbitrary
    // pointer chains.
    // SAFETY: a valid VT_BYREF | VT_VARIANT argument points to a readable
    // referenced VARIANT.
    if unsafe { (*referenced.as_ptr()).Anonymous.Anonymous.vt } == (VT_BYREF | VT_VARIANT) {
        return None;
    }

    Some(referenced)
}

unsafe fn write_i4_dispatch_result(result: *mut VARIANT, value: i32) {
    if result.is_null() {
        return;
    }

    // SAFETY: the optional result points to initialized writable VARIANT
    // storage and the discriminant matches the selected union field.
    unsafe {
        (*result).Anonymous.Anonymous.vt = VT_I4;
        (*result).Anonymous.Anonymous.Anonymous.lVal = value;
    }
}

unsafe fn write_array_dispatch_result(result: *mut VARIANT, array: *mut SAFEARRAY) {
    // SAFETY: the caller passes initialized writable VARIANT storage and
    // transfers ownership of `array` to it.
    unsafe {
        (*result).Anonymous.Anonymous.vt = VT_ARRAY | VT_VARIANT;
        (*result).Anonymous.Anonymous.Anonymous.parray = array;
    }
}

unsafe fn dispatch_member_id(name: *const u16) -> Option<i32> {
    // SAFETY: GetIDsOfNames supplies a NUL-terminated OLE string. Each helper
    // reads no further than its fixed ASCII candidate plus the terminator.
    unsafe {
        if wide_name_eq_ascii(name, b"ServerStart") {
            Some(DISPID_SERVER_START)
        } else if wide_name_eq_ascii(name, b"ConnectData") {
            Some(DISPID_CONNECT_DATA)
        } else if wide_name_eq_ascii(name, b"RefreshData") {
            Some(DISPID_REFRESH_DATA)
        } else if wide_name_eq_ascii(name, b"DisconnectData") {
            Some(DISPID_DISCONNECT_DATA)
        } else if wide_name_eq_ascii(name, b"Heartbeat") {
            Some(DISPID_HEARTBEAT)
        } else if wide_name_eq_ascii(name, b"ServerTerminate") {
            Some(DISPID_SERVER_TERMINATE)
        } else {
            None
        }
    }
}

unsafe fn dispatch_parameter_id(member: i32, name: *const u16) -> Option<i32> {
    // SAFETY: GetIDsOfNames supplies a NUL-terminated OLE string and each
    // comparison reads only its fixed candidate length plus the terminator.
    unsafe {
        match member {
            DISPID_SERVER_START => wide_name_eq_ascii(name, b"CallbackObject").then_some(0),
            DISPID_CONNECT_DATA => {
                if wide_name_eq_ascii(name, b"TopicID") {
                    Some(0)
                } else if wide_name_eq_ascii(name, b"Strings") {
                    Some(1)
                } else if wide_name_eq_ascii(name, b"GetNewValues") {
                    Some(2)
                } else {
                    None
                }
            }
            DISPID_REFRESH_DATA => wide_name_eq_ascii(name, b"TopicCount").then_some(0),
            DISPID_DISCONNECT_DATA => wide_name_eq_ascii(name, b"TopicID").then_some(0),
            DISPID_HEARTBEAT | DISPID_SERVER_TERMINATE => None,
            _ => None,
        }
    }
}

unsafe fn wide_name_eq_ascii(name: *const u16, expected: &[u8]) -> bool {
    if name.is_null() {
        return false;
    }

    for (index, expected) in expected.iter().copied().enumerate() {
        // SAFETY: the GetIDsOfNames contract supplies a readable NUL-terminated
        // string. This loop reads only the fixed expected-name prefix.
        let actual = unsafe { *name.add(index) };
        let folded = if (u16::from(b'A')..=u16::from(b'Z')).contains(&actual) {
            actual + u16::from(b'a' - b'A')
        } else {
            actual
        };
        if folded != u16::from(expected.to_ascii_lowercase()) {
            return false;
        }
    }

    // SAFETY: the caller-supplied name is NUL-terminated; checking this one
    // element establishes that it has no unmatched suffix.
    unsafe { *name.add(expected.len()) == 0 }
}
pub(super) use xlfn_host::com_transport::automation::write_bstr_variant;

/// Bench the actual Windows BSTR writer, including allocation and release
/// but not the separate SAFEARRAY and transport stages.
#[cfg(all(feature = "bench-internals", feature = "rtd"))]
pub fn benchmark_rtd_bstr(value: &crate::text::XlStr) {
    let mut variant = VARIANT::default();
    // SAFETY: variant is live writable storage; success transfers its BSTR
    // ownership to the initialized variant.
    assert_eq!(unsafe { write_bstr_variant(&mut variant, value) }, S_OK);
    std::hint::black_box(&variant);
    // SAFETY: this local variant has sole ownership and is cleared exactly once.
    assert_eq!(unsafe { VariantClear(&mut variant) }, S_OK);
}

pub(super) unsafe fn write_value_variant(result: *mut VARIANT, value: &StoredRtdValue) -> i32 {
    // SAFETY: the enclosing Automation boundary controls the empty output slot.
    unsafe { write_variant(result, stored_variant_value(value)) }
}

fn stored_variant_value(value: &StoredRtdValue) -> VariantValue<'_> {
    match value {
        StoredRtdValue::Number(value) => VariantValue::Number(*value),
        StoredRtdValue::Boolean(value) => VariantValue::Boolean(*value),
        StoredRtdValue::Integer(value) => VariantValue::Integer(*value),
        StoredRtdValue::String(value) => VariantValue::Text(value.as_ref()),
        StoredRtdValue::Error(value) => {
            // Excel Automation expects a failure SCODE in the control facility.
            VariantValue::ErrorCode((0x800A_0000_u32 | (2000 + value.code()) as u32) as i32)
        }
        StoredRtdValue::Empty => VariantValue::Empty,
    }
}

pub(crate) type WindowsRefreshArrayApi = VariantArray<RtdArraySource>;

/// Maps borrowed batch entries to native scalars without copying a batch or
/// importing subscription types into the host crate.
pub(crate) enum RtdArraySource {}

impl VariantArraySource for RtdArraySource {
    type Update = RtdUpdate;

    fn row(update: &Self::Update) -> (i32, VariantValue<'_>) {
        (update.topic_id, stored_variant_value(&update.value))
    }

    fn retained(status: i32) {
        // Unlike the old fail-stop unlock guard, an unsuccessful unlock now
        // retains the allocation without a second unlock or destruction attempt.
        crate::diagnostics::report_no_unwind(
            "RTD SafeArrayUnaccessData retained array",
            &crate::error::construct::windows_api("SafeArrayUnaccessData", status),
        );
    }
}

#[cfg(test)]
pub(super) unsafe fn write_refresh_data(
    topic_count: *mut i32,
    result: *mut *mut SAFEARRAY,
    updates: &[RtdUpdate],
) -> i32 {
    // SAFETY: this test-only compatibility entry uses the same concrete array
    // builder and output handoff core as production, without any batch completion.
    unsafe { crate::subscription::write_refresh_data_for_test(topic_count, result, updates) }
}

pub(super) const MAX_RTD_TOPIC_PARTS: usize = 253;
const REQUIRED_RTD_TOPIC_PARTS: usize = 1;

pub(super) fn checked_topic_part_count(lower: i32, upper: i32) -> XllResult<usize> {
    if upper < lower {
        return Err(XllError::INVALID_HANDLE);
    }
    let count = i64::from(upper)
        .checked_sub(i64::from(lower))
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| {
            XllError::validation(
                "RTD topic",
                InputError::TooLarge {
                    limit: MAX_RTD_TOPIC_PARTS,
                    actual: usize::MAX,
                },
            )
        })?;
    let count = usize::try_from(count).map_err(|_| {
        XllError::validation(
            "RTD topic",
            InputError::TooLarge {
                limit: MAX_RTD_TOPIC_PARTS,
                actual: usize::MAX,
            },
        )
    })?;
    if count == 0 || count > MAX_RTD_TOPIC_PARTS {
        return Err(XllError::validation(
            "RTD topic",
            InputError::TooLarge {
                limit: MAX_RTD_TOPIC_PARTS,
                actual: count,
            },
        ));
    }
    Ok(count)
}

pub(super) fn checked_topic_part_length(length: usize) -> XllResult<()> {
    if length > crate::utf16::EXCEL_STRING_LIMIT {
        Err(XllError::validation(
            "RTD topic",
            InputError::TooLarge {
                limit: crate::utf16::EXCEL_STRING_LIMIT,
                actual: length,
            },
        ))
    } else {
        Ok(())
    }
}

pub(super) fn topic_element_type(features: u16, element_size: u32) -> XllResult<u16> {
    const ELEMENT_FLAGS: i32 =
        FADF_BSTR | FADF_DISPATCH | FADF_HAVEIID | FADF_RECORD | FADF_UNKNOWN | FADF_VARIANT;
    let bytes = element_size as usize;
    match i32::from(features) & ELEMENT_FLAGS {
        FADF_BSTR if bytes == size_of::<*mut u16>() => Ok(VT_BSTR),
        FADF_VARIANT if bytes == size_of::<VARIANT>() => Ok(VT_VARIANT),
        _ => Err(XllError::INVALID_HANDLE),
    }
}

const INLINE_TOPIC_KEY_BYTES: usize = 128;

pub(super) enum DecodedTopicKey {
    Inline {
        bytes: [u8; INLINE_TOPIC_KEY_BYTES],
        len: usize,
    },
    Owned(String),
}

impl DecodedTopicKey {
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Inline { bytes, len } => {
                // SAFETY: Inline stores only valid UTF-8 bytes encoded from ASCII or Unicode scalars.
                unsafe { std::str::from_utf8_unchecked(&bytes[..*len]) }
            }
            Self::Owned(text) => text.as_str(),
        }
    }
}

/// Borrows the single validated topic string from Excel's SAFEARRAY in place
/// via `SafeArrayAccessData` and always unlocks before returning.
unsafe fn with_safearray_topic_units<R>(
    strings: *mut *mut SAFEARRAY,
    read: impl FnOnce(&[u16]) -> XllResult<R>,
) -> XllResult<R> {
    let Some(strings) = NonNull::new(strings) else {
        return Err(XllError::INVALID_HANDLE);
    };

    // SAFETY: `strings` is a validated non-null pointer to the SAFEARRAY pointer
    // supplied by COM and is readable for this method invocation.
    let array = unsafe { *strings.as_ptr() };

    let Some(array) = NonNull::new(array) else {
        return Err(XllError::INVALID_HANDLE);
    };

    let array_ptr = array.as_ptr();

    // SAFETY: `array_ptr` is a non-null live SAFEARRAY pointer supplied by COM.
    let dim = unsafe { SafeArrayGetDim(array_ptr) };

    if dim != 1 {
        return Err(XllError::INVALID_HANDLE);
    }

    // SAFETY: COM retains the live array descriptor for this call. Its
    // one-dimensional layout contains all the fields inspected here.
    let descriptor = unsafe { array.as_ptr().read() };
    let element_type = topic_element_type(descriptor.fFeatures, descriptor.cbElements)?;
    if descriptor.pvData.is_null() {
        return Err(XllError::INVALID_HANDLE);
    }

    let mut lower = 0;
    let mut upper = 0;

    // SAFETY: `array_ptr` is a live one-dimensional SAFEARRAY and `lower` is
    // writable output storage.
    let lower_status = unsafe { SafeArrayGetLBound(array_ptr, 1, &mut lower) };

    // SAFETY: `array_ptr` is a live one-dimensional SAFEARRAY and `upper` is
    // writable output storage.
    let upper_status = unsafe { SafeArrayGetUBound(array_ptr, 1, &mut upper) };

    if lower_status < 0 || upper_status < 0 {
        return Err(XllError::INVALID_HANDLE);
    }
    let count = checked_topic_part_count(lower, upper)?;
    if count != REQUIRED_RTD_TOPIC_PARTS || descriptor.rgsabound[0].cElements as usize != count {
        return Err(XllError::INVALID_HANDLE);
    }

    let mut vt = 0u16;

    // SAFETY: `array_ptr` is a live SAFEARRAY and `vt` is writable output
    // storage for its element VARTYPE.
    let vt_status = unsafe { SafeArrayGetVartype(array_ptr, &mut vt) };

    if vt_status < 0 || vt != element_type {
        return Err(XllError::INVALID_HANDLE);
    }

    let mut data = ptr::null_mut();
    // SAFETY: `array_ptr` is a live validated SAFEARRAY; `_access_guard`
    // guarantees the matching `SafeArrayUnaccessData` before returning.
    if unsafe { SafeArrayAccessData(array_ptr, &mut data) } < 0 {
        return Err(XllError::INVALID_HANDLE);
    }
    let _access_guard = SafeArrayDataGuard(array_ptr);
    let Some(data) = NonNull::new(data) else {
        return Err(XllError::INVALID_HANDLE);
    };

    let bstr = match vt {
        VT_BSTR => {
            // SAFETY: `VT_BSTR` + `cbElements == size_of::<*mut u16>()` +
            // `count == 1` guarantee one readable BSTR pointer slot at `data`.
            let bstr_ptr = unsafe { data.as_ptr().cast::<*mut u16>().read_unaligned() };
            NonNull::new(bstr_ptr).ok_or(XllError::INVALID_HANDLE)?
        }
        VT_VARIANT => {
            // SAFETY: `VT_VARIANT` + `cbElements == size_of::<VARIANT>()` +
            // `count == 1` guarantee one readable VARIANT slot at `data`.
            let variant_slot = unsafe { data.as_ptr().cast::<VARIANT>().read_unaligned() };
            // SAFETY: the SAFEARRAY element is an initialized VARIANT whose
            // header and discriminated payload may be inspected while locked.
            let variant = unsafe { variant_slot.Anonymous.Anonymous };
            if variant.vt != VT_BSTR {
                return Err(XllError::INVALID_HANDLE);
            }
            // SAFETY: the VARIANT discriminant was checked to be VT_BSTR,
            // so `bstrVal` is the active union member.
            let bstr_ptr = unsafe { variant.Anonymous.bstrVal as *mut u16 };
            NonNull::new(bstr_ptr).ok_or(XllError::INVALID_HANDLE)?
        }
        _ => return Err(XllError::INVALID_HANDLE),
    };

    // SAFETY: `bstr` is a live BSTR owned by the locked SAFEARRAY.
    let length = unsafe { SysStringLen(bstr.as_ptr()) } as usize;
    checked_topic_part_length(length)?;

    // SAFETY: a BSTR contains at least `length` UTF-16 code units while the
    // owning SAFEARRAY remains locked by `_access_guard`.
    let units = unsafe { std::slice::from_raw_parts(bstr.as_ptr(), length) };
    read(units)
}

fn decode_utf16_topic_key(units: &[u16]) -> XllResult<DecodedTopicKey> {
    if units.len() <= INLINE_TOPIC_KEY_BYTES && units.iter().all(|&unit| unit <= 0x7F) {
        let mut bytes = [0_u8; INLINE_TOPIC_KEY_BYTES];
        for (&unit, slot) in units.iter().zip(&mut bytes) {
            *slot = unit as u8;
        }
        return Ok(DecodedTopicKey::Inline {
            bytes,
            len: units.len(),
        });
    }
    let mut inline = [0_u8; INLINE_TOPIC_KEY_BYTES];
    let mut len = 0_usize;
    let mut fits_inline = true;
    for decoded in char::decode_utf16(units.iter().copied()) {
        let Ok(ch) = decoded else {
            return Err(XllError::validation(
                "RTD topic",
                InputError::Malformed("RTD topic key is not valid UTF-16"),
            ));
        };
        let char_len = ch.len_utf8();
        if fits_inline && len + char_len <= INLINE_TOPIC_KEY_BYTES {
            ch.encode_utf8(&mut inline[len..len + char_len]);
            len += char_len;
        } else {
            fits_inline = false;
        }
    }
    if fits_inline {
        Ok(DecodedTopicKey::Inline { bytes: inline, len })
    } else {
        String::from_utf16(units)
            .map(DecodedTopicKey::Owned)
            .map_err(|_| {
                XllError::validation(
                    "RTD topic",
                    InputError::Malformed("RTD topic key is not valid UTF-16"),
                )
            })
    }
}

pub(super) unsafe fn decode_topic_key_from_safearray(
    strings: *mut *mut SAFEARRAY,
) -> XllResult<DecodedTopicKey> {
    // SAFETY: forwards the caller's live SAFEARRAY pointer; the array lock is
    // released inside `with_safearray_topic_units` before returning.
    unsafe { with_safearray_topic_units(strings, decode_utf16_topic_key) }
}

#[cfg(test)]
pub(super) unsafe fn topic_key_from_safearray(strings: *mut *mut SAFEARRAY) -> XllResult<String> {
    // SAFETY: forwards the caller's live SAFEARRAY pointer.
    unsafe {
        with_safearray_topic_units(strings, |units| {
            String::from_utf16(units).map_err(|_| {
                XllError::validation(
                    "RTD topic",
                    InputError::Malformed("RTD topic key is not valid UTF-16"),
                )
            })
        })
    }
}

struct SafeArrayDataGuard(*mut SAFEARRAY);

impl Drop for SafeArrayDataGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was successfully locked by `SafeArrayAccessData`
        // and has not yet been unlocked.
        let _ = unsafe { SafeArrayUnaccessData(self.0) };
    }
}
