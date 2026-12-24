use crate::dav;
use ic_plugin_api::{IcFsHandle, IcFsVTable};
use ic_plugin_connection::{
    reported, stream_abort, vtable, wanted, Entry, Reader, Server, Settings, Writer,
};
use std::os::raw::{c_char, c_int};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub struct Dav(dav::Config);

impl Server for Dav {
    type Reader = Download;
    type Writer = Upload;

    fn open(settings: &Settings) -> Option<Self> {
        let connect = settings.connect_timeout();
        Some(Self(dav::Config {
            url: settings.text("url").or_else(|| settings.text("host"))?,
            user: settings.text("user"),
            pass: settings.text("pass"),
            client: dav::client(connect).ok()?,
            reader: dav::reader(connect, settings.request_timeout()).ok()?,
        }))
    }

    fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        dav::list(&self.0, path)
    }

    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        dav::read(&self.0, path)
    }

    fn write(&mut self, path: &str, bytes: &[u8]) -> Result<(), String> {
        dav::write(&self.0, path, bytes.to_vec())
    }

    fn create_dir(&mut self, path: &str) -> Result<(), String> {
        dav::create_dir(&self.0, path)
    }

    fn remove(&mut self, path: &str) -> Result<(), String> {
        dav::remove(&self.0, path)
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        dav::rename(&self.0, from, to)
    }

    fn open_read(&mut self, path: &str) -> Result<Download, String> {
        dav::open_read(&self.0, path).map(Download)
    }

    fn open_write(&mut self, path: &str, _size: u64) -> Result<Upload, String> {
        let (sending, thread) = dav::open_write(&self.0, path)?;
        Ok(Upload {
            sending,
            thread: Some(thread),
        })
    }

    fn vtable() -> IcFsVTable {
        IcFsVTable {
            copy_within: Some(copy_within),
            stream_abort: Some(stream_abort::<Self>),
            ..vtable::<Self>()
        }
    }
}

extern "C" fn copy_within(handle: IcFsHandle, from: *const c_char, to: *const c_char) -> c_int {
    unsafe {
        reported::<Dav>(handle, |dav| {
            dav::copy_within(&dav.0, &wanted(from), &wanted(to))
        })
    }
}

pub struct Download(reqwest::blocking::Response);

impl Reader for Download {
    fn read(&mut self, into: &mut [u8]) -> Result<usize, String> {
        std::io::Read::read(&mut self.0, into).map_err(|e| e.to_string())
    }

    fn finish(self) -> Result<(), String> {
        Ok(())
    }
}

pub struct Upload {
    sending: dav::Sending,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl Writer for Upload {
    fn write(&mut self, from: &[u8]) -> Result<usize, String> {
        self.sending.put(from).map(|()| from.len())
    }

    fn finish(mut self) -> Result<(), String> {
        self.sending.done();
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(outcome)) => outcome,
            _ => Err("the upload stopped unexpectedly".to_string()),
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.sending.abort();
        let given_up = Instant::now() + Duration::from_secs(1);
        while !thread.is_finished() && Instant::now() < given_up {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
