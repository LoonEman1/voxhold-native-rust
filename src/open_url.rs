//! Open an http(s) link in the system browser, like Go `View.OpenURL`
//! (`ShellExecuteW` on Windows). Only absolute http/https URLs with a host are
//! accepted, so a message cannot launch a local file or a custom protocol.

use url::Url;

/// Parse an http/https URL with a non-empty host and no embedded credentials.
fn parse_openable_url(href: &str) -> Option<Url> {
    let url = Url::parse(href).ok()?;
    let valid = matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(|host| !host.is_empty());
    valid.then_some(url)
}

/// Whether the href may be opened by the shell.
#[cfg_attr(not(test), allow(dead_code))]
pub fn openable(href: &str) -> bool {
    parse_openable_url(href).is_some()
}

/// Open the link in the default browser. The error text matches Go and never
/// contains the URL.
pub fn open(href: &str) -> Result<(), String> {
    let Some(url) = parse_openable_url(href) else {
        return Err("Не удалось открыть ссылку.".into());
    };
    let canonical = url.as_str().to_owned();
    #[cfg(windows)]
    {
        // Offload ShellExecuteW onto a detached thread so cold browser/DDE
        // startup never freezes the GPUI UI thread for seconds.
        std::thread::Builder::new()
            .name("voxhold-open-url".into())
            .spawn(move || {
                use std::os::windows::ffi::OsStrExt;

                #[link(name = "shell32")]
                unsafe extern "system" {
                    fn ShellExecuteW(
                        window: *mut core::ffi::c_void,
                        operation: *const u16,
                        file: *const u16,
                        parameters: *const u16,
                        directory: *const u16,
                        show: i32,
                    ) -> *mut core::ffi::c_void;
                }

                let wide = |value: &std::ffi::OsStr| -> Vec<u16> {
                    value.encode_wide().chain(std::iter::once(0)).collect()
                };
                let operation = wide(std::ffi::OsStr::new("open"));
                let target = wide(std::ffi::OsStr::new(&canonical));
                unsafe {
                    let _ = ShellExecuteW(
                        std::ptr::null_mut(),
                        operation.as_ptr(),
                        target.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        1,
                    );
                }
            })
            .map_err(|_| "Не удалось открыть ссылку.".to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = canonical;
        Err("Не удалось открыть ссылку.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_absolute_web_links_are_openable() {
        assert!(openable("https://example.com/a"));
        assert!(openable("http://127.0.0.1:8080/health"));
        assert!(!openable("file:///C:/Windows/win.ini"));
        assert!(!openable("javascript:alert(1)"));
        assert!(!openable("mailto:user@example.com"));
        assert!(!openable("/relative/path"));
        assert!(!openable(""));
        assert!(!openable("https://"));
        assert!(!openable("https://user:pass@example.com/a"));
    }

    #[test]
    fn canonical_url_strips_whitespace_and_control_chars() {
        let parsed = parse_openable_url("  https://example.com/a\t?q=1\n ").unwrap();
        assert_eq!(parsed.as_str(), "https://example.com/a?q=1");
    }
}
