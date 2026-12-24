mod dav;
pub mod mount;
use ic_plugin_api::IcHost;
use ic_plugin_connection::{register, Kind};
use std::os::raw::{c_char, c_int};

pub const KIND: &str = "webdav";
pub const DOCUMENT: &str = include_str!("../documents/webdav.json");
pub const ID: &str = "ic-webdav-fs";
pub const ICON: &str = "webdav.svg";
pub const PICTURE: &[u8] = include_bytes!("../assets/webdav.svg");

include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../version.rs"));

ic_plugin_api::declare_about!(
    "ic-webdav-fs",
    "WebDAV",
    plugins_version!(),
    "WebDAV connections"
);

#[cfg_attr(feature = "export-abi", no_mangle)]
pub extern "C" fn ic_plugin_init(host: *const IcHost, _kind: *const c_char) -> c_int {
    let kind = Kind {
        id: KIND,
        document: DOCUMENT,
        plugin: ID,
        icon: ICON,
        picture: PICTURE,
    };
    unsafe { register::<mount::Dav>(host, &kind) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_plugin_connection::{connection_vtable, Server, Settings};

    #[test]
    fn a_mount_refuses_settings_that_name_no_server() {
        for json in ["{}", r#"{"user":"ivan"}"#, r#"{"url":""}"#] {
            let settings = Settings::parse(json.as_bytes()).unwrap();
            assert!(mount::Dav::open(&settings).is_none(), "opened on {json}");
        }
    }

    #[test]
    fn a_mount_keeps_the_address_the_form_collected() {
        let json = r#"{"url":"https://dav.example.org/remote.php/dav","user":"ivan","pass":"x","remote_path":"Documents"}"#;
        let settings = Settings::parse(json.as_bytes()).unwrap();
        assert!(
            mount::Dav::open(&settings).is_some(),
            "a complete record opens"
        );
    }

    #[test]
    fn the_filesystem_side_offers_every_operation_a_server_supports() {
        let table = mount::Dav::vtable();
        assert!(table.write.is_some());
        assert!(table.create_dir.is_some());
        assert!(table.remove.is_some());
        assert!(table.rename.is_some());
        assert_eq!(
            (table.is_read_only)(std::ptr::null_mut()),
            0,
            "a webdav server is writable unless it refuses"
        );
    }

    #[test]
    fn the_plugin_refuses_a_host_it_does_not_recognise() {
        assert_eq!(
            ic_plugin_init(std::ptr::null(), std::ptr::null()),
            ic_plugin_api::IC_ERR_HOST_UNKNOWN
        );
    }

    #[test]
    fn a_failure_is_handed_over_once_and_then_forgotten() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let settings = format!(r#"{{"url":"http://127.0.0.1:{port}/"}}"#);
        let fs = mount::Dav::vtable();
        let open = connection_vtable::<mount::Dav>(&fs).open;
        let handle = open(
            settings.as_ptr(),
            settings.len() as u64,
            std::ptr::null_mut(),
        );
        assert!(!handle.is_null());
        assert!((fs.last_error)(handle).is_null(), "nothing has failed yet");
        assert_eq!((fs.list)(handle, c"/".as_ptr()).count, 0);
        assert!(
            !(fs.last_error)(handle).is_null(),
            "the failed listing gave no reason"
        );
        assert!(
            (fs.last_error)(handle).is_null(),
            "the same failure was reported twice"
        );
        (fs.close)(handle);
    }
}
