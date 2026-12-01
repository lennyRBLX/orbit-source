//! The console browser's User-Agent, learned from its own requests to Orbit.
//!
//! Provider challenges such as Cloudflare bind their clearance cookie to the
//! User-Agent that solved them. Orbit replays the browser's cookies for PSPKG,
//! so it must also send the browser's User-Agent or the clearance is refused.
use std::{
    ffi::{CStr, CString, c_void},
    sync::{Mutex, PoisonError},
};

const LIMIT: usize = 512;

static AGENT: Mutex<Option<CString>> = Mutex::new(None);

unsafe extern "C" {
    fn orbit_http_local_peer(connection: *mut c_void) -> bool;
    fn orbit_backend_test_mode() -> bool;
}

fn console_browser(agent: &[u8]) -> bool {
    (16..LIMIT).contains(&agent.len())
        && agent.iter().all(|byte| (0x20..0x7f).contains(byte))
        && agent.windows(11).any(|window| window == b"PlayStation")
        && agent.windows(11).any(|window| window == b"AppleWebKit")
}

/// Records the User-Agent of a request from the console's own browser.
pub(super) fn remember(connection: *mut c_void, agent: Option<&[u8]>) {
    let Some(agent) = agent.filter(|agent| console_browser(agent)) else {
        return;
    };
    if !unsafe { orbit_http_local_peer(connection) } {
        return;
    }
    let mut stored = AGENT.lock().unwrap_or_else(PoisonError::into_inner);
    if stored.as_deref().is_none_or(|current| current.to_bytes() != agent) {
        *stored = CString::new(agent).ok();
    }
}

/// The console browser's User-Agent, once it has opened Orbit.
pub(super) fn browser_agent() -> Option<CString> {
    if let Some(agent) = std::env::var_os("ORBIT_TEST_BROWSER_AGENT")
        .filter(|_| unsafe { orbit_backend_test_mode() })
    {
        return CString::new(agent.as_encoded_bytes()).ok();
    }
    AGENT.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// The User-Agent for a request to `url`: the browser's for PSPKG pages,
/// whose challenge clearance belongs to it, otherwise Orbit's own.
pub(super) fn agent_for<'a>(url: &CStr, browser: &'a Option<CString>, orbit: &'a CStr) -> &'a CStr {
    match browser {
        Some(agent) if super::remote_url::browser_provider(url.to_bytes()) == c"pspkg" => agent,
        _ => orbit,
    }
}

#[cfg(test)]
mod tests {
    use super::console_browser;

    #[test]
    fn accepts_only_printable_console_browser_agents() {
        assert!(console_browser(
            b"Mozilla/5.0 (PlayStation; PlayStation 5/9.60) AppleWebKit/605.1.15 (KHTML, like Gecko)"
        ));
        assert!(!console_browser(b"Mozilla/5.0 (Macintosh) AppleWebKit/605.1.15 Safari"));
        assert!(!console_browser(b"Orbit-Store/1.9.7"));
        assert!(!console_browser(b"Mozilla/5.0 (PlayStation 5) AppleWebKit/605\r\nX: y"));
    }
}
