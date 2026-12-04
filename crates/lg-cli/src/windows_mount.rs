//! Pass the temporary DAV credentials directly to the Windows network provider.

use std::{io, net::SocketAddr, path::Path};
use windows_sys::Win32::NetworkManagement::WNet::{
    WNetAddConnection2W, WNetCancelConnection2W, CONNECT_TEMPORARY, NETRESOURCEW, RESOURCETYPE_DISK,
};

pub(super) fn drive_letter(path: &Path) -> Option<String> {
    let path = path.to_str()?.trim().trim_end_matches(['/', '\\']);
    match path.as_bytes() {
        [letter, b':'] if letter.is_ascii_alphabetic() => Some(path.to_ascii_uppercase()),
        _ => None,
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub(super) struct Drive(Vec<u16>);

pub(super) fn connect(letter: &str, addr: SocketAddr, password: &str) -> io::Result<Drive> {
    let mut local = wide(letter);
    let mut remote = wide(&format!(r"\\{}@{}\DavWWWRoot", addr.ip(), addr.port()));
    let user = wide(lg_sdk::webdav::MOUNT_USER);
    let secret = wide(password);
    let resource = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpLocalName: local.as_mut_ptr(),
        lpRemoteName: remote.as_mut_ptr(),
        ..Default::default()
    };
    // All strings are NUL-terminated and live through the synchronous call.
    let code = unsafe {
        WNetAddConnection2W(&resource, secret.as_ptr(), user.as_ptr(), CONNECT_TEMPORARY)
    };
    if code == 0 {
        Ok(Drive(local))
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

impl Drop for Drive {
    fn drop(&mut self) {
        // The guard owns the NUL-terminated name of the mapping it created.
        unsafe {
            WNetCancelConnection2W(self.0.as_ptr(), 0, 1);
        }
    }
}
