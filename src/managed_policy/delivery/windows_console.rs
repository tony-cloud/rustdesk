use hbb_common::{anyhow::bail, ResultType};
use std::{
    fs::File,
    io::Write,
    os::windows::io::{AsRawHandle, FromRawHandle},
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE},
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::Console::{
            FlushConsoleInputBuffer, GetConsoleMode, ReadConsoleW, SetConsoleMode, CONSOLE_MODE,
            ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        },
    },
};

pub(super) fn prompt_password(prompt: &str) -> ResultType<String> {
    let input = open_console(w!("CONIN$"))?;
    let mut output = open_console(w!("CONOUT$"))?;
    let handle = HANDLE(input.as_raw_handle());
    let mut original_mode = CONSOLE_MODE::default();
    unsafe {
        GetConsoleMode(handle, &mut original_mode)?;
        SetConsoleMode(handle, ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT)?;
    }

    let ticket = (|| -> ResultType<String> {
        output.write_all(prompt.as_bytes())?;
        output.flush()?;
        // A 32-byte base64url ticket has 43 characters before the line ending.
        let mut chars = [0u16; 64];
        let mut count = 0;
        unsafe {
            ReadConsoleW(
                handle,
                chars.as_mut_ptr().cast(),
                chars.len() as u32,
                &mut count,
                None,
            )?;
        }
        let Some(line) = chars[..count as usize].strip_suffix(&[u16::from(b'\n')]) else {
            // Discard any unread input before restoring echo.
            unsafe { FlushConsoleInputBuffer(handle)? };
            bail!("incomplete enrollment ticket");
        };
        let line = line.strip_suffix(&[u16::from(b'\r')]).unwrap_or(line);
        Ok(String::from_utf16(line)?)
    })();

    unsafe { SetConsoleMode(handle, original_mode)? };
    ticket
}

fn open_console(name: PCWSTR) -> ResultType<File> {
    // File::open resolves relative paths. CreateFileW needs the bare console device name.
    let handle = unsafe {
        CreateFileW(
            name,
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )?
    };
    Ok(unsafe { File::from_raw_handle(handle.0) })
}
