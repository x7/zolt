//! Windows 10 and newer.

use std::ffi::c_void;
use std::net::{SocketAddr, TcpStream};
use std::os::windows::io::{AsRawSocket, FromRawSocket};
use std::ptr;

type Handle = *mut c_void;

#[link(name = "kernel32")]
extern "system" {
    fn ExitProcess(code: u32) -> !;
    fn VirtualAlloc(address: *mut c_void, size: usize, kind: u32, access: u32) -> *mut c_void;
    fn ConvertThreadToFiberEx(parameter: *mut c_void, flags: u32) -> Handle;
    fn CreateFiberEx(
        commit: usize,
        reserve: usize,
        flags: u32,
        start: extern "system" fn(*mut c_void),
        parameter: *mut c_void,
    ) -> Handle;
    fn SwitchToFiber(fiber: Handle);
    fn DeleteFiber(fiber: Handle);
    fn GetCurrentThreadStackLimits(low: *mut usize, high: *mut usize);
    fn SetThreadStackGuarantee(size: *mut u32) -> i32;
    fn AddVectoredExceptionHandler(
        first: u32,
        handler: extern "system" fn(*mut ExceptionPointers) -> i32,
    ) -> Handle;
    fn GlobalMemoryStatusEx(status: *mut u64) -> i32;
    fn GetStdHandle(which: u32) -> Handle;
    fn GetConsoleMode(console: Handle, mode: *mut u32) -> i32;
    fn SetConsoleMode(console: Handle, mode: u32) -> i32;
}

#[link(name = "ws2_32")]
extern "system" {
    fn WSAStartup(version: u16, details: *mut c_void) -> i32;
    fn WSASocketW(
        family: i32,
        kind: i32,
        protocol: i32,
        info: *const c_void,
        group: u32,
        flags: u32,
    ) -> usize;
    fn connect(socket: usize, address: *const c_void, length: i32) -> i32;
    fn WSAPoll(sockets: *mut Waiting, count: u32, timeout: i32) -> i32;
}

pub fn exit(code: i32) -> ! {
    unsafe { ExitProcess(code as u32) }
}

/// Older terminals only show colors after being asked to.
pub fn enable_colors() {
    const OUTPUT: u32 = -11i32 as u32;
    const ERRORS: u32 = -12i32 as u32;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 4;
    for which in [OUTPUT, ERRORS] {
        unsafe {
            let console = GetStdHandle(which);
            let mut mode = 0;
            if GetConsoleMode(console, &mut mode) != 0 {
                SetConsoleMode(console, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}

// ----- Memory -----

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const PAGE_READWRITE: u32 = 4;

/// Reserves a range of addresses, or returns `None`. Parts of it have to be
/// committed before they can be used.
pub fn reserve(size: usize) -> Option<usize> {
    let address = unsafe { VirtualAlloc(ptr::null_mut(), size, MEM_RESERVE, PAGE_READWRITE) };
    (!address.is_null()).then_some(address as usize)
}

/// Makes part of a reserved range usable. New memory is zeroed.
pub fn commit(address: usize, size: usize) -> bool {
    unsafe { !VirtualAlloc(address as *mut _, size, MEM_COMMIT, PAGE_READWRITE).is_null() }
}

/// How much memory this computer has.
pub fn memory_size() -> Option<usize> {
    // A `MEMORYSTATUSEX`: its own size in bytes, then the total in the second
    // word, then six numbers that don't matter here.
    let mut status = [0u64; 8];
    status[0] = std::mem::size_of_val(&status) as u64;
    let worked = unsafe { GlobalMemoryStatusEx(status.as_mut_ptr()) } != 0;
    worked.then_some(status[1] as usize)
}

// ----- Stacks -----

const FIBER_FLAG_FLOAT_SWITCH: u32 = 1;
const FIRST_COMMIT: usize = 16 * 1024;
/// Left over for reporting that a stack is full.
const OVERFLOW_ROOM: u32 = 32 * 1024;

/// A stack that can be left and continued later. Windows calls these fibers
/// and makes their stacks grow by itself.
pub struct Stack {
    fiber: Handle,
    /// Where it was when it was last left. Zero before it has started.
    saved: usize,
    end: usize,
}

impl Stack {
    /// Prepares the thread itself, before any other stack is used.
    pub fn of_thread() -> Stack {
        unsafe {
            enable_colors();
            AddVectoredExceptionHandler(1, on_exception);
            let fiber = ConvertThreadToFiberEx(ptr::null_mut(), FIBER_FLAG_FLOAT_SWITCH);
            if fiber.is_null() {
                crate::fail("could not prepare the main thread");
            }
            Stack {
                fiber,
                saved: 0,
                end: 0,
            }
        }
    }

    pub fn new(size: usize, entry: extern "C" fn() -> !) -> Option<Stack> {
        let size = size + OVERFLOW_ROOM as usize;
        let fiber = unsafe {
            CreateFiberEx(
                FIRST_COMMIT,
                size,
                FIBER_FLAG_FLOAT_SWITCH,
                start_fiber,
                entry as *mut c_void,
            )
        };
        (!fiber.is_null()).then_some(Stack {
            fiber,
            saved: 0,
            end: 0,
        })
    }

    /// Has to be called on a new stack before anything else.
    pub fn has_started(&mut self) {
        unsafe {
            let mut low = 0;
            GetCurrentThreadStackLimits(&mut low, &mut self.end);
            let mut room = OVERFLOW_ROOM;
            SetThreadStackGuarantee(&mut room);
        }
    }

    /// The part in use, given where it currently is. Without a position, the
    /// one from when it was last left is used.
    pub fn used_range(&self, position: Option<usize>) -> (usize, usize) {
        (position.unwrap_or(self.saved), self.end)
    }

    /// Leaves `from`, which has to be the current stack, and continues `to`.
    #[inline(never)]
    pub unsafe fn switch(from: *mut Stack, to: *const Stack) {
        // Windows keeps the registers somewhere else, where the garbage
        // collector doesn't look. So put a copy on the stack.
        let mut registers = [0usize; REGISTERS];
        capture_registers(registers.as_mut_ptr());
        (*from).saved = std::hint::black_box(registers.as_ptr()) as usize;
        SwitchToFiber((*to).fiber);
        std::hint::black_box(&registers);
    }

    pub fn free(self) {
        unsafe { DeleteFiber(self.fiber) };
    }
}

extern "system" fn start_fiber(entry: *mut c_void) {
    let entry: extern "C" fn() -> ! = unsafe { std::mem::transmute(entry) };
    entry()
}

/// Room for what `capture_registers` writes.
#[cfg(target_arch = "x86_64")]
pub const REGISTERS: usize = 28;

/// Copies the registers that may hold pointers owned by callers.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn capture_registers(buffer: *mut usize) {
    std::arch::naked_asm!(
        "mov [rcx], rbx",
        "mov [rcx + 8], rbp",
        "mov [rcx + 16], rdi",
        "mov [rcx + 24], rsi",
        "mov [rcx + 32], r12",
        "mov [rcx + 40], r13",
        "mov [rcx + 48], r14",
        "mov [rcx + 56], r15",
        "movups [rcx + 64], xmm6",
        "movups [rcx + 80], xmm7",
        "movups [rcx + 96], xmm8",
        "movups [rcx + 112], xmm9",
        "movups [rcx + 128], xmm10",
        "movups [rcx + 144], xmm11",
        "movups [rcx + 160], xmm12",
        "movups [rcx + 176], xmm13",
        "movups [rcx + 192], xmm14",
        "movups [rcx + 208], xmm15",
        "ret",
    )
}

#[cfg(not(target_arch = "x86_64"))]
compile_error!("on Windows, Zolt has to be built for x86_64; ARM computers can run that too");

// ----- Stack overflow -----

#[repr(C)]
struct ExceptionPointers {
    /// Starts with the kind of exception.
    record: *const u32,
    context: *const c_void,
}

extern "system" fn on_exception(exception: *mut ExceptionPointers) -> i32 {
    const STACK_OVERFLOW: u32 = 0xC000_00FD;
    const CONTINUE_SEARCH: i32 = 0;
    if unsafe { *(*exception).record } == STACK_OVERFLOW {
        // Windows can't tell whether the task was in the middle of something
        // that other tasks need, so this always ends the program.
        crate::fail_for_good(super::OVERFLOW_MESSAGE);
    }
    CONTINUE_SEARCH
}

// ----- Sockets -----

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Waiting {
    socket: usize,
    events: i16,
    pub revents: i16,
}

pub fn wait_to_read(socket: i64) -> Waiting {
    const POLLIN: i16 = 0x300;
    waiting(socket, POLLIN)
}

pub fn wait_to_write(socket: i64) -> Waiting {
    const POLLOUT: i16 = 0x10;
    waiting(socket, POLLOUT)
}

fn waiting(socket: i64, events: i16) -> Waiting {
    Waiting {
        socket: socket as usize,
        events,
        revents: 0,
    }
}

/// Waits until a socket is ready. A timeout of -1 means forever.
pub fn poll(sockets: &mut [Waiting], timeout: i32) -> bool {
    unsafe { WSAPoll(sockets.as_mut_ptr(), sockets.len() as u32, timeout) > 0 }
}

/// The number the system knows a socket by.
pub fn socket_number(socket: &impl AsRawSocket) -> i64 {
    socket.as_raw_socket() as i64
}

/// There is no low limit on Windows.
pub fn allow_many_sockets() {}

/// Windows wants to know before a program uses sockets. Rust does this for
/// its own functions, but only when they are called.
unsafe fn start_networking() {
    static mut HAS_STARTED: bool = false;
    const VERSION: u16 = 0x0202;
    if !HAS_STARTED {
        // Room for a `WSADATA`, which takes 408 bytes.
        let mut details = [0u64; 64];
        WSAStartup(VERSION, details.as_mut_ptr() as *mut _);
        HAS_STARTED = true;
    }
}

/// Starts connecting without waiting for it. The flag says whether it is
/// still going on.
pub fn start_connecting(address: &SocketAddr) -> std::io::Result<(TcpStream, bool)> {
    use std::io::Error;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;
    const SOCK_STREAM: i32 = 1;
    const WSA_FLAG_OVERLAPPED: u32 = 0x01;
    const WSA_FLAG_NO_HANDLE_INHERIT: u32 = 0x80;
    const WSAEWOULDBLOCK: i32 = 10035;

    // The bytes of a `sockaddr_in` or a `sockaddr_in6`.
    let mut target = Vec::with_capacity(28);
    let family = if address.is_ipv4() { AF_INET } else { AF_INET6 };
    target.extend_from_slice(&family.to_ne_bytes());
    target.extend_from_slice(&address.port().to_be_bytes());
    match address {
        SocketAddr::V4(address) => {
            target.extend_from_slice(&address.ip().octets());
            target.extend_from_slice(&[0; 8]);
        }
        SocketAddr::V6(address) => {
            target.extend_from_slice(&address.flowinfo().to_ne_bytes());
            target.extend_from_slice(&address.ip().octets());
            target.extend_from_slice(&address.scope_id().to_ne_bytes());
        }
    }

    unsafe {
        start_networking();
        let flags = WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT;
        let socket = WSASocketW(i32::from(family), SOCK_STREAM, 0, ptr::null(), 0, flags);
        if socket == usize::MAX {
            return Err(Error::last_os_error());
        }
        // Closes the socket if anything below fails.
        let stream = TcpStream::from_raw_socket(socket as u64);
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        if connect(socket, target.as_ptr() as *const _, target.len() as i32) == 0 {
            return Ok((stream, false));
        }
        let error = Error::last_os_error();
        if error.raw_os_error() == Some(WSAEWOULDBLOCK) {
            Ok((stream, true))
        } else {
            Err(error)
        }
    }
}
