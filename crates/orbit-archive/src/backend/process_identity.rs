use std::ffi::{CStr, c_char, c_int, c_uint};

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Unchecked,
    Desktop,
    Valid,
    Corrected,
    Shared,
    Unavailable,
    RenameFailed,
    VerificationFailed,
}

#[repr(C)]
struct Identity {
    state: State,
    original_length: c_int,
    current_length: c_int,
    native_result: c_int,
}

impl Identity {
    fn new(state: State) -> Self {
        Self {
            state,
            original_length: -1,
            current_length: -1,
            native_result: 0,
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn orbit_process_state(state: c_uint) -> *const c_char {
    match state {
        value if value == State::Desktop as u32 => c"desktop",
        value if value == State::Valid as u32 => c"name-valid",
        value if value == State::Corrected as u32 => c"short-name-corrected",
        value if value == State::Shared as u32 => c"shared-process-unchanged",
        value if value == State::Unavailable as u32 => c"unavailable",
        value if value == State::RenameFailed as u32 => c"rename-failed",
        value if value == State::VerificationFailed as u32 => c"verification-failed",
        _ => c"not-checked",
    }
    .as_ptr()
}

#[unsafe(no_mangle)]
extern "C" fn orbit_process_unchecked(desktop: bool) -> Identity {
    Identity::new(if desktop {
        State::Desktop
    } else {
        State::Unchecked
    })
}

fn name_length(name: &[u8]) -> Option<c_int> {
    name.iter()
        .position(|&byte| byte == 0)
        .map(|len| len as c_int)
}

fn repair(
    mut read_name: impl FnMut(&mut [u8; 64]) -> c_int,
    rename: impl FnOnce(&CStr) -> Option<c_int>,
) -> Identity {
    let mut identity = Identity::new(State::Unavailable);
    let mut name = [0; 64];
    identity.native_result = read_name(&mut name);
    if identity.native_result != 0 {
        return identity;
    }
    let Some(length) = name_length(&name) else {
        return identity;
    };
    identity.original_length = length;
    identity.current_length = length;
    if length > 2 {
        identity.state = State::Valid;
        return identity;
    }
    let target = c"orbit_store.elf";
    let Some(result) = rename(target) else {
        return identity;
    };
    identity.native_result = result;
    identity.current_length = -1;
    if result != 0 {
        identity.state = State::RenameFailed;
        return identity;
    }
    name.fill(0);
    identity.native_result = read_name(&mut name);
    if identity.native_result == 0
        && let Some(length) = name_length(&name)
    {
        identity.current_length = length;
    }
    identity.state =
        if CStr::from_bytes_until_nul(&name).ok() == Some(target) && identity.current_length >= 0 {
            State::Corrected
        } else {
            State::VerificationFailed
        };
    identity
}

type Lookup = unsafe extern "C" fn(c_uint, *const c_char) -> isize;

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_process_probe(lookup: Lookup) -> Identity {
    // This is the SDK's shared-process guard. A system process hosting the
    // payload must keep its original name.
    if unsafe { lookup(0x2001, c"sceKernelDlsym".as_ptr()) } != 0 {
        return Identity::new(State::Shared);
    }
    let getter = unsafe { lookup(1, c"sceKernelGetProcessName".as_ptr()) };
    if getter == 0 {
        return Identity::new(State::Unavailable);
    }
    type GetName = unsafe extern "C" fn(libc::pid_t, *mut c_char) -> c_int;
    type SetName = unsafe extern "C" fn(*const c_char) -> c_int;
    let get_name: GetName = unsafe { std::mem::transmute(getter) };
    repair(
        |output| unsafe { get_name(libc::getpid(), output.as_mut_ptr().cast()) },
        |name| {
            let setter = unsafe { lookup(1, c"sceKernelSetProcessName".as_ptr()) };
            if setter == 0 {
                return None;
            }
            let set_name: SetName = unsafe { std::mem::transmute(setter) };
            Some(unsafe { set_name(name.as_ptr()) })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_rename_when_the_process_already_has_a_long_name() {
        let result = repair(
            |name| {
                name[..7].copy_from_slice(b"sample\0");
                0
            },
            |_| panic!("well-formed name must be kept"),
        );
        assert_eq!(result.state, State::Valid);
        assert_eq!(result.current_length, 6);
    }

    #[test]
    fn verifies_the_process_name_after_renaming() {
        let mut names = [c"ab", c"wrong"].into_iter();
        let result = repair(
            |output| {
                let name = names.next().unwrap().to_bytes_with_nul();
                output[..name.len()].copy_from_slice(name);
                0
            },
            |name| {
                assert_eq!(name, c"orbit_store.elf");
                Some(0)
            },
        );
        assert_eq!(result.state, State::VerificationFailed);
        assert_eq!(result.original_length, 2);
        assert_eq!(result.current_length, 5);
    }
}
