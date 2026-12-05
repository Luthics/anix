//! Freestanding legacy Linux i386 (`int 0x80`, 0.01–2.4+ `a.out`/ELF) user ABI and bounded arena allocator.

use alloc::{ffi::CString, string::String, vec::Vec};
use core::alloc::{GlobalAlloc, Layout};
use core::arch::global_asm;
use core::cell::{Cell, UnsafeCell};
use core::ffi::CStr;
use core::ptr::NonNull;
use linked_list_allocator::Heap;

global_asm!(include_str!("../boot/start.S"));

pub enum Invocation {
    Boot,
    Help,
    Version,
    Run {
        agent: &'static CStr,
        context: Option<&'static CStr>,
        model: Option<&'static str>,
        max_turns: Option<u32>,
        quiet: bool,
        prompt: Option<String>,
    },
}

fn cstr_suffix(arg: &'static CStr, prefix_len: usize) -> Option<&'static CStr> {
    let bytes = arg.to_bytes_with_nul();
    CStr::from_bytes_with_nul(bytes.get(prefix_len..)?).ok()
}

fn parse_positive_u32(raw: &str) -> Result<u32, &'static str> {
    raw.parse::<u32>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or("expected a positive integer for --max-turns")
}

/// Read the arguments placed on the initial stack by the kernel's program loader.
///
/// # Safety
///
/// `stack` must be the untouched initial stack pointer for this process.
pub unsafe fn invocation(stack: *const usize) -> Result<Invocation, &'static str> {
    // SAFETY: the kernel supplies argc at the beginning of the initial stack.
    let count = unsafe { stack.read() };
    if count <= 1 || pid() == 1 {
        return Ok(Invocation::Boot);
    }
    // SAFETY: with at least two arguments, both layouts have these words.
    // Early a.out puts the argv pointer in the second word and stores argv at word 3.
    let argv = unsafe {
        let inline = stack.add(1);
        let indirect = stack.add(3);
        if inline.read() == indirect.addr() {
            indirect
        } else {
            inline
        }
    };

    let arg_at = |idx: usize| -> &'static CStr {
        // SAFETY: callers only index `1..count`, where the kernel placed valid C strings.
        unsafe { CStr::from_ptr(argv.add(idx).read() as *const _) }
    };

    let mut context: Option<&'static CStr> = None;
    let mut model: Option<&'static str> = None;
    let mut max_turns: Option<u32> = None;
    let mut quiet = false;
    let mut agent: Option<&'static CStr> = None;
    let mut prompt_words: Vec<&'static str> = Vec::new();
    let mut after_dashdash = false;
    let mut idx = 1usize;

    while idx < count {
        let arg = arg_at(idx);
        let bytes = arg.to_bytes();

        if agent.is_some() {
            let word = arg.to_str().map_err(|_| "prompt must be UTF-8")?;
            prompt_words.push(word);
            idx += 1;
            continue;
        }

        if !after_dashdash {
            match bytes {
                b"--version" | b"-V" => return Ok(Invocation::Version),
                b"--help" | b"-h" => return Ok(Invocation::Help),
                b"-q" | b"--quiet" => {
                    quiet = true;
                    idx += 1;
                    continue;
                }
                b"--stderr" => {
                    idx += 1;
                    if idx >= count {
                        return Err("missing value after --stderr");
                    }
                    let val = arg_at(idx).to_str().map_err(|_| "--stderr must be UTF-8")?;
                    quiet = match val {
                        "auto" => false,
                        "explicit" => true,
                        _ => return Err("expected `auto` or `explicit` for --stderr"),
                    };
                    idx += 1;
                    continue;
                }
                b"--" => {
                    after_dashdash = true;
                    idx += 1;
                    continue;
                }
                b"-c" | b"--context" => {
                    idx += 1;
                    if idx >= count {
                        return Err("missing WAL path after -c/--context");
                    }
                    let val = arg_at(idx);
                    context = (!val.to_bytes().is_empty()).then_some(val);
                    idx += 1;
                    continue;
                }
                b"--model" => {
                    idx += 1;
                    if idx >= count {
                        return Err("missing model name after --model");
                    }
                    let val = arg_at(idx).to_str().map_err(|_| "--model must be UTF-8")?;
                    model = (!val.is_empty()).then_some(val);
                    idx += 1;
                    continue;
                }
                b"--max-turns" => {
                    idx += 1;
                    if idx >= count {
                        return Err("missing value after --max-turns");
                    }
                    let val = arg_at(idx)
                        .to_str()
                        .map_err(|_| "--max-turns must be UTF-8")?;
                    max_turns = Some(parse_positive_u32(val)?);
                    idx += 1;
                    continue;
                }
                _ if bytes.starts_with(b"--context=") => {
                    let val =
                        cstr_suffix(arg, b"--context=".len()).ok_or("invalid --context value")?;
                    context = (!val.to_bytes().is_empty()).then_some(val);
                    idx += 1;
                    continue;
                }
                _ if bytes.starts_with(b"--model=") => {
                    let val = arg
                        .to_str()
                        .map_err(|_| "--model must be UTF-8")?
                        .strip_prefix("--model=")
                        .unwrap_or("");
                    model = (!val.is_empty()).then_some(val);
                    idx += 1;
                    continue;
                }
                _ if bytes.starts_with(b"--max-turns=") => {
                    let val = arg
                        .to_str()
                        .map_err(|_| "--max-turns must be UTF-8")?
                        .strip_prefix("--max-turns=")
                        .unwrap_or("");
                    max_turns = Some(parse_positive_u32(val)?);
                    idx += 1;
                    continue;
                }
                _ if bytes.starts_with(b"--stderr=") => {
                    let val = arg
                        .to_str()
                        .map_err(|_| "--stderr must be UTF-8")?
                        .strip_prefix("--stderr=")
                        .unwrap_or("");
                    quiet = match val {
                        "auto" => false,
                        "explicit" => true,
                        _ => return Err("expected `auto` or `explicit` for --stderr"),
                    };
                    idx += 1;
                    continue;
                }
                _ if bytes.starts_with(b"-") && bytes.len() > 1 => {
                    return Err("unknown option (see --help)");
                }
                _ => {}
            }
        }

        agent = Some(arg);
        idx += 1;
    }

    let Some(agent) = agent else {
        return Err("missing AGENT path (see --help)");
    };
    let prompt = if prompt_words.is_empty() {
        None
    } else {
        Some(prompt_words.join(" "))
    };
    Ok(Invocation::Run {
        agent,
        context,
        model,
        max_turns,
        quiet,
        prompt,
    })
}

unsafe extern "C" {
    fn syscall3(number: i32, a: usize, b: usize, c: usize) -> i32;
    fn syscall5(number: i32, a: usize, b: usize, c: usize, d: usize, e: usize) -> i32;
}

fn syscall(number: i32, a: usize, b: usize, c: usize) -> i32 {
    // SAFETY: the shim follows the i386 C ABI. Pointer arguments are checked by each caller.
    unsafe { syscall3(number, a, b, c) }
}

const HEAP_SIZE: usize = 1024 * 1024;

struct Arena {
    bytes: UnsafeCell<[u8; HEAP_SIZE]>,
    free: UnsafeCell<Heap>,
    initialized: Cell<bool>,
}

// SAFETY: this runtime runs one thread and does not allocate from signal handlers.
unsafe impl Sync for Arena {}

// SAFETY: the heap manages this arena exclusively. Calls cannot interleave on this runtime.
unsafe impl GlobalAlloc for Arena {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller runs on the sole thread and the heap is never accessed elsewhere.
        let heap = unsafe { &mut *self.free.get() };
        if !self.initialized.replace(true) {
            // SAFETY: the static backing memory is initialized as a heap once and never moved.
            unsafe { heap.init(self.bytes.get().cast::<u8>(), HEAP_SIZE) };
        }
        heap.allocate_first_fit(layout)
            .map_or(core::ptr::null_mut(), NonNull::as_ptr)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: GlobalAlloc's caller supplies a live allocation from this arena and its layout.
        unsafe { (&mut *self.free.get()).deallocate(NonNull::new_unchecked(ptr), layout) };
    }
}

#[global_allocator]
static HEAP: Arena = Arena {
    bytes: UnsafeCell::new([0; HEAP_SIZE]),
    free: UnsafeCell::new(Heap::empty()),
    initialized: Cell::new(false),
};

pub struct File(i32);

impl File {
    fn pipe() -> Result<(Self, Self), i32> {
        let mut ends = [-1i32; 2];
        let result = syscall(42, ends.as_mut_ptr().addr(), 0, 0);
        if result < 0 {
            Err(result)
        } else {
            Ok((Self(ends[0]), Self(ends[1])))
        }
    }

    pub fn open(path: &CStr, flags: usize) -> Result<Self, i32> {
        let fd = syscall(5, path.as_ptr().addr(), flags, 0o600);
        if fd < 0 { Err(fd) } else { Ok(Self(fd)) }
    }

    pub fn read(&self, output: &mut [u8]) -> Result<usize, i32> {
        loop {
            let n = syscall(3, self.0 as usize, output.as_mut_ptr().addr(), output.len());
            if n != -4 {
                return if n < 0 { Err(n) } else { Ok(n as usize) };
            }
        }
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), i32> {
        write(self.0, bytes)
    }

    pub fn raw_serial(&self) -> Result<(), i32> {
        let mut attributes = [0u32; 24];
        let get = syscall(54, self.0 as usize, 0x5401, attributes.as_mut_ptr().addr());
        if get < 0 {
            return Err(get);
        }
        attributes[..4].fill(0);
        attributes[2] = 0o15 | 0o60 | 0o200 | 0o4000; // 9600, CS8, CREAD, CLOCAL.
        let cc = attributes[5].to_le_bytes();
        attributes[5] = u32::from_le_bytes([cc[0], cc[1], 0, 1]); // VTIME=0, VMIN=1.
        let set = syscall(54, self.0 as usize, 0x5402, attributes.as_ptr().addr());
        if set < 0 { Err(set) } else { Ok(()) }
    }
}

impl Drop for File {
    fn drop(&mut self) {
        syscall(6, self.0 as usize, 0, 0);
    }
}

pub fn read_fd(fd: i32, output: &mut [u8]) -> Result<usize, i32> {
    loop {
        let n = syscall(3, fd as usize, output.as_mut_ptr().addr(), output.len());
        if n != -4 {
            return if n < 0 { Err(n) } else { Ok(n as usize) };
        }
    }
}

pub fn write(fd: i32, mut bytes: &[u8]) -> Result<(), i32> {
    while !bytes.is_empty() {
        match syscall(4, fd as usize, bytes.as_ptr().addr(), bytes.len()) {
            -4 => continue,
            n if n <= 0 => return Err(n),
            n => bytes = &bytes[n as usize..],
        }
    }
    Ok(())
}

pub struct Lines {
    fd: i32,
    bytes: [u8; 256],
    start: usize,
    end: usize,
}

impl Lines {
    pub fn new(file: &File) -> Self {
        Self::from_fd(file.0)
    }

    pub fn from_fd(fd: i32) -> Self {
        Self {
            fd,
            bytes: [0; 256],
            start: 0,
            end: 0,
        }
    }

    pub fn read(&mut self, line: &mut Vec<u8>, limit: usize) -> Result<bool, i32> {
        line.clear();
        loop {
            if self.start == self.end {
                self.end = read_fd(self.fd, &mut self.bytes)?;
                self.start = 0;
                if self.end == 0 {
                    return Ok(!line.is_empty());
                }
            }
            let data = &self.bytes[self.start..self.end];
            let newline = data.iter().position(|byte| *byte == b'\n');
            let length = newline.unwrap_or(data.len());
            if line.len() + length > limit {
                return Err(-7);
            }
            line.extend_from_slice(&data[..length]);
            self.start += length;
            if newline.is_some() {
                self.start += 1;
                return Ok(true);
            }
        }
    }
}

pub fn timestamp() -> i32 {
    syscall(13, 0, 0, 0)
}

pub fn pid() -> i32 {
    syscall(20, 0, 0, 0)
}

/// Run the guest shell with EOF on stdin and collect stdout and stderr together.
pub fn shell(path: &CStr, command: &str, serial: &File) -> Result<(i32, Vec<u8>, bool), i32> {
    let command = CString::new(command).map_err(|_| -22)?;
    execute(path, &[c"sh", c"-c", &command], serial)
}

/// Execute a guest program and capture its output using the local process and file ABI.
pub fn execute(
    path: &CStr,
    arguments: &[&CStr],
    serial: &File,
) -> Result<(i32, Vec<u8>, bool), i32> {
    const OUTPUT_LIMIT: usize = 4096;
    let mut argv: Vec<_> = arguments.iter().map(|argument| argument.as_ptr()).collect();
    argv.push(core::ptr::null());
    let env = [
        c"PATH=/bin:/usr/bin".as_ptr(),
        c"HOME=/usr/root".as_ptr(),
        core::ptr::null(),
    ];
    let (reader, writer) = File::pipe()?;
    let (empty_input, input_writer) = File::pipe()?;
    drop(input_writer);
    let child = syscall(2, 0, 0, 0);
    if child < 0 {
        return Err(child);
    }
    if child == 0 {
        drop(reader);
        syscall(6, serial.0 as usize, 0, 0);
        // Keep fd 0 open: the old dup2 closes its destination even if both fds are equal.
        if syscall(63, empty_input.0 as usize, 0, 0) < 0
            || syscall(63, writer.0 as usize, 1, 0) < 0
            || syscall(63, writer.0 as usize, 2, 0) < 0
        {
            syscall(1, 126, 0, 0);
            wait_forever();
        }
        drop(empty_input);
        drop(writer);
        syscall(
            11,
            path.as_ptr().addr(),
            argv.as_ptr().addr(),
            env.as_ptr().addr(),
        );
        let _ = write(2, b"could not execute the guest program\n");
        syscall(1, 127, 0, 0);
        wait_forever();
    }
    drop(empty_input);
    drop(writer);

    let mut bytes = Vec::new();
    let mut buffer = [0; 512];
    let mut truncated = false;
    let read_result = loop {
        match reader.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                let kept = n.min(OUTPUT_LIMIT - bytes.len());
                bytes.extend_from_slice(&buffer[..kept]);
                truncated |= kept < n;
            }
            Err(code) => break Err(code),
        }
    };
    drop(reader);
    let mut status = 0i32;
    loop {
        let waited = syscall(7, child as usize, (&mut status as *mut i32).addr(), 0);
        if waited != -4 {
            if waited < 0 {
                return Err(waited);
            }
            break;
        }
    }
    read_result?;
    let signal = status & 0x7f;
    let exit = if signal == 0 {
        (status >> 8) & 0xff
    } else {
        128 + signal
    };
    Ok((exit, bytes, truncated))
}

pub fn sync() {
    syscall(36, 0, 0, 0);
}

pub fn remount_root_writable() -> Result<(), i32> {
    const REMOUNT: usize = 0xc0ed0020;
    // SAFETY: The i386 shim uses the Linux mount ABI. The root path is a static C string,
    // and the Linux 2.0 remount operation permits null source, filesystem type, and data.
    let result = unsafe { syscall5(21, 0, c"/".as_ptr().addr(), 0, REMOUNT, 0) };
    if result < 0 { Err(result) } else { Ok(()) }
}

pub fn wait_forever() -> ! {
    loop {
        syscall(29, 0, 0, 0);
    }
}
