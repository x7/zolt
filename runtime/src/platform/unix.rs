//! macOS and Linux.

use std::net::{SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr;

const GUARD_SIZE: usize = 64 * 1024;

pub fn exit(code: i32) -> ! {
    unsafe { libc::_exit(code) }
}

// ----- Memory -----

/// Reserves a range of zeroed memory, or returns `None`.
pub fn reserve(size: usize) -> Option<usize> {
    let address = unsafe {
        libc::mmap(
            ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    (address != libc::MAP_FAILED).then_some(address as usize)
}

/// Makes part of a reserved range usable. The system does that by itself here.
pub fn commit(_address: usize, _size: usize) -> bool {
    true
}

/// How much memory this computer has.
pub fn memory_size() -> Option<usize> {
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    (pages > 0 && page_size > 0).then(|| (pages as usize).saturating_mul(page_size as usize))
}

// ----- Stacks -----

/// A stack that can be left and continued later.
pub struct Stack {
    start: usize,
    size: usize,
    /// Where it was when it was last left.
    saved: usize,
}

impl Stack {
    /// Prepares the thread itself, before any other stack is used.
    pub fn of_thread() -> Stack {
        unsafe {
            install_overflow_handler();
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        Stack {
            start: 0,
            size: 0,
            saved: 0,
        }
    }

    pub fn new(size: usize, entry: extern "C" fn() -> !) -> Option<Stack> {
        let size = size + GUARD_SIZE;
        let start = reserve(size)?;
        unsafe {
            libc::mprotect(start as *mut _, GUARD_SIZE, libc::PROT_NONE);
            Some(Stack {
                start,
                size,
                saved: prepare_stack(start + size, entry),
            })
        }
    }

    /// Has to be called on a new stack before anything else.
    pub fn has_started(&mut self) {
        set_guard(self.start);
    }

    /// The part in use, given where it currently is. Without a position, the
    /// one from when it was last left is used.
    pub fn used_range(&self, position: Option<usize>) -> (usize, usize) {
        (position.unwrap_or(self.saved), self.start + self.size)
    }

    /// Leaves `from`, which has to be the current stack, and continues `to`.
    pub unsafe fn switch(from: *mut Stack, to: *const Stack) {
        set_guard((*to).start);
        switch_stack(&raw mut (*from).saved, (*to).saved);
    }

    pub fn top(&self) -> usize {
        self.start + self.size
    }

    pub fn free(self) {
        unsafe { libc::munmap(self.start as *mut _, self.size) };
    }
}

/// Saves the current registers and stack position in `save`, then continues
/// from the position in `resume`.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn switch_stack(save: *mut usize, resume: usize) {
    std::arch::naked_asm!(
        "sub sp, sp, #176",
        "stp x19, x20, [sp, #0]",
        "stp x21, x22, [sp, #16]",
        "stp x23, x24, [sp, #32]",
        "stp x25, x26, [sp, #48]",
        "stp x27, x28, [sp, #64]",
        "stp x29, x30, [sp, #80]",
        "stp d8, d9, [sp, #96]",
        "stp d10, d11, [sp, #112]",
        "stp d12, d13, [sp, #128]",
        "stp d14, d15, [sp, #144]",
        "mov x9, sp",
        "str x9, [x0]",
        "mov sp, x1",
        "ldp x19, x20, [sp, #0]",
        "ldp x21, x22, [sp, #16]",
        "ldp x23, x24, [sp, #32]",
        "ldp x25, x26, [sp, #48]",
        "ldp x27, x28, [sp, #64]",
        "ldp x29, x30, [sp, #80]",
        "ldp d8, d9, [sp, #96]",
        "ldp d10, d11, [sp, #112]",
        "ldp d12, d13, [sp, #128]",
        "ldp d14, d15, [sp, #144]",
        "add sp, sp, #176",
        "ret",
    )
}

/// Prepares a new stack so that switching to it calls `entry`.
#[cfg(target_arch = "aarch64")]
unsafe fn prepare_stack(top: usize, entry: extern "C" fn() -> !) -> usize {
    let position = top - 176;
    ptr::write_bytes(position as *mut u8, 0, 176);
    *((position + 88) as *mut usize) = entry as *const () as usize;
    position
}

/// Room for what `capture_registers` writes.
pub const REGISTERS: usize = 12;

/// Copies the registers that may hold pointers owned by callers.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub unsafe extern "C" fn capture_registers(buffer: *mut usize) {
    std::arch::naked_asm!(
        "stp x19, x20, [x0, #0]",
        "stp x21, x22, [x0, #16]",
        "stp x23, x24, [x0, #32]",
        "stp x25, x26, [x0, #48]",
        "stp x27, x28, [x0, #64]",
        "ret",
    )
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "C" fn switch_stack(save: *mut usize, resume: usize) {
    std::arch::naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

#[cfg(target_arch = "x86_64")]
unsafe fn prepare_stack(top: usize, entry: extern "C" fn() -> !) -> usize {
    // Six registers, the return address, and a slot that keeps the stack
    // aligned the way a call would leave it.
    let position = top - 64;
    ptr::write_bytes(position as *mut u8, 0, 64);
    *((position + 48) as *mut usize) = entry as *const () as usize;
    position
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn capture_registers(buffer: *mut usize) {
    std::arch::naked_asm!(
        "mov [rdi], rbx",
        "mov [rdi + 8], rbp",
        "mov [rdi + 16], r12",
        "mov [rdi + 24], r13",
        "mov [rdi + 32], r14",
        "mov [rdi + 40], r15",
        "ret",
    )
}

// ----- Stack overflow -----

/// Start of the guard area of the current stack.
static mut GUARD: usize = 0;

fn set_guard(start: usize) {
    unsafe { GUARD = start };
}

unsafe fn install_overflow_handler() {
    // The handler needs a stack of its own, since the task's one is full.
    let size = 64 * 1024;
    let stack = libc::stack_t {
        ss_sp: libc::malloc(size),
        ss_flags: 0,
        ss_size: size,
    };
    libc::sigaltstack(&stack, ptr::null_mut());

    let mut action: libc::sigaction = std::mem::zeroed();
    action.sa_sigaction = on_bad_access as *const () as usize;
    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    libc::sigaction(libc::SIGSEGV, &action, ptr::null_mut());
    libc::sigaction(libc::SIGBUS, &action, ptr::null_mut());
}

/// Compiled functions touch their stack this far ahead when they start. So
/// when a stack is full, that shows before calling anything else, while
/// everything is in order, and with enough room left to call the runtime.
const CHECKED_AHEAD: usize = 32 * 1024;

extern "C" fn on_bad_access(signal: i32, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
    unsafe {
        let address = (*info).si_addr() as usize;
        if address < GUARD || address >= GUARD + GUARD_SIZE {
            // This is a real crash, so let the system report it.
            libc::signal(signal, libc::SIG_DFL);
            return;
        }
        let (code, stack) = position(context as *mut libc::ucontext_t);
        let was_checking = *stack as usize >= address + CHECKED_AHEAD / 2;
        if was_checking && crate::tasks::is_guarded() {
            // Go on in `stack_is_full`, at the other end of the stack.
            *code = stack_is_full as *const () as _;
            *stack = (crate::tasks::stack_top() - 64) as _;
            #[cfg(target_arch = "x86_64")]
            {
                // As if it had been called.
                *stack -= 8;
            }
            return;
        }
        crate::fail_for_good(super::OVERFLOW_MESSAGE);
    }
}

extern "C" fn stack_is_full() -> ! {
    crate::fail(super::OVERFLOW_MESSAGE)
}

/// Where a signal keeps the position in the code and on the stack.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe fn position(context: *mut libc::ucontext_t) -> (*mut u64, *mut u64) {
    let state = &raw mut (*(*context).uc_mcontext).__ss;
    (&raw mut (*state).__pc, &raw mut (*state).__sp)
}

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
unsafe fn position(context: *mut libc::ucontext_t) -> (*mut u64, *mut u64) {
    let state = &raw mut (*(*context).uc_mcontext).__ss;
    (&raw mut (*state).__rip, &raw mut (*state).__rsp)
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
unsafe fn position(context: *mut libc::ucontext_t) -> (*mut u64, *mut u64) {
    let state = &raw mut (*context).uc_mcontext;
    (&raw mut (*state).pc, &raw mut (*state).sp)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe fn position(context: *mut libc::ucontext_t) -> (*mut i64, *mut i64) {
    let registers = &raw mut (*context).uc_mcontext.gregs;
    (
        &raw mut (*registers)[libc::REG_RIP as usize],
        &raw mut (*registers)[libc::REG_RSP as usize],
    )
}

// ----- Sockets -----

pub type Waiting = libc::pollfd;

pub fn wait_to_read(socket: i64) -> Waiting {
    waiting(socket, libc::POLLIN)
}

pub fn wait_to_write(socket: i64) -> Waiting {
    waiting(socket, libc::POLLOUT)
}

fn waiting(socket: i64, events: i16) -> Waiting {
    libc::pollfd {
        fd: socket as i32,
        events,
        revents: 0,
    }
}

/// Waits until a socket is ready. A timeout of -1 means forever.
pub fn poll(sockets: &mut [Waiting], timeout: i32) -> bool {
    unsafe { libc::poll(sockets.as_mut_ptr(), sockets.len() as _, timeout) > 0 }
}

/// The number the system knows a socket by.
pub fn socket_number(socket: &impl AsRawFd) -> i64 {
    i64::from(socket.as_raw_fd())
}

/// Allows more than the few hundred connections that are common by default.
pub fn allow_many_sockets() {
    const WANTED: libc::rlim_t = 10240;
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < WANTED {
            limit.rlim_cur = WANTED.min(limit.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// Starts connecting without waiting for it. The flag says whether it is
/// still going on.
pub fn start_connecting(address: &SocketAddr) -> std::io::Result<(TcpStream, bool)> {
    use std::io::Error;
    unsafe {
        let mut storage: libc::sockaddr_storage = std::mem::zeroed();
        let (family, length) = match address {
            SocketAddr::V4(address) => {
                let target = &mut *(ptr::addr_of_mut!(storage) as *mut libc::sockaddr_in);
                target.sin_family = libc::AF_INET as _;
                target.sin_port = address.port().to_be();
                target.sin_addr.s_addr = u32::from_ne_bytes(address.ip().octets());
                (libc::AF_INET, std::mem::size_of::<libc::sockaddr_in>())
            }
            SocketAddr::V6(address) => {
                let target = &mut *(ptr::addr_of_mut!(storage) as *mut libc::sockaddr_in6);
                target.sin6_family = libc::AF_INET6 as _;
                target.sin6_port = address.port().to_be();
                target.sin6_addr.s6_addr = address.ip().octets();
                target.sin6_scope_id = address.scope_id();
                (libc::AF_INET6, std::mem::size_of::<libc::sockaddr_in6>())
            }
        };
        let socket = libc::socket(family, libc::SOCK_STREAM, 0);
        if socket < 0 {
            return Err(Error::last_os_error());
        }
        // Closes the socket if anything below fails.
        let stream = TcpStream::from_raw_fd(socket);
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        libc::fcntl(socket, libc::F_SETFD, libc::FD_CLOEXEC);

        let target = ptr::addr_of!(storage) as *const libc::sockaddr;
        if libc::connect(socket, target, length as libc::socklen_t) == 0 {
            return Ok((stream, false));
        }
        let error = Error::last_os_error();
        if error.raw_os_error() == Some(libc::EINPROGRESS) {
            Ok((stream, true))
        } else {
            Err(error)
        }
    }
}
