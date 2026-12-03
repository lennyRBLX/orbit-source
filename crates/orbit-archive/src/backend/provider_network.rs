use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::ptr::{self, NonNull};

use crate::pspkg::fixture_origin_allowed;

// libcurl URL API values, shared by the host and payload SDK headers.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) enum Part {
    Url = 0,
    Scheme = 1,
    User = 2,
    Password = 3,
    Host = 5,
    Port = 6,
    Path = 7,
    Fragment = 9,
}

pub(super) const DISALLOW_USER: c_uint = 1 << 5;

unsafe extern "C" {
    fn curl_url() -> *mut c_void;
    fn curl_url_set(url: *mut c_void, part: Part, value: *const c_char, flags: c_uint) -> c_int;
    fn curl_url_get(url: *mut c_void, part: Part, value: *mut *mut c_char, flags: c_uint) -> c_int;
    fn curl_url_cleanup(url: *mut c_void);
    fn curl_free(value: *mut c_void);
}

pub(super) struct Url(NonNull<c_void>);
pub(super) struct Component(NonNull<c_char>);

impl Drop for Url {
    fn drop(&mut self) {
        unsafe { curl_url_cleanup(self.0.as_ptr()) };
    }
}

impl Drop for Component {
    fn drop(&mut self) {
        unsafe { curl_free(self.0.as_ptr().cast()) };
    }
}

impl Component {
    pub(super) fn as_ref(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.0.as_ptr()) }
    }
}

impl Url {
    pub(super) fn parse(input: &CStr, flags: c_uint) -> Option<Self> {
        if input.is_empty() || input.count_bytes() > 8192 {
            return None;
        }
        let url = Self(NonNull::new(unsafe { curl_url() })?);
        url.set(Part::Url, input, flags).then_some(url)
    }

    pub(super) fn set(&self, part: Part, input: &CStr, flags: c_uint) -> bool {
        unsafe { curl_url_set(self.0.as_ptr(), part, input.as_ptr(), flags) == 0 }
    }

    pub(super) fn part(&self, part: Part) -> Option<Component> {
        self.part_result(part).ok()
    }

    pub(super) fn part_result(&self, part: Part) -> Result<Component, c_int> {
        let mut value = ptr::null_mut();
        let status = unsafe { curl_url_get(self.0.as_ptr(), part, &mut value, 0) };
        NonNull::new(value)
            .filter(|_| status == 0)
            .map(Component)
            .ok_or(status)
    }

    pub(super) fn has_public_credentials_policy(&self) -> bool {
        [Part::User, Part::Password, Part::Fragment]
            .into_iter()
            .all(|part| self.part(part).is_none())
    }

    fn uses_default_https_port(&self) -> bool {
        self.part(Part::Port)
            .is_none_or(|port| port.as_ref() == c"443")
    }
}

pub(super) fn public_url(url: Option<&CStr>, allow_http: bool) -> bool {
    let Some(url) = url else { return false };
    let bytes = url.to_bytes();
    let protocol = |prefix: &[u8]| {
        bytes
            .get(..prefix.len())
            .is_some_and(|part| part.eq_ignore_ascii_case(prefix))
    };
    if bytes
        .iter()
        .any(|&byte| !(33..127).contains(&byte) || matches!(byte, b'\\' | b'#'))
        || !(protocol(b"https://") || protocol(b"http://"))
    {
        return false;
    }
    let Some(url) = Url::parse(url, DISALLOW_USER) else {
        return false;
    };
    let Some((scheme, host)) = url.part(Part::Scheme).zip(url.part(Part::Host)) else {
        return false;
    };
    if host.as_ref().is_empty() {
        return false;
    }
    scheme.as_ref() == c"https"
        || (scheme.as_ref() == c"http"
            && (allow_http || (fixture_origin_allowed() && host.as_ref() == c"127.0.0.1")))
}

fn has_suffix(host: &[u8], suffix: &[u8]) -> bool {
    host.len() > suffix.len() && host.ends_with(suffix)
}

fn provider_host(host: &CStr) -> bool {
    let bytes = host.to_bytes();
    matches!(
        bytes,
        b"vikingfile.com"
            | b"vik1ngf1le.online"
            | b"akirabox.com"
            | b"akirabox.to"
            | b"eufb.akirabox.xyz"
            | b"datanodes.to"
            | b"tunnel5.dlproxy.uk"
    ) || [
        b".akirabox.com".as_slice(),
        b".akirabox.to",
        b".akirabox.xyz",
        b".datanodes.to",
        b".s3.bhs.io.cloud.ovh.net",
        b".s3.sbg.io.cloud.ovh.net",
        b".r2.cloudflarestorage.com",
    ]
    .into_iter()
    .any(|domain| has_suffix(bytes, domain))
        || (bytes.starts_with(b"a-") && has_suffix(bytes, b".1fichier.com"))
        || super::providers::viking_host(bytes)
}

fn torbox_host(host: &CStr) -> bool {
    let host = host.to_bytes().to_ascii_lowercase();
    [
        b".tb-cdn.pw".as_slice(),
        b".tb-cdn.to",
        b".tb-cdn.earth",
        b".tb-cdn.st",
        b".tb-cdn.io",
        b".tb-cdn.cx",
    ]
    .into_iter()
    .any(|domain| has_suffix(&host, domain))
        || (has_suffix(&host, b".torbox.app")
            && (host == b"storage.torbox.app" || host.starts_with(b"storage-")))
}

fn transfer(input: Option<&CStr>, torbox: bool) -> bool {
    let Some(url) = input.and_then(|input| Url::parse(input, 0)) else {
        return false;
    };
    let Some((scheme, host)) = url.part(Part::Scheme).zip(url.part(Part::Host)) else {
        return false;
    };
    if !url.has_public_credentials_policy() {
        return false;
    }
    if fixture_origin_allowed() {
        return scheme.as_ref() == c"http" && host.as_ref() == c"127.0.0.1";
    }
    if scheme.as_ref() != c"https" || !url.uses_default_https_port() {
        return false;
    }
    if torbox {
        torbox_host(host.as_ref())
    } else {
        provider_host(host.as_ref())
    }
}

unsafe fn input<'a>(url: *const c_char) -> Option<&'a CStr> {
    (!url.is_null()).then(|| unsafe { CStr::from_ptr(url) })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_https_url(url: *const c_char) -> bool {
    public_url(unsafe { input(url) }, false)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn direct_http_url(url: *const c_char) -> bool {
    public_url(unsafe { input(url) }, true)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn provider_transfer_url_allowed(url: *const c_char) -> bool {
    transfer(unsafe { input(url) }, false)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn debrid_transfer_url_allowed(url: *const c_char) -> bool {
    transfer(unsafe { input(url) }, true)
}

fn public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a < 224
        && !matches!(a, 0 | 10 | 127)
        && !matches!(
            (a, b),
            (100, 64..=127) | (169, 254) | (172, 16..=31) | (192, 168) | (198, 18..=19)
        )
        && !matches!(
            (a, b, c),
            (192, 0, 0 | 2) | (192, 88, 99) | (198, 51, 100) | (203, 0, 113)
        )
}

fn public_ipv6(ip: Ipv6Addr) -> bool {
    let [first, second, ..] = ip.segments();
    first & 0xe000 == 0x2000
        && first != 0x2002
        && !(first == 0x2001 && matches!(second, 0 | 0x0db8))
}

#[repr(C)]
pub(super) struct CurlAddress {
    family: c_int,
    socket_type: c_int,
    protocol: c_int,
    addrlen: c_uint,
    address: libc::sockaddr,
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn provider_open_socket(
    _: *mut c_void,
    purpose: c_int,
    address: *const CurlAddress,
) -> c_int {
    // CURLSOCKTYPE_IPCXN is the first member of libcurl's socket-purpose enum.
    if purpose != 0 || address.is_null() {
        return -1;
    }
    let conn = unsafe { &*address };
    let ptr = unsafe { ptr::addr_of!((*address).address) };
    let test = fixture_origin_allowed();
    let allowed = match conn.family {
        libc::AF_INET if conn.addrlen as usize >= std::mem::size_of::<libc::sockaddr_in>() => {
            let address = unsafe { ptr.cast::<libc::sockaddr_in>().read_unaligned() };
            let address = Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes());
            if test {
                address == Ipv4Addr::LOCALHOST
            } else {
                public_ipv4(address)
            }
        }
        libc::AF_INET6
            if !test && conn.addrlen as usize >= std::mem::size_of::<libc::sockaddr_in6>() =>
        {
            let address = unsafe { ptr.cast::<libc::sockaddr_in6>().read_unaligned() };
            public_ipv6(Ipv6Addr::from(address.sin6_addr.s6_addr))
        }
        _ => false,
    };
    if allowed {
        unsafe { libc::socket(conn.family, conn.socket_type, conn.protocol) }
    } else {
        -1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_non_public_networks_and_transition_addresses() {
        for ip in [
            "127.0.0.1",
            "100.64.0.1",
            "192.168.0.1",
            "198.51.100.1",
            "224.1.1.1",
        ] {
            assert!(!public_ipv4(ip.parse().unwrap()));
        }
        for ip in ["::1", "::ffff:192.168.0.1", "2001:db8::1", "2002::1"] {
            assert!(!public_ipv6(ip.parse().unwrap()));
        }
        assert!(public_ipv4("198.17.1.1".parse().unwrap()));
        assert!(public_ipv6("2606:4700::1".parse().unwrap()));
        assert!(torbox_host(c"edge.tb-cdn.to"));
        assert!(!torbox_host(c"edge.tb-cdn.to.example.org"));
    }
}
