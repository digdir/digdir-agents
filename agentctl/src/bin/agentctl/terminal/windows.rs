//! This terminal's input on Windows: the console's virtual terminal input, passed on as it is, so mouse reports, keys
//! with modifiers and pastes reach the program as a Unix terminal sends them.

use std::{
    os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    sync::Arc,
    thread::JoinHandle,
};

use agent::Error;
use bytes::Bytes;
use tokio::sync::mpsc;
use windows_sys::Win32::System::Console::{
    ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_MOUSE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
    ENABLE_WINDOW_INPUT, INPUT_RECORD, KEY_EVENT, LEFT_CTRL_PRESSED, RIGHT_CTRL_PRESSED, WINDOW_BUFFER_SIZE_EVENT,
};

use super::{
    Local,
    vt_input::{Decoded, Record, VtInput},
};

/// This console's output interpreting the escape sequences a program draws with, until dropped.
///
/// crossterm's raw mode changes only the console's input, and a console that does not interpret them shows them as
/// text instead.
pub(super) struct OutputMode {
    /// Whether the output is a console, which has a mode at all.
    console: bool,
    /// The mode to put back, when this changed it.
    restore: Option<u32>,
}

impl OutputMode {
    #[expect(unsafe_code, reason = "the console's mode is only reachable through the Windows API")]
    pub(super) fn enable() -> Self {
        use windows_sys::Win32::System::Console::{
            ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle,
            STD_OUTPUT_HANDLE, SetConsoleMode,
        };

        // The console interprets escape sequences only while it processes output at all.
        const INTERPRETING: u32 = ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;

        // SAFETY: Both take this process's own output handle, and `mode` outlives the call that writes it.
        unsafe {
            let output = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut mode = 0;
            // Output that is not a console has no mode to change.
            let console = GetConsoleMode(output, &raw mut mode) != 0;
            let restore =
                (console && mode & INTERPRETING != INTERPRETING && SetConsoleMode(output, mode | INTERPRETING) != 0)
                    .then_some(mode);
            Self { console, restore }
        }
    }

    /// Whether the output is a console, as Rust's standard output decides when it refuses what is not UTF-8. A file, a
    /// pipe, and the pipe an MSYS or Cygwin terminal reads from all take any bytes.
    pub(super) const fn is_console(&self) -> bool {
        self.console
    }
}

impl Drop for OutputMode {
    #[expect(unsafe_code, reason = "the console's mode is only reachable through the Windows API")]
    fn drop(&mut self) {
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_OUTPUT_HANDLE, SetConsoleMode};

        if let Some(mode) = self.restore {
            // SAFETY: It takes this process's own output handle.
            unsafe {
                SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), mode);
            }
        }
    }
}

/// The most records one read takes.
const READ_RECORDS: usize = 128;

/// How many pieces of input wait for the relay before the console's input waits for it instead.
const QUEUED: usize = 16;

/// The Alt key, whose release carries the character typed as Alt and its code on the keypad.
const VK_MENU: u16 = 0x12;

/// The key the console names when it sends NUL, as `Ctrl+@`, since a character of 0 means it sends nothing.
const NUL_KEY: u16 = 0x40;

/// This console's input and size changes, with the console sending what a terminal would until dropped.
pub(super) struct Input {
    /// What the reader thread passes on, in order.
    received: mpsc::Receiver<std::io::Result<Local>>,
    /// Reads the console. A read waits for input, so it runs apart from the runtime and stops when `stop` is set.
    reader: Option<JoinHandle<()>>,
    stop: Arc<OwnedHandle>,
    console: Arc<OwnedHandle>,
    /// The console's input mode before, to put back.
    restore: u32,
}

impl Input {
    /// Opens the console this process reads from, and has it send what a terminal would.
    pub(super) fn open() -> Result<Self, Error> {
        if !stdin_is_console() {
            return Err(Error::Invalid("this requires an interactive local terminal".into()));
        }
        Self::open_console()
    }

    /// Opens this process's console, whatever standard input is.
    #[expect(unsafe_code, reason = "the console is only reachable through the Windows API")]
    fn open_console() -> Result<Self, Error> {
        use windows_sys::Win32::{
            Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
            Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
            System::{
                Console::{GetConsoleMode, SetConsoleMode},
                Threading::CreateEventW,
            },
        };

        // Input the console sends as a terminal would, window size changes, and mouse reports once the program asks
        // for them. Quick Edit stays as the person set it: the console still sends the mouse to a program that asks
        // for it, and otherwise selects and pastes with it. Raw mode turns off line editing too, but this does it as
        // well so that the order the two are turned on in does not matter.
        const ON: u32 = ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_WINDOW_INPUT | ENABLE_MOUSE_INPUT;
        const OFF: u32 = ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT;

        let name: Vec<u16> = "CONIN$\0".encode_utf16().collect();
        // SAFETY: `name` is a NUL-terminated string that outlives the call, and the handle it returns is owned here
        // and closed once.
        let console = unsafe {
            let handle = CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error().into());
            }
            Arc::new(OwnedHandle::from_raw_handle(handle))
        };
        // SAFETY: A manual-reset event that starts unset, with no name, owned here and closed once.
        let stop = unsafe {
            let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            if event.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            Arc::new(OwnedHandle::from_raw_handle(event))
        };
        let mut restore = 0;
        // SAFETY: The handle is this console's input, open for the call, and `restore` outlives the call that writes
        // it.
        unsafe {
            if GetConsoleMode(console.as_raw_handle(), &raw mut restore) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if SetConsoleMode(console.as_raw_handle(), (restore | ON) & !OFF) == 0 {
                return Err(Error::Invalid(format!(
                    "this console cannot send input as a terminal does, which needs Windows 10 or later: {}",
                    std::io::Error::last_os_error()
                )));
            }
        }
        let (sender, received) = mpsc::channel(QUEUED);
        // From here, dropping `input` puts the mode back.
        let mut input = Self {
            received,
            reader: None,
            stop,
            console,
            restore,
        };
        let (console, stop) = (Arc::clone(&input.console), Arc::clone(&input.stop));
        #[expect(
            clippy::disallowed_methods,
            reason = "the reader lives as long as the relay, stops once `stop` is set, and dropping `Input` waits for it"
        )]
        let reader = std::thread::Builder::new()
            .name("console input".into())
            .spawn(move || read(&console, &stop, &sender))?;
        input.reader = Some(reader);
        Ok(input)
    }

    /// What the console does next, or `None` when its input ends. Dropping the call before it completes loses
    /// nothing.
    pub(super) async fn next(&mut self) -> Result<Option<Local>, Error> {
        match self.received.recv().await {
            Some(Ok(local)) => Ok(Some(local)),
            Some(Err(error)) => Err(error.into()),
            None => Ok(None),
        }
    }
}

impl Drop for Input {
    #[expect(unsafe_code, reason = "the console is only reachable through the Windows API")]
    fn drop(&mut self) {
        use windows_sys::Win32::System::{Console::SetConsoleMode, Threading::SetEvent};

        // A reader waiting for room in the queue stops when it closes, and one waiting for the console when `stop`
        // is set.
        self.received.close();
        // SAFETY: Both handles are open until `self` is dropped.
        unsafe {
            SetEvent(self.stop.as_raw_handle());
        }
        if let Some(reader) = self.reader.take() {
            stop(reader);
        }
        // SAFETY: As above.
        unsafe {
            SetConsoleMode(self.console.as_raw_handle(), self.restore);
        }
    }
}

/// Whether this process reads from a console, rather than a file, a pipe, or the pipe an MSYS or Cygwin terminal
/// writes to, which have no input mode.
#[expect(unsafe_code, reason = "the console's mode is only reachable through the Windows API")]
fn stdin_is_console() -> bool {
    use windows_sys::Win32::System::Console::{GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE};

    let mut mode = 0;
    // SAFETY: It takes this process's own input handle, and `mode` outlives the call that writes it.
    unsafe { GetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), &raw mut mode) != 0 }
}

/// Waits for `reader` to end once it has been told to stop.
///
/// A read of the console can still wait for input, when another program sharing the console took what the reader
/// counted before it read it. Nothing but new input or a cancel ends that read.
#[expect(
    unsafe_code,
    reason = "cancelling a thread's read is only reachable through the Windows API"
)]
fn stop(reader: JoinHandle<()>) {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::System::IO::CancelSynchronousIo;

    while !reader.is_finished() {
        // SAFETY: The thread's handle is open until it is joined. Cancelling a thread with no read pending does
        // nothing.
        unsafe {
            CancelSynchronousIo(reader.as_raw_handle());
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    reader.join().ok();
}

/// Reads `console` and sends what it does to `sender` until `stop` is set, the receiver closes, or reading fails.
fn read(console: &OwnedHandle, stop: &OwnedHandle, sender: &mpsc::Sender<std::io::Result<Local>>) {
    let mut vt_input = VtInput::default();
    // The size can change after the relayed terminal took it and before the console reports changes, so the reader
    // sends it first.
    let mut size = super::size();
    if sender.blocking_send(Ok(Local::Resize(size))).is_err() {
        return;
    }
    let mut records = vec![INPUT_RECORD::default(); READ_RECORDS];
    loop {
        let read = match wait_and_read(console, stop, &mut records) {
            Ok(Some(read)) => read,
            Ok(None) => return,
            Err(error) => {
                sender.blocking_send(Err(error)).ok();
                return;
            }
        };
        for decoded in vt_input.decode(records[..read].iter().flat_map(record)) {
            let local = match decoded {
                Decoded::Bytes(bytes) => Local::Input(Bytes::from(bytes)),
                // The console says its buffer changed, which in a console with scrollback is not always its window.
                Decoded::Resized => {
                    let resized = super::size();
                    if resized == size {
                        continue;
                    }
                    size = resized;
                    Local::Resize(resized)
                }
            };
            if sender.blocking_send(Ok(local)).is_err() {
                return;
            }
        }
    }
}

/// Waits for `console` to have input and reads what it has into `records`, and returns how many it read, or `None`
/// once `stop` is set.
#[expect(unsafe_code, reason = "the console is only reachable through the Windows API")]
fn wait_and_read(
    console: &OwnedHandle,
    stop: &OwnedHandle,
    records: &mut [INPUT_RECORD],
) -> std::io::Result<Option<usize>> {
    use windows_sys::Win32::{
        Foundation::{ERROR_OPERATION_ABORTED, WAIT_OBJECT_0},
        System::{
            Console::{GetNumberOfConsoleInputEvents, ReadConsoleInputW},
            Threading::{INFINITE, WaitForMultipleObjects},
        },
    };

    let handles = [console.as_raw_handle(), stop.as_raw_handle()];
    loop {
        // SAFETY: Both handles are open while their owners are borrowed, and `handles` outlives the call.
        let woken = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if woken == WAIT_OBJECT_0 + 1 {
            return Ok(None);
        }
        if woken != WAIT_OBJECT_0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut waiting = 0;
        // SAFETY: As above, and `waiting` outlives the call that writes it.
        if unsafe { GetNumberOfConsoleInputEvents(console.as_raw_handle(), &raw mut waiting) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Reading only what is there keeps the read from waiting, where `stop` could not end it.
        let wanted = u32::try_from(records.len()).unwrap_or(u32::MAX).min(waiting);
        if wanted == 0 {
            continue;
        }
        let mut read = 0;
        // SAFETY: `records` holds at least `wanted` records, and `read` outlives the call that writes it.
        if unsafe { ReadConsoleInputW(console.as_raw_handle(), records.as_mut_ptr(), wanted, &raw mut read) } == 0 {
            let error = std::io::Error::last_os_error();
            // `stop` cancelled a read that was waiting for input.
            if error.raw_os_error() == i32::try_from(ERROR_OPERATION_ABORTED).ok() {
                return Ok(None);
            }
            return Err(error);
        }
        return Ok(Some(usize::try_from(read).unwrap_or(records.len())));
    }
}

/// What `record` means to the relay. A key the console sends nothing for, such as Shift on its own, and the release
/// of a key mean nothing, as do focus and menu changes. The mouse arrives as characters, once the program asks for it.
#[expect(
    unsafe_code,
    reason = "an input record's event is a union that its type says how to read"
)]
fn record(record: &INPUT_RECORD) -> impl Iterator<Item = Record> {
    let (meaning, times) = match u32::from(record.EventType) {
        KEY_EVENT => {
            // SAFETY: A key event's record holds a key event, whose character the console fills in as UTF-16.
            let (key, unit) = unsafe { (record.Event.KeyEvent, record.Event.KeyEvent.uChar.UnicodeChar) };
            let control = key.dwControlKeyState & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) != 0;
            let nul = unit == 0 && key.bKeyDown != 0 && key.wVirtualKeyCode == NUL_KEY && control;
            let sends = key.bKeyDown != 0 || key.wVirtualKeyCode == VK_MENU;
            let times = if nul || (sends && unit != 0) {
                usize::from(key.wRepeatCount.max(1))
            } else {
                0
            };
            (Record::Unit(unit), times)
        }
        WINDOW_BUFFER_SIZE_EVENT => (Record::Resized, 1),
        _ => (Record::Resized, 0),
    };
    std::iter::repeat_n(meaning, times)
}

#[cfg(test)]
mod tests {
    use std::{os::windows::io::AsRawHandle as _, time::Duration};

    use windows_sys::Win32::System::Console::{
        ENABLE_QUICK_EDIT_MODE, ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, INPUT_RECORD, INPUT_RECORD_0, KEY_EVENT,
        KEY_EVENT_RECORD, KEY_EVENT_RECORD_0, LEFT_CTRL_PRESSED, WINDOW_BUFFER_SIZE_EVENT, WINDOW_BUFFER_SIZE_RECORD,
        WriteConsoleInputW,
    };

    use super::{super::Local, Input, Record, record};

    fn key(down: bool, virtual_key: u16, unit: u16) -> INPUT_RECORD {
        INPUT_RECORD {
            EventType: u16::try_from(KEY_EVENT).unwrap_or_default(),
            Event: INPUT_RECORD_0 {
                KeyEvent: KEY_EVENT_RECORD {
                    bKeyDown: i32::from(down),
                    wRepeatCount: 1,
                    wVirtualKeyCode: virtual_key,
                    wVirtualScanCode: 0,
                    uChar: KEY_EVENT_RECORD_0 { UnicodeChar: unit },
                    dwControlKeyState: 0,
                },
            },
        }
    }

    fn resized() -> INPUT_RECORD {
        INPUT_RECORD {
            EventType: u16::try_from(WINDOW_BUFFER_SIZE_EVENT).unwrap_or_default(),
            Event: INPUT_RECORD_0 {
                WindowBufferSizeEvent: WINDOW_BUFFER_SIZE_RECORD::default(),
            },
        }
    }

    #[test]
    fn a_key_press_sends_its_character_and_its_release_nothing() {
        let a = u16::from(b'a');
        assert_eq!(record(&key(true, 0x41, a)).collect::<Vec<_>>(), vec![Record::Unit(a)]);
        assert_eq!(record(&key(false, 0x41, a)).count(), 0);
        // Shift on its own.
        assert_eq!(record(&key(true, 0x10, 0)).count(), 0);
        // A character typed as Alt and its code on the keypad, which arrives as Alt is released.
        assert_eq!(
            record(&key(false, super::VK_MENU, 0xE6)).collect::<Vec<_>>(),
            vec![Record::Unit(0xE6)]
        );
        // Ctrl+Space, or Ctrl+@, which the console sends as NUL.
        let mut nul = key(true, super::NUL_KEY, 0);
        nul.Event.KeyEvent.dwControlKeyState = LEFT_CTRL_PRESSED;
        assert_eq!(record(&nul).collect::<Vec<_>>(), vec![Record::Unit(0)]);
        let mut repeated = key(true, 0x41, a);
        repeated.Event.KeyEvent.wRepeatCount = 3;
        assert_eq!(record(&repeated).count(), 3);
        assert_eq!(record(&resized()).collect::<Vec<_>>(), vec![Record::Resized]);
    }

    /// Held by each test that reads the console, since every handle to it reads the one input queue.
    static CONSOLE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Has this process attached to a console, making one when it has none, as when a CI runner starts it.
    #[expect(unsafe_code, reason = "the console is only reachable through the Windows API")]
    fn console() {
        use windows_sys::Win32::System::Console::{AllocConsole, GetConsoleWindow};

        // SAFETY: Neither takes anything, and making a console fails harmlessly when there is one already.
        unsafe {
            if GetConsoleWindow().is_null() {
                AllocConsole();
            }
        }
    }

    #[expect(unsafe_code, reason = "the console is only reachable through the Windows API")]
    fn mode(input: &Input) -> u32 {
        let mut mode = 0;
        // SAFETY: The handle is open while `input` is, and `mode` outlives the call that writes it.
        unsafe {
            GetConsoleMode(input.console.as_raw_handle(), &raw mut mode);
        }
        mode
    }

    #[expect(unsafe_code, reason = "the console is only reachable through the Windows API")]
    fn write(input: &Input, records: &[INPUT_RECORD]) -> std::io::Result<()> {
        let mut written = 0;
        let length = u32::try_from(records.len()).unwrap_or_default();
        // SAFETY: The handle is open while `input` is, and both buffers outlive the call.
        if unsafe {
            WriteConsoleInputW(
                input.console.as_raw_handle(),
                records.as_ptr(),
                length,
                &raw mut written,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_console_sends_its_input_as_a_terminal_does_until_dropped() -> Result<(), Box<dyn std::error::Error>> {
        let _console = CONSOLE.lock().await;
        console();
        let input = Input::open_console()?;
        let before = input.restore;
        let during = mode(&input);
        assert_ne!(during & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
        assert_eq!(during & ENABLE_QUICK_EDIT_MODE, before & ENABLE_QUICK_EDIT_MODE);

        let mut input = input;
        // The size first, as it may have changed since the relayed terminal took it.
        match tokio::time::timeout(Duration::from_secs(5), input.next()).await?? {
            Some(Local::Resize(size)) => assert_eq!(size, super::super::size()),
            _ => return Err("the console's size did not come first".into()),
        }
        // The up arrow, as the console sends it, with a size change that changes nothing and a key's release around
        // it.
        let mut records: Vec<_> = "\x1b[A".encode_utf16().map(|unit| key(true, 0, unit)).collect();
        records.push(resized());
        records.push(key(false, 0x41, u16::from(b'a')));
        records.push(key(true, 0x41, u16::from(b'b')));
        write(&input, &records)?;
        let mut received = Vec::new();
        while received.len() < 4 {
            match tokio::time::timeout(Duration::from_secs(5), input.next()).await?? {
                Some(Local::Input(bytes)) => received.extend_from_slice(&bytes),
                Some(Local::Resize(size)) => return Err(format!("resized to {size:?} without changing size").into()),
                None => return Err("the console's input ended".into()),
            }
        }
        assert_eq!(received, b"\x1b[Ab");

        let console = std::sync::Arc::clone(&input.console);
        drop(input);
        let mut after = 0;
        #[expect(unsafe_code, reason = "the console is only reachable through the Windows API")]
        // SAFETY: The handle is open while `console` is, and `after` outlives the call that writes it.
        unsafe {
            GetConsoleMode(console.as_raw_handle(), &raw mut after);
        }
        assert_eq!(after, before, "the console's mode is put back");
        Ok(())
    }

    #[test]
    #[expect(unsafe_code, reason = "the console is only reachable through the Windows API")]
    fn stopping_ends_a_read_that_waits_for_input() -> Result<(), Box<dyn std::error::Error>> {
        use windows_sys::Win32::System::Console::{FlushConsoleInputBuffer, ReadConsoleInputW};

        let _console = CONSOLE.blocking_lock();
        console();
        let input = Input::open_console()?;
        let console = std::sync::Arc::clone(&input.console);
        drop(input);
        // SAFETY: The handle is open while `console` is.
        unsafe {
            FlushConsoleInputBuffer(console.as_raw_handle());
        }
        let reading = std::sync::Arc::clone(&console);
        #[expect(clippy::disallowed_methods, reason = "the test stands in for the reader thread")]
        let reader = std::thread::spawn(move || {
            let mut record = INPUT_RECORD::default();
            let mut read = 0;
            // SAFETY: The handle is open while `reading` is, and both buffers outlive the call.
            unsafe { ReadConsoleInputW(reading.as_raw_handle(), &raw mut record, 1, &raw mut read) };
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!reader.is_finished(), "the read waits for input");
        let (stopped, done) = std::sync::mpsc::channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "a stop that never ends fails the test rather than hangs it"
        )]
        std::thread::spawn(move || {
            super::stop(reader);
            stopped.send(()).ok();
        });
        done.recv_timeout(Duration::from_secs(5))?;
        Ok(())
    }
}
