use std::arch::asm;
use std::ffi::{c_char, c_int, c_void};

#[repr(i32)]
enum Call {
    FstatAt = 493,
    LinkAt = 495,
    MkdirAt = 496,
    OpenAt = 499,
    RenameAt = 501,
    UnlinkAt = 503,
    Futimens = 691,
}

fn filesystem_call(call: Call, a: isize, b: isize, c: isize, d: isize, e: isize) -> c_int {
    let result: isize;
    let failed: u8;
    // The PS5 FreeBSD ABI returns errno in RAX with carry set. These calls
    // can access memory through their pointer arguments.
    unsafe {
        asm!(
            "syscall",
            "setc {failed}",
            failed = lateout(reg_byte) failed,
            inlateout("rax") call as isize => result,
            in("rdi") a, in("rsi") b, in("rdx") c, in("r10") d, in("r8") e,
            lateout("rcx") _, lateout("r11") _,
            options(nostack),
        );
    }
    if failed != 0 {
        errno::set_errno(errno::Errno(result as c_int));
        -1
    } else {
        result as c_int
    }
}

#[unsafe(no_mangle)]
extern "C" fn orbit_ps5_openat(
    dir: c_int,
    path: *const c_char,
    flags: c_int,
    mode: c_int,
) -> c_int {
    filesystem_call(
        Call::OpenAt,
        dir as isize,
        path as isize,
        flags as isize,
        mode as isize,
        0,
    )
}

#[unsafe(no_mangle)]
extern "C" fn __wrap_mkdirat(dir: c_int, path: *const c_char, mode: libc::mode_t) -> c_int {
    filesystem_call(
        Call::MkdirAt,
        dir as isize,
        path as isize,
        mode as isize,
        0,
        0,
    )
}

#[unsafe(no_mangle)]
extern "C" fn __wrap_fstatat(
    dir: c_int,
    path: *const c_char,
    stat: *mut c_void,
    flags: c_int,
) -> c_int {
    filesystem_call(
        Call::FstatAt,
        dir as isize,
        path as isize,
        stat as isize,
        flags as isize,
        0,
    )
}

#[unsafe(no_mangle)]
extern "C" fn __wrap_linkat(
    from: c_int,
    source: *const c_char,
    to: c_int,
    target: *const c_char,
    flags: c_int,
) -> c_int {
    filesystem_call(
        Call::LinkAt,
        from as isize,
        source as isize,
        to as isize,
        target as isize,
        flags as isize,
    )
}

#[unsafe(no_mangle)]
extern "C" fn __wrap_renameat(
    from: c_int,
    source: *const c_char,
    to: c_int,
    target: *const c_char,
) -> c_int {
    filesystem_call(
        Call::RenameAt,
        from as isize,
        source as isize,
        to as isize,
        target as isize,
        0,
    )
}

#[unsafe(no_mangle)]
extern "C" fn __wrap_unlinkat(dir: c_int, path: *const c_char, flags: c_int) -> c_int {
    filesystem_call(
        Call::UnlinkAt,
        dir as isize,
        path as isize,
        flags as isize,
        0,
        0,
    )
}

#[unsafe(no_mangle)]
extern "C" fn __wrap_futimens(fd: c_int, times: *const c_void) -> c_int {
    // The PS5 uses 691 for futimens, which FreeBSD exposes as 546.
    filesystem_call(Call::Futimens, fd as isize, times as isize, 0, 0, 0)
}
