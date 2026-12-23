//! Lightweight tasks, channels and waiting for I/O.
//!
//! Every task has its own stack and they take turns on a single thread. A task
//! runs until it waits for something: a channel, a timer or a socket.

use crate::heap::allocate;
use crate::platform::{self, capture_registers, Stack, Waiting};
use crate::values::{new_string, Str};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::net::UdpSocket;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const MAIN_STACK: usize = 512 * 1024 * 1024;
const TASK_STACK: usize = 256 * 1024;
const SPARE_STACKS: usize = 256;
const NOBODY: i64 = -1;

struct Task {
    /// Taken away when the task is finished.
    stack: Option<Stack>,
    /// The closure this task runs. Zero for the main task.
    closure: u64,
    /// A value being passed through a channel.
    slot: u64,
    /// Whether the last receive got a value.
    received: bool,
    /// Next task waiting on the same channel.
    next: i64,
    /// The task that hears about it when this one finishes or crashes.
    guardian: i64,
    /// Whether the last wait for a socket took too long.
    timed_out: bool,
    alive: bool,
    /// Its stack was left in the middle of something, so nobody can use it.
    crashed: bool,
}

/// A task that can go on once a socket is ready.
struct SocketWait {
    waiting: Waiting,
    task: usize,
    /// The number the program knows the socket by.
    socket: i64,
    until: Option<Instant>,
}

struct Scheduler {
    tasks: Vec<Task>,
    unused: Vec<usize>,
    spare_stacks: Vec<Stack>,
    ready: VecDeque<usize>,
    sleeping: BinaryHeap<Reverse<(Instant, usize)>>,
    waiting_io: Vec<SocketWait>,
    /// Tasks waiting for work on other threads, and whether it is done.
    elsewhere: Vec<(Arc<AtomicBool>, usize)>,
    /// Other threads send something here when they are done.
    alarm: Option<UdpSocket>,
    current: usize,
    /// Whether a task is running, and not the scheduler itself.
    in_task: bool,
    /// The scheduler's own stack.
    stack: Stack,
    main: extern "C" fn(),
    turns: usize,
}

static mut SCHEDULER: *mut Scheduler = ptr::null_mut();

fn scheduler() -> &'static mut Scheduler {
    unsafe { &mut *SCHEDULER }
}

// ----- Running tasks -----

/// Runs a program: starts the heap, calls `main` as the first task, and exits
/// the process when it returns.
#[no_mangle]
pub extern "C" fn zolt_start(main: extern "C" fn(), globals: *const u64, global_count: i64) -> ! {
    std::panic::set_hook(Box::new(|details| crate::fail_for_good(&details.to_string())));
    crate::values::choose_hash_seed();
    crate::heap::start(globals, global_count as usize);
    unsafe {
        SCHEDULER = Box::into_raw(Box::new(Scheduler {
            tasks: Vec::new(),
            unused: Vec::new(),
            spare_stacks: Vec::new(),
            ready: VecDeque::new(),
            sleeping: BinaryHeap::new(),
            waiting_io: Vec::new(),
            elsewhere: Vec::new(),
            alarm: None,
            current: 0,
            in_task: false,
            stack: Stack::of_thread(),
            main,
            turns: 0,
        }));
    }
    scheduler().add(new_stack(MAIN_STACK), 0);
    scheduler().run()
}

fn new_stack(size: usize) -> Stack {
    match Stack::new(size, run_tasks) {
        Some(stack) => stack,
        None => crate::fail("could not create a stack for a new task"),
    }
}

/// Runs the current task, and later the ones that get this stack after it.
extern "C" fn run_tasks() -> ! {
    scheduler().current_stack().has_started();
    loop {
        let closure = scheduler().tasks[scheduler().current].closure;
        if closure == 0 {
            (scheduler().main)();
            crate::exit(0);
        }
        unsafe {
            let code: extern "C" fn(u64) = std::mem::transmute(*(closure as *const usize));
            code(closure);
        }
        let scheduler = scheduler();
        let task = &mut scheduler.tasks[scheduler.current];
        task.alive = false;
        if task.guardian != NOBODY {
            scheduler.ready.push_front(task.guardian as usize);
        }
        scheduler.pause();
    }
}

impl Scheduler {
    fn add(&mut self, stack: Stack, closure: u64) -> usize {
        let task = Task {
            stack: Some(stack),
            closure,
            slot: 0,
            received: false,
            next: NOBODY,
            guardian: NOBODY,
            timed_out: false,
            alive: true,
            crashed: false,
        };
        let index = match self.unused.pop() {
            Some(index) => {
                self.tasks[index] = task;
                index
            }
            None => {
                self.tasks.push(task);
                self.tasks.len() - 1
            }
        };
        self.ready.push_back(index);
        index
    }

    fn spawn(&mut self, closure: u64) -> usize {
        let stack = match self.spare_stacks.pop() {
            Some(stack) => stack,
            None => new_stack(TASK_STACK),
        };
        self.add(stack, closure)
    }

    fn current_stack(&mut self) -> &mut Stack {
        self.tasks[self.current].stack.as_mut().expect("the task is running")
    }

    /// Stops the current task until something puts it back in the ready list.
    fn pause(&mut self) {
        let from: *mut Stack = self.current_stack();
        unsafe { Stack::switch(from, &self.stack) };
    }

    fn run(&mut self) -> ! {
        loop {
            self.turns += 1;
            if self.ready.is_empty() || self.turns.is_multiple_of(64) {
                self.wake_waiting();
            }
            let Some(index) = self.ready.pop_front() else {
                continue;
            };
            self.current = index;
            let to: *const Stack = self.current_stack();
            self.in_task = true;
            unsafe { Stack::switch(&mut self.stack, to) };
            self.in_task = false;

            let task = &mut self.tasks[index];
            if !task.alive {
                task.closure = 0;
                task.slot = 0;
                let stack = task.stack.take().expect("the task was running");
                if !task.crashed && self.spare_stacks.len() < SPARE_STACKS {
                    self.spare_stacks.push(stack);
                } else {
                    stack.free();
                }
                self.unused.push(index);
            }
        }
    }

    /// Moves tasks whose timer or socket is due to the ready list. Blocks the
    /// thread when there is nothing else to run.
    fn wake_waiting(&mut self) {
        let timeout = if self.ready.is_empty() { self.time_to_wait() } else { 0 };
        if timeout != 0 {
            crate::flush();
        }

        let mut polls: Vec<Waiting> = self.waiting_io.iter().map(|wait| wait.waiting).collect();
        if let (Some(alarm), false) = (&self.alarm, self.elsewhere.is_empty()) {
            polls.push(platform::wait_to_read(platform::socket_number(alarm)));
        }
        if polls.is_empty() {
            if timeout > 0 {
                std::thread::sleep(Duration::from_millis(timeout as u64));
            }
        } else {
            platform::poll(&mut polls, timeout);
        }

        let now = Instant::now();
        let (ready, tasks) = (&mut self.ready, &mut self.tasks);
        let mut position = 0;
        self.waiting_io.retain(|wait| {
            let is_ready = polls[position].revents != 0;
            let is_late = wait.until.is_some_and(|until| until <= now);
            position += 1;
            if is_ready || is_late {
                tasks[wait.task].timed_out = !is_ready;
                ready.push_back(wait.task);
            }
            !is_ready && !is_late
        });

        if let (Some(alarm), false) = (&self.alarm, self.elsewhere.is_empty()) {
            while alarm.recv(&mut [0]).is_ok() {}
            self.elsewhere.retain(|(is_done, task)| {
                let is_done = is_done.load(Ordering::Acquire);
                if is_done {
                    ready.push_back(*task);
                }
                !is_done
            });
        }

        while let Some(Reverse((when, task))) = self.sleeping.peek().copied() {
            if when > now {
                break;
            }
            self.sleeping.pop();
            self.ready.push_back(task);
        }
    }

    /// Milliseconds until a task has to go on, or -1 if only a socket can
    /// make that happen.
    fn time_to_wait(&self) -> i32 {
        let timer = self.sleeping.peek().map(|Reverse((when, _))| *when);
        let sockets = self.waiting_io.iter().filter_map(|wait| wait.until);
        if let Some(when) = sockets.chain(timer).min() {
            let remaining = when.saturating_duration_since(Instant::now());
            return remaining.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        }
        if self.waiting_io.is_empty() && self.elsewhere.is_empty() {
            crate::fail("every task is waiting for another one, so the program is stuck");
        }
        -1
    }

    /// Whether there is only one task.
    fn is_alone(&self) -> bool {
        self.tasks.len() - self.unused.len() == 1
    }

    fn make_alarm(&mut self) -> std::io::Result<UdpSocket> {
        if self.alarm.is_none() {
            let alarm = UdpSocket::bind(("127.0.0.1", 0))?;
            // Connected to itself, so that nobody else can send anything.
            alarm.connect(alarm.local_addr()?)?;
            alarm.set_nonblocking(true)?;
            self.alarm = Some(alarm);
        }
        self.alarm.as_ref().expect("it was just made").try_clone()
    }
}

/// Does something slow on another thread, so that other tasks keep running.
pub fn run_elsewhere<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let scheduler = scheduler();
    if scheduler.is_alone() {
        crate::flush();
        return work();
    }
    let Ok(alarm) = scheduler.make_alarm() else {
        return work();
    };
    let (sender, receiver) = mpsc::channel();
    let is_done = Arc::new(AtomicBool::new(false));
    let done = is_done.clone();
    let thread = std::thread::Builder::new().spawn(move || {
        let _ = sender.send(work());
        done.store(true, Ordering::Release);
        let _ = alarm.send(&[0]);
    });
    if thread.is_err() {
        crate::fail("could not start a thread");
    }
    scheduler.elsewhere.push((is_done, scheduler.current));
    scheduler.pause();
    receiver.recv().expect("the thread sent a result")
}

/// Visits every range of memory that can hold references from tasks.
#[inline(never)]
pub fn for_each_root_range(mut visit: impl FnMut(usize, usize)) {
    let mut registers = [0usize; platform::REGISTERS];
    unsafe { capture_registers(registers.as_mut_ptr()) };
    let registers = std::hint::black_box(&registers);
    let here = registers.as_ptr() as usize;
    visit(here, here + std::mem::size_of_val(registers));

    let scheduler = scheduler();
    for (index, task) in scheduler.tasks.iter().enumerate() {
        let (true, Some(stack)) = (task.alive, &task.stack) else {
            continue;
        };
        let position = (index == scheduler.current).then_some(here);
        let (start, end) = stack.used_range(position);
        visit(start, end);
        let slot = &task.slot as *const u64 as usize;
        visit(slot, slot + 8);
        let closure = &task.closure as *const u64 as usize;
        visit(closure, closure + 8);
    }
}

#[no_mangle]
pub extern "C" fn zolt_spawn(closure: u64) {
    scheduler().spawn(closure);
}

#[no_mangle]
pub extern "C" fn zolt_sleep(milliseconds: i64) {
    let scheduler = scheduler();
    // Longer than a program could ever run is as good as forever.
    let milliseconds = milliseconds.clamp(0, 1 << 50) as u64;
    let when = Instant::now() + Duration::from_millis(milliseconds);
    scheduler.sleeping.push(Reverse((when, scheduler.current)));
    scheduler.pause();
}

/// Lets other tasks run for a moment.
#[no_mangle]
pub extern "C" fn zolt_yield() {
    let scheduler = scheduler();
    scheduler.ready.push_back(scheduler.current);
    scheduler.pause();
}

/// Waits until a socket can be read from or written to. Returns false when
/// that takes longer than `timeout` milliseconds; 0 means there is no limit.
pub fn wait_for_socket(waiting: Waiting, socket: i64, timeout: i64) -> bool {
    let scheduler = scheduler();
    let current = scheduler.current;
    let until = (timeout > 0)
        .then(|| Instant::now().checked_add(Duration::from_millis(timeout as u64)))
        .flatten();
    scheduler.tasks[current].timed_out = false;
    scheduler.waiting_io.push(SocketWait {
        waiting,
        task: current,
        socket,
        until,
    });
    scheduler.pause();
    !scheduler.tasks[current].timed_out
}

/// Wakes the tasks waiting for a socket, because it is being closed.
pub fn stop_waiting_for(socket: i64) {
    let scheduler = scheduler();
    let ready = &mut scheduler.ready;
    scheduler.waiting_io.retain(|wait| {
        if wait.socket == socket {
            ready.push_back(wait.task);
        }
        wait.socket != socket
    });
}

// ----- Crashes -----

/// Runs a closure as a task of its own and waits for it. Returns what went
/// wrong if it crashed, or null.
#[no_mangle]
pub extern "C" fn zolt_attempt(closure: u64) -> Str {
    let scheduler = scheduler();
    let current = scheduler.current;
    let child = scheduler.spawn(closure);
    scheduler.tasks[child].guardian = current as i64;
    scheduler.tasks[current].slot = 0;
    // There is no reason to let others go first.
    scheduler.ready.pop_back();
    scheduler.ready.push_front(child);
    scheduler.pause();
    std::mem::take(&mut scheduler.tasks[current].slot) as Str
}

/// Whether someone wants to know when the current task crashes.
pub fn is_guarded() -> bool {
    if unsafe { SCHEDULER.is_null() } {
        return false;
    }
    let scheduler = scheduler();
    scheduler.in_task && scheduler.tasks[scheduler.current].guardian != NOBODY
}

/// Gives up on the current task and tells its guardian why.
pub fn give_up(message: &str) -> ! {
    crate::strings::forget_unfinished();
    let scheduler = scheduler();
    let current = scheduler.current;
    // Taken first: if there isn't even memory for the message, stop for real.
    let guardian = std::mem::replace(&mut scheduler.tasks[current].guardian, NOBODY) as usize;
    let message = new_string(message.as_bytes());
    scheduler.tasks[guardian].slot = message as u64;
    scheduler.ready.push_front(guardian);
    scheduler.tasks[current].alive = false;
    scheduler.tasks[current].crashed = true;
    scheduler.pause();
    unreachable!("crashed tasks never go on")
}

/// Where the current task's stack begins. It grows down from there.
#[cfg(unix)]
pub fn stack_top() -> usize {
    scheduler().current_stack().top()
}

// ----- Channels -----

#[repr(C)]
pub struct Channel {
    capacity: i64,
    length: i64,
    head: i64,
    buffer: *mut u64,
    closed: i64,
    receivers: Queue,
    senders: Queue,
}

/// Tasks waiting in line, linked through `Task::next`.
#[repr(C)]
struct Queue {
    first: i64,
    last: i64,
}

impl Queue {
    fn push(&mut self, task: usize) {
        let tasks = &mut scheduler().tasks;
        tasks[task].next = NOBODY;
        if self.first == NOBODY {
            self.first = task as i64;
        } else {
            tasks[self.last as usize].next = task as i64;
        }
        self.last = task as i64;
    }

    fn pop(&mut self) -> Option<usize> {
        if self.first == NOBODY {
            return None;
        }
        let task = self.first as usize;
        self.first = scheduler().tasks[task].next;
        Some(task)
    }
}

#[no_mangle]
pub extern "C" fn zolt_channel_new(capacity: i64) -> *mut Channel {
    if capacity < 0 {
        crate::fail("a channel can't have a negative size");
    }
    let buffer = if capacity > 0 {
        allocate((capacity as usize).saturating_mul(8), true)
    } else {
        ptr::null_mut()
    };
    let channel = allocate(std::mem::size_of::<Channel>(), true) as *mut Channel;
    unsafe {
        *channel = Channel {
            capacity,
            length: 0,
            head: 0,
            buffer,
            closed: 0,
            receivers: Queue {
                first: NOBODY,
                last: NOBODY,
            },
            senders: Queue {
                first: NOBODY,
                last: NOBODY,
            },
        };
    }
    channel
}

impl Channel {
    fn push(&mut self, value: u64) {
        let position = (self.head + self.length) % self.capacity;
        unsafe { *self.buffer.add(position as usize) = value };
        self.length += 1;
    }

    fn pop(&mut self) -> u64 {
        let value = unsafe { std::mem::take(&mut *self.buffer.add(self.head as usize)) };
        self.head = (self.head + 1) % self.capacity;
        self.length -= 1;
        value
    }
}

#[no_mangle]
pub extern "C" fn zolt_channel_send(channel: &mut Channel, value: u64) {
    let scheduler = scheduler();
    if channel.closed != 0 {
        crate::fail("sent a value on a closed channel");
    }
    if let Some(receiver) = channel.receivers.pop() {
        let task = &mut scheduler.tasks[receiver];
        task.slot = value;
        task.received = true;
        scheduler.ready.push_back(receiver);
    } else if channel.length < channel.capacity {
        channel.push(value);
    } else {
        let current = scheduler.current;
        scheduler.tasks[current].slot = value;
        channel.senders.push(current);
        scheduler.pause();
    }
}

/// Waits for a value. Returns false once the channel is closed and empty;
/// otherwise the value is available from `zolt_channel_taken`.
#[no_mangle]
pub extern "C" fn zolt_channel_receive(channel: &mut Channel) -> i64 {
    let scheduler = scheduler();
    let current = scheduler.current;
    if channel.length > 0 {
        scheduler.tasks[current].slot = channel.pop();
        if let Some(sender) = channel.senders.pop() {
            channel.push(scheduler.tasks[sender].slot);
            scheduler.ready.push_back(sender);
        }
        return 1;
    }
    if let Some(sender) = channel.senders.pop() {
        scheduler.tasks[current].slot = scheduler.tasks[sender].slot;
        scheduler.ready.push_back(sender);
        return 1;
    }
    if channel.closed != 0 {
        return 0;
    }
    scheduler.tasks[current].received = false;
    channel.receivers.push(current);
    scheduler.pause();
    i64::from(scheduler.tasks[current].received)
}

#[no_mangle]
pub extern "C" fn zolt_channel_taken() -> u64 {
    let scheduler = scheduler();
    std::mem::take(&mut scheduler.tasks[scheduler.current].slot)
}

#[no_mangle]
pub extern "C" fn zolt_channel_close(channel: &mut Channel) {
    channel.closed = 1;
    while let Some(receiver) = channel.receivers.pop() {
        scheduler().ready.push_back(receiver);
    }
}

#[no_mangle]
pub extern "C" fn zolt_channel_len(channel: &Channel) -> i64 {
    channel.length
}
