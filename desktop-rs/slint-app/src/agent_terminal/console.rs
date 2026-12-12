//! A GUI-subsystem binary gets a console only in terminal mode.
use windows_sys::Win32::System::Console::*;

pub(super) struct Modes(Vec<(STD_HANDLE, CONSOLE_MODE)>);

pub(super) fn attach() -> Modes {
    let mut saved = Vec::new();
    // SAFETY: all handles are borrowed console handles. Only modes actually
    // changed here are restored, including when connecting to the Host fails.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            AllocConsole();
        }
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE] {
            let handle = GetStdHandle(id);
            let mut old = 0;
            if GetConsoleMode(handle, &mut old) == 0 {
                continue;
            }
            let mode = if id == STD_INPUT_HANDLE {
                (old & !(ENABLE_LINE_INPUT
                    | ENABLE_ECHO_INPUT
                    | ENABLE_PROCESSED_INPUT
                    | ENABLE_QUICK_EDIT_MODE))
                    | ENABLE_EXTENDED_FLAGS
                    | ENABLE_VIRTUAL_TERMINAL_INPUT
            } else {
                old | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING
            };
            if SetConsoleMode(handle, mode) != 0 {
                saved.push((id, old));
            }
        }
    }
    Modes(saved)
}

impl Drop for Modes {
    fn drop(&mut self) {
        for &(id, mode) in &self.0 {
            // SAFETY: restores the borrowed handle's previous console mode.
            unsafe {
                SetConsoleMode(GetStdHandle(id), mode);
            }
        }
    }
}

pub(super) fn window_size() -> (u16, u16) {
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: the output points to writable storage of the required type.
    if unsafe { GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) } == 0 {
        return (80, 24);
    }
    let rect = info.srWindow;
    (
        (rect.Right - rect.Left + 1) as u16,
        (rect.Bottom - rect.Top + 1) as u16,
    )
}

pub(super) fn watch_size(sender: tokio::sync::mpsc::UnboundedSender<(u16, u16)>) {
    tokio::spawn(async move {
        let mut previous = window_size();
        while !sender.is_closed() {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let next = window_size();
            if next != previous {
                if sender.send(next).is_err() {
                    break;
                }
                previous = next;
            }
        }
    });
}
