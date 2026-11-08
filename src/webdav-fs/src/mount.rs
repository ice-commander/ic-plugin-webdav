// Every call may arrive on a worker thread, so nothing here touches the host.

use crate::dav;
use ic_plugin_api::{
    IcBytes, IcConnectionVTable, IcDirEntry, IcFsHandle, IcFsVTable, IcListing, IC_ERR_INIT_FAILED,
    IC_OK,
};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};

struct Mounted {
    config: dav::Config,
    names: Vec<CString>,
    entries: Vec<IcDirEntry>,
    body: Vec<u8>,
    failure: Option<CString>,
    said: Option<CString>,
}

impl Mounted {
    fn remember(&mut self, reason: String) {
        self.failure = CString::new(reason).ok();
    }
}

fn wanted(path: *const c_char) -> String {
    if path.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(path) }
        .to_string_lossy()
        .to_string()
}

fn held<R>(handle: IcFsHandle, work: impl FnOnce(&mut Mounted) -> R) -> Option<R> {
    if handle.is_null() {
        return None;
    }
    Some(work(unsafe { &mut *(handle as *mut Mounted) }))
}

fn text_of(settings: &serde_json::Value, key: &str) -> Option<String> {
    settings
        .get(key)
        .and_then(|value| value.as_str())
        .map(|text| text.to_string())
        .filter(|text| !text.is_empty())
}

fn limit_of(settings: &serde_json::Value, key: &str) -> Option<std::time::Duration> {
    match text_of(settings, key)
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or(20)
    {
        0 => None,
        secs => Some(std::time::Duration::from_secs(secs)),
    }
}

pub extern "C" fn open(bytes: *const u8, len: u64, _user_data: *mut c_void) -> IcFsHandle {
    if bytes.is_null() || len == 0 {
        return std::ptr::null_mut();
    }
    let encoded = unsafe { std::slice::from_raw_parts(bytes, len as usize) };
    let Ok(settings) = serde_json::from_slice::<serde_json::Value>(encoded) else {
        return std::ptr::null_mut();
    };
    let Some(url) = text_of(&settings, "url").or_else(|| text_of(&settings, "host")) else {
        return std::ptr::null_mut();
    };
    let connect = limit_of(&settings, "ic.connect_timeout_secs");
    let silence = limit_of(&settings, "ic.request_timeout_secs");
    let (Ok(client), Ok(reader)) = (dav::client(connect, None), dav::client(connect, silence))
    else {
        return std::ptr::null_mut();
    };
    let mounted = Box::new(Mounted {
        config: dav::Config {
            url,
            user: text_of(&settings, "user"),
            pass: text_of(&settings, "pass"),
            client,
            reader,
        },
        names: Vec::new(),
        entries: Vec::new(),
        body: Vec::new(),
        failure: None,
        said: None,
    });
    Box::into_raw(mounted) as IcFsHandle
}

pub extern "C" fn close(handle: IcFsHandle) {
    if handle.is_null() {
        return;
    }
    drop(unsafe { Box::from_raw(handle as *mut Mounted) });
}

pub extern "C" fn list(handle: IcFsHandle, path: *const c_char) -> IcListing {
    let path = wanted(path);
    held(handle, |mounted| {
        mounted.names.clear();
        mounted.entries.clear();
        match dav::list(&mounted.config, &path) {
            Ok(found) => {
                for entry in &found {
                    let Ok(name) = CString::new(entry.name.clone()) else {
                        continue;
                    };
                    mounted.names.push(name);
                    mounted.entries.push(IcDirEntry {
                        name: std::ptr::null(),
                        is_dir: if entry.is_dir { 1 } else { 0 },
                        size: entry.size,
                        modified: entry.modified,
                        permissions: 0,
                        has_permissions: 0,
                    });
                }
                for (slot, name) in mounted.entries.iter_mut().zip(mounted.names.iter()) {
                    slot.name = name.as_ptr();
                }
                IcListing {
                    items: mounted.entries.as_ptr(),
                    count: mounted.entries.len() as u32,
                }
            }
            Err(reason) => {
                mounted.remember(reason);
                IcListing::EMPTY
            }
        }
    })
    .unwrap_or(IcListing::EMPTY)
}

struct Streaming {
    transfer: Transfer,
    owner: IcFsHandle,
}

enum Transfer {
    Reading(reqwest::blocking::Response),
    Writing {
        sending: dav::Sending,
        thread: std::thread::JoinHandle<Result<(), String>>,
    },
}

pub extern "C" fn stream_open(
    handle: IcFsHandle,
    path: *const c_char,
    mode: u32,
    _size: u64,
) -> ic_plugin_api::IcFsStream {
    let path = wanted(path);
    let opened = held(handle, |mounted| {
        if mode == ic_plugin_api::IC_OPEN_READ {
            dav::open_read(&mounted.config, &path).map(Transfer::Reading)
        } else {
            dav::open_write(&mounted.config, &path)
                .map(|(sending, thread)| Transfer::Writing { sending, thread })
        }
    });
    match opened {
        Some(Ok(transfer)) => Box::into_raw(Box::new(Streaming {
            transfer,
            owner: handle,
        })) as ic_plugin_api::IcFsStream,
        Some(Err(reason)) => {
            let _ = held(handle, |mounted| mounted.remember(reason));
            std::ptr::null_mut()
        }
        None => std::ptr::null_mut(),
    }
}

pub extern "C" fn stream_read(stream: ic_plugin_api::IcFsStream, into: *mut u8, len: u64) -> i64 {
    if stream.is_null() || into.is_null() {
        return -1;
    }
    let open = unsafe { &mut *(stream as *mut Streaming) };
    let Transfer::Reading(response) = &mut open.transfer else {
        return -1;
    };
    let room = unsafe { std::slice::from_raw_parts_mut(into, len as usize) };
    match std::io::Read::read(response, room) {
        Ok(got) => got as i64,
        Err(e) => {
            let _ = held(open.owner, |mounted| mounted.remember(e.to_string()));
            -1
        }
    }
}

pub extern "C" fn stream_write(
    stream: ic_plugin_api::IcFsStream,
    from: *const u8,
    len: u64,
) -> i64 {
    if stream.is_null() || from.is_null() {
        return -1;
    }
    let open = unsafe { &mut *(stream as *mut Streaming) };
    let Transfer::Writing { sending, .. } = &mut open.transfer else {
        return -1;
    };
    let body = unsafe { std::slice::from_raw_parts(from, len as usize) };
    match sending.put(body) {
        Ok(()) => len as i64,
        Err(reason) => {
            let _ = held(open.owner, |mounted| mounted.remember(reason));
            -1
        }
    }
}

pub extern "C" fn stream_close(stream: ic_plugin_api::IcFsStream) -> c_int {
    if stream.is_null() {
        return IC_ERR_INIT_FAILED;
    }
    let open = unsafe { Box::from_raw(stream as *mut Streaming) };
    let owner = open.owner;
    match open.transfer {
        Transfer::Reading(_) => IC_OK,
        Transfer::Writing {
            mut sending,
            thread,
        } => {
            sending.done();
            match thread.join() {
                Ok(Ok(())) => IC_OK,
                Ok(Err(reason)) => {
                    let _ = held(owner, |mounted| mounted.remember(reason));
                    IC_ERR_INIT_FAILED
                }
                Err(_) => {
                    let _ = held(owner, |mounted| {
                        mounted.remember("the upload stopped unexpectedly".to_string())
                    });
                    IC_ERR_INIT_FAILED
                }
            }
        }
    }
}

pub extern "C" fn stream_abort(stream: ic_plugin_api::IcFsStream) {
    if stream.is_null() {
        return;
    }
    let open = unsafe { Box::from_raw(stream as *mut Streaming) };
    if let Transfer::Writing {
        mut sending,
        thread,
    } = open.transfer
    {
        sending.abort();
        let given_up = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !thread.is_finished() && std::time::Instant::now() < given_up {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if thread.is_finished() {
            let _ = thread.join();
        }
    }
}

pub extern "C" fn read(handle: IcFsHandle, path: *const c_char) -> IcBytes {
    let path = wanted(path);
    held(handle, |mounted| match dav::read(&mounted.config, &path) {
        Ok(body) => {
            mounted.body = body;
            IcBytes {
                data: mounted.body.as_ptr(),
                len: mounted.body.len() as u64,
            }
        }
        Err(reason) => {
            mounted.remember(reason);
            IcBytes::EMPTY
        }
    })
    .unwrap_or(IcBytes::EMPTY)
}

pub extern "C" fn is_read_only(_handle: IcFsHandle) -> c_int {
    0
}

pub extern "C" fn last_error(handle: IcFsHandle) -> *const c_char {
    held(handle, |mounted| {
        mounted.said = mounted.failure.take();
        mounted
            .said
            .as_ref()
            .map(|text| text.as_ptr())
            .unwrap_or(std::ptr::null())
    })
    .unwrap_or(std::ptr::null())
}

fn reported(handle: IcFsHandle, outcome: Result<(), String>) -> c_int {
    match outcome {
        Ok(()) => IC_OK,
        Err(reason) => {
            let _ = held(handle, |mounted| mounted.remember(reason));
            IC_ERR_INIT_FAILED
        }
    }
}

pub extern "C" fn write(
    handle: IcFsHandle,
    path: *const c_char,
    bytes: *const u8,
    len: u64,
) -> c_int {
    let path = wanted(path);
    let body = if bytes.is_null() || len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(bytes, len as usize) }.to_vec()
    };
    let outcome = held(handle, |mounted| dav::write(&mounted.config, &path, body))
        .unwrap_or_else(|| Err("no connection".to_string()));
    reported(handle, outcome)
}

pub extern "C" fn create_dir(handle: IcFsHandle, path: *const c_char) -> c_int {
    let path = wanted(path);
    let outcome = held(handle, |mounted| dav::create_dir(&mounted.config, &path))
        .unwrap_or_else(|| Err("no connection".to_string()));
    reported(handle, outcome)
}

pub extern "C" fn remove(handle: IcFsHandle, path: *const c_char) -> c_int {
    let path = wanted(path);
    let outcome = held(handle, |mounted| dav::remove(&mounted.config, &path))
        .unwrap_or_else(|| Err("no connection".to_string()));
    reported(handle, outcome)
}

pub extern "C" fn copy_within(
    handle: IcFsHandle,
    from: *const c_char,
    to: *const c_char,
) -> c_int {
    let (from, to) = (wanted(from), wanted(to));
    let outcome = held(handle, |mounted| dav::copy_within(&mounted.config, &from, &to))
        .unwrap_or_else(|| Err("no connection".to_string()));
    reported(handle, outcome)
}

pub extern "C" fn rename(handle: IcFsHandle, from: *const c_char, to: *const c_char) -> c_int {
    let (from, to) = (wanted(from), wanted(to));
    let outcome = held(handle, |mounted| dav::rename(&mounted.config, &from, &to))
        .unwrap_or_else(|| Err("no connection".to_string()));
    reported(handle, outcome)
}

extern "C" fn never_opened_inside_a_file(
    _source: ic_plugin_api::IcFsSource,
    _path: *const c_char,
    _user_data: *mut c_void,
) -> IcFsHandle {
    std::ptr::null_mut()
}

pub fn vtable() -> IcFsVTable {
    IcFsVTable {
        struct_size: std::mem::size_of::<IcFsVTable>() as u32,
        open_in: never_opened_inside_a_file,
        close,
        list,
        read,
        is_read_only,
        last_error,
        write: Some(write),
        create_dir: Some(create_dir),
        remove: Some(remove),
        rename: Some(rename),
        shell_open: None,
        shell_read: None,
        shell_write: None,
        shell_resize: None,
        shell_close: None,
        shell_available: None,
        columns: None,
        list_rows: None,
        action_state: None,
        cell_clicked: None,
        set_permissions: None,
        stream_open: Some(stream_open),
        stream_read: Some(stream_read),
        stream_write: Some(stream_write),
        stream_close: Some(stream_close),
        copy_within: Some(copy_within),
        on_disk: None,
        stream_abort: Some(stream_abort),
    }
}

pub fn connection_vtable(fs: *const IcFsVTable) -> IcConnectionVTable {
    IcConnectionVTable {
        struct_size: std::mem::size_of::<IcConnectionVTable>() as u32,
        open,
        fs,
        describe: None,
        on_event: None,
    }
}
