pub(crate) mod vnode;

use hbb_common::{anyhow::ensure, libc, ResultType};
use std::{
    ffi::{c_void, CString},
    fs::File,
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path},
    ptr::NonNull,
};
use vnode::{Kind, Vnodes};

extern "C" {
    fn tcdesk_console_watch_open(
        lost: unsafe extern "C" fn(*mut c_void),
        release: unsafe extern "C" fn(*mut c_void, bool),
        context: *mut c_void,
    ) -> *mut c_void;
    fn tcdesk_console_watch_request_uid(
        watch: *mut c_void,
        reply: unsafe extern "C" fn(*mut c_void, u32),
        context: *mut c_void,
    );
    fn tcdesk_console_watch_close(watch: *mut c_void);
    fn tcdesk_running_executable_matches(device: u64, inode: u64) -> bool;
    #[cfg(test)]
    fn tcdesk_console_transition(has_keys: bool, has_console_key: bool) -> bool;
}

#[cfg(test)]
pub(crate) fn console_transition_for_test(has_keys: bool, has_console_key: bool) -> bool {
    unsafe { tcdesk_console_transition(has_keys, has_console_key) }
}

struct Callback(Box<dyn Fn() + Send + Sync>);
struct UidReply(Box<dyn FnOnce(Option<u32>) + Send>);

pub(crate) struct ConsoleWatch(NonNull<c_void>);

// SystemConfiguration serializes the callback and seat reads on its private queue.
unsafe impl Send for ConsoleWatch {}

unsafe extern "C" fn console_lost(context: *mut c_void) {
    let callback = unsafe { &*context.cast::<Callback>() };
    (callback.0)();
}

unsafe extern "C" fn release_console(context: *mut c_void, failed: bool) {
    if failed {
        hbb_common::log::trace!("Could not unschedule the Desktop console observer");
    }
    drop(unsafe { Box::from_raw(context.cast::<Callback>()) });
}

unsafe extern "C" fn reply_uid(context: *mut c_void, uid: u32) {
    let reply = unsafe { Box::from_raw(context.cast::<UidReply>()) };
    (reply.0)((uid != 0).then_some(uid));
}

impl ConsoleWatch {
    pub(crate) fn start(callback: impl Fn() + Send + Sync + 'static) -> io::Result<Self> {
        let context = Box::into_raw(Box::new(Callback(Box::new(callback)))).cast();
        let watch = NonNull::new(unsafe {
            tcdesk_console_watch_open(console_lost, release_console, context)
        })
        .ok_or_else(|| io::Error::other("Could not watch the primary console"))?;
        Ok(Self(watch))
    }

    pub(crate) fn request_uid(&self, reply: impl FnOnce(Option<u32>) + Send + 'static) {
        let context = Box::into_raw(Box::new(UidReply(Box::new(reply)))).cast();
        unsafe { tcdesk_console_watch_request_uid(self.0.as_ptr(), reply_uid, context) };
    }
}

impl Drop for ConsoleWatch {
    fn drop(&mut self) {
        unsafe { tcdesk_console_watch_close(self.0.as_ptr()) };
    }
}

pub(crate) fn installed_watch() -> ResultType<Vnodes> {
    use crate::managed_policy::desktop_source::installed;

    ensure!(installed(), "Desktop authority requires an installed app");
    let executable = std::env::current_exe()?;
    ensure!(
        executable == Path::new("/Applications/TcDesk.app/Contents/MacOS/TcDesk"),
        "Unexpected installed Desktop executable"
    );
    let mut watch = Vnodes::new()?;
    let root = vnode::open_at(None, c"/", libc::O_RDONLY | libc::O_DIRECTORY)?;
    watch.pin(c"/", root, Kind::Directory)?;
    let mut parts = executable.components().peekable();
    ensure!(
        parts.next() == Some(Component::RootDir),
        "Invalid installed path"
    );
    while let Some(part) = parts.next() {
        let Component::Normal(part) = part else {
            hbb_common::bail!("Invalid installed path");
        };
        let name = CString::new(part.as_bytes())?;
        let last = parts.peek().is_none();
        let flags = if last {
            libc::O_RDONLY
        } else {
            libc::O_RDONLY | libc::O_DIRECTORY
        };
        let file = vnode::open_at(Some(watch.last()?), &name, flags)?;
        watch.pin(
            &name,
            file,
            if last {
                Kind::InstalledExecutable
            } else {
                Kind::Directory
            },
        )?;
        if part != "Applications" {
            let metadata = watch.last()?.metadata()?;
            ensure!(
                metadata.mode() & 0o022 == 0,
                "Installed Desktop path is writable by others"
            );
        }
    }
    let file = watch.last()?.metadata()?;
    ensure!(
        file.is_file()
            && file.nlink() == 1
            && unsafe { tcdesk_running_executable_matches(file.dev(), file.ino()) },
        "Installed Desktop executable changed"
    );
    ensure!(watch.confirm_names()?, "Installed Desktop path changed");
    Ok(watch)
}
