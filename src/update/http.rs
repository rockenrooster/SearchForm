//! HTTPS GET through WinHTTP: the system's own TLS, certificate store and proxy settings,
//! so the app carries no network stack of its own. Only HTTPS URLs are accepted.
//! (WaveForm's `ui\src\update\http.rs`, unchanged but for where its helpers live.)

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Networking::WinHttp::{
    URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_FLAG_SECURE, WINHTTP_INTERNET_SCHEME_HTTPS,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect,
    WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
};

use super::{Error, Result, from_wide_nul, last_error, to_wide};

struct Internet(*mut c_void);

impl Drop for Internet {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

pub struct Client {
    session: Internet,
}

// A WinHTTP session handle may be used from any thread.
unsafe impl Send for Client {}
unsafe impl Sync for Client {}

/// What a response handler learns before the body arrives.
pub struct ResponseHead {
    pub status: u32,
    pub content_length: Option<u64>,
}

impl Client {
    pub fn new(user_agent: &str) -> Result<Client> {
        let session = Internet(unsafe { WinHttpOpen(to_wide(user_agent).as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0) });
        if session.0.is_null() {
            return Err(network_error());
        }
        // Resolve, connect, send, receive.
        unsafe { WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 30_000) };
        Ok(Client { session })
    }

    /// Performs a GET, following redirects. `on_head` sees the status first and may stop
    /// the transfer by returning an error; `on_data` receives the body in chunks.
    pub fn get(
        &self,
        url: &str,
        accept: Option<&str>,
        on_head: &mut dyn FnMut(&ResponseHead) -> Result<()>,
        on_data: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<u32> {
        let (host, port, path) = crack_https_url(url)?;
        let connection = Internet(unsafe { WinHttpConnect(self.session.0, to_wide(&host).as_ptr(), port, 0) });
        if connection.0.is_null() {
            return Err(network_error());
        }

        let request = Internet(unsafe {
            WinHttpOpenRequest(connection.0, to_wide("GET").as_ptr(), to_wide(&path).as_ptr(), null(), null(), null(), WINHTTP_FLAG_SECURE)
        });
        if request.0.is_null() {
            return Err(network_error());
        }

        if let Some(accept) = accept {
            let header = to_wide(&format!("Accept: {accept}\r\n"));
            unsafe { WinHttpAddRequestHeaders(request.0, header.as_ptr(), u32::MAX, WINHTTP_ADDREQ_FLAG_ADD) };
        }

        if unsafe { WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) } == 0 || unsafe { WinHttpReceiveResponse(request.0, null_mut()) } == 0 {
            return Err(network_error());
        }

        let status = query_number(&request, WINHTTP_QUERY_STATUS_CODE).unwrap_or(0);
        on_head(&ResponseHead { status, content_length: query_content_length(&request) })?;

        let mut buffer = vec![0u8; 81_920];
        loop {
            let mut read = 0u32;
            if unsafe { WinHttpReadData(request.0, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut read) } == 0 {
                return Err(network_error());
            }
            if read == 0 {
                break;
            }
            on_data(&buffer[..read as usize])?;
        }
        Ok(status)
    }

    /// GETs a small resource into memory. Bodies over `limit` bytes are refused.
    pub fn get_bytes(&self, url: &str, accept: Option<&str>, limit: usize) -> Result<(u32, Vec<u8>)> {
        let mut body = Vec::new();
        let status = self.get(url, accept, &mut |_| Ok(()), &mut |chunk| {
            if body.len() + chunk.len() > limit {
                return Err(Error::msg("The server's response is larger than expected."));
            }
            body.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok((status, body))
    }
}

fn query_number(request: &Internet, info: u32) -> Option<u32> {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    (unsafe { WinHttpQueryHeaders(request.0, info | WINHTTP_QUERY_FLAG_NUMBER, null(), (&mut value as *mut u32).cast(), &mut size, null_mut()) } != 0)
        .then_some(value)
}

fn query_content_length(request: &Internet) -> Option<u64> {
    // Read as text: the numeric form is 32-bit, and installers can exceed that some day.
    let mut text = [0u16; 32];
    let mut size = (text.len() * 2) as u32;
    if unsafe { WinHttpQueryHeaders(request.0, WINHTTP_QUERY_CONTENT_LENGTH, null(), text.as_mut_ptr().cast(), &mut size, null_mut()) } == 0 {
        return None;
    }
    from_wide_nul(&text).trim().parse().ok()
}

/// Splits an HTTPS URL into host, port and path-with-query.
fn crack_https_url(url: &str) -> Result<(String, u16, String)> {
    let wide = to_wide(url);
    let mut parts: URL_COMPONENTS = unsafe { std::mem::zeroed() };
    parts.dwStructSize = size_of::<URL_COMPONENTS>() as u32;
    // Non-zero lengths with null pointers ask for pointers into the URL itself.
    parts.dwHostNameLength = u32::MAX;
    parts.dwUrlPathLength = u32::MAX;
    parts.dwExtraInfoLength = u32::MAX;
    if unsafe { WinHttpCrackUrl(wide.as_ptr(), 0, 0, &mut parts) } == 0 || parts.lpszHostName.is_null() {
        return Err(Error::msg("The update address is not a valid URL."));
    }
    if parts.nScheme != WINHTTP_INTERNET_SCHEME_HTTPS {
        return Err(Error::msg("Updates are only downloaded over HTTPS."));
    }

    // SAFETY: WinHTTP returned pointers into `wide` with these lengths.
    let piece = |pointer: *const u16, length: u32| unsafe {
        if pointer.is_null() || length == 0 { String::new() } else { String::from_utf16_lossy(std::slice::from_raw_parts(pointer, length as usize)) }
    };
    let host = piece(parts.lpszHostName, parts.dwHostNameLength);
    let mut path = piece(parts.lpszUrlPath, parts.dwUrlPathLength);
    path.push_str(&piece(parts.lpszExtraInfo, parts.dwExtraInfoLength));
    if path.is_empty() {
        path.push('/');
    }
    Ok((host, parts.nPort, path))
}

fn network_error() -> Error {
    let code = last_error();
    // WinHTTP's own codes are not in the system message table.
    let message = match code {
        12002 => "The connection timed out.".to_string(),
        12007 => "The server name could not be resolved. Check the internet connection.".to_string(),
        12029 => "A connection to the server could not be established.".to_string(),
        12030 | 12152 => "The connection to the server was interrupted.".to_string(),
        12175 => "A secure connection to the server could not be established.".to_string(),
        12000..=12999 => format!("Network error {code}."),
        _ => std::io::Error::from_raw_os_error(code as i32).to_string(),
    };
    Error { code, message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cracks_https_urls_and_refuses_everything_else() {
        let (host, port, path) = crack_https_url("https://api.github.com/repos/owner/name/releases/latest").expect("url");
        assert_eq!((host.as_str(), port, path.as_str()), ("api.github.com", 443, "/repos/owner/name/releases/latest"));
        let (host, port, path) = crack_https_url("https://example.com:8443/a/b?c=d&e=f").expect("url");
        assert_eq!((host.as_str(), port, path.as_str()), ("example.com", 8443, "/a/b?c=d&e=f"));
        assert_eq!(crack_https_url("https://example.com").expect("url").2, "/");
        assert!(crack_https_url("http://example.com/setup.exe").is_err());
        assert!(crack_https_url("ftp://example.com/x").is_err());
        assert!(crack_https_url("not a url").is_err());
    }
}
