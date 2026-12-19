//! Output base file system checks and backup exclusion, following Bazel's
//! `WarnFilesystemType` (`blaze_util_{linux,darwin}.cc`) and `ExcludePathFromBackup`
//! (`blaze_util_darwin.cc`).

use std::io::Write;
use std::path::Path;

/// Warns when the output base is on NFS (Linux) or on a non-local volume (macOS).
pub(crate) fn warn_filesystem_type(output_base: &Path, err: &mut dyn Write) {
    imp::warn_filesystem_type(output_base, err);
}

/// Excludes the output base from Time Machine backups (macOS only; a no-op elsewhere).
pub(crate) fn exclude_path_from_backup(path: &Path, err: &mut dyn Write) {
    imp::exclude_path_from_backup(path, err);
}

/// `NFS_SUPER_MAGIC` from `<linux/magic.h>`.
#[cfg(any(target_os = "linux", test))]
const NFS_SUPER_MAGIC: i64 = 0x6969;

#[cfg(any(target_os = "linux", test))]
fn nfs_warning(output_base: &Path) -> String {
    format!(
        "WARNING: Output base '{}' is on NFS. This may lead to surprising failures and undetermined behavior.",
        output_base.display()
    )
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn statfs(path: *const std::os::raw::c_char, buf: *mut u8) -> i32;
    }

    /// `f_type` of `statfs(2)`. It is the first member of `struct statfs` (a `long`-sized word on
    /// every Linux architecture); the buffer is larger than any libc's `struct statfs`.
    fn filesystem_type(path: &Path) -> Result<i64, std::io::Error> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from_raw_os_error(22))?;
        let mut buf = [0u8; 512];
        // SAFETY: `buf` is large enough for `struct statfs`, `c` is NUL-terminated.
        if unsafe { statfs(c.as_ptr(), buf.as_mut_ptr()) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let word = std::mem::size_of::<std::os::raw::c_long>();
        Ok(if word == 8 {
            i64::from_ne_bytes(buf[..8].try_into().unwrap())
        } else {
            i32::from_ne_bytes(buf[..4].try_into().unwrap()) as i64
        })
    }

    pub(super) fn warn_filesystem_type(output_base: &Path, err: &mut dyn Write) {
        match filesystem_type(output_base) {
            Ok(t) if t == NFS_SUPER_MAGIC => {
                let _ = writeln!(err, "{}", nfs_warning(output_base));
            }
            Ok(_) => {}
            Err(e) => {
                let text = e.to_string();
                let text = text.split(" (os error").next().unwrap_or(&text);
                let _ = writeln!(
                    err,
                    "WARNING: couldn't get file system type information for '{}': {text}",
                    output_base.display()
                );
            }
        }
    }

    pub(super) fn exclude_path_from_backup(_path: &Path, _err: &mut dyn Write) {}
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::ffi::{c_void, CStr};
    use std::os::unix::ffi::OsStrExt;

    type CFTypeRef = *const c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFAllocatorDefault: CFTypeRef;
        static kCFBooleanTrue: CFTypeRef;
        static kCFURLVolumeIsLocalKey: CFTypeRef;
        static kCFURLIsExcludedFromBackupKey: CFTypeRef;
        fn CFURLCreateFromFileSystemRepresentation(
            allocator: CFTypeRef,
            buffer: *const u8,
            len: isize,
            is_directory: u8,
        ) -> CFTypeRef;
        fn CFURLCopyResourcePropertyForKey(
            url: CFTypeRef,
            key: CFTypeRef,
            value: *mut CFTypeRef,
            error: *mut CFTypeRef,
        ) -> u8;
        fn CFURLSetResourcePropertyForKey(
            url: CFTypeRef,
            key: CFTypeRef,
            value: CFTypeRef,
            error: *mut CFTypeRef,
        ) -> u8;
        fn CFBooleanGetValue(b: CFTypeRef) -> u8;
        fn CFErrorCopyDescription(err: CFTypeRef) -> CFTypeRef;
        fn CFStringGetCString(
            s: CFTypeRef,
            buffer: *mut std::os::raw::c_char,
            size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(cf: CFTypeRef);
    }

    const K_CFSTRING_ENCODING_UTF8: u32 = 0x0800_0100;

    /// Owned CF object, released on drop.
    struct Cf(CFTypeRef);
    impl Cf {
        fn is_valid(&self) -> bool {
            !self.0.is_null()
        }
    }
    impl Drop for Cf {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: we own one reference to this CF object.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn url_for(path: &Path) -> Cf {
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: `bytes` is valid for `len` bytes.
        Cf(unsafe {
            CFURLCreateFromFileSystemRepresentation(
                kCFAllocatorDefault,
                bytes.as_ptr(),
                bytes.len() as isize,
                1,
            )
        })
    }

    /// `DescriptionFromCFError`.
    fn describe(error: &Cf) -> String {
        if !error.is_valid() {
            return String::new();
        }
        // SAFETY: `error` is a valid CFError.
        let desc = Cf(unsafe { CFErrorCopyDescription(error.0) });
        if !desc.is_valid() {
            return String::new();
        }
        let mut buf = [0 as std::os::raw::c_char; 1024];
        // SAFETY: `buf` is writable for its length; `desc` is a valid CFString.
        let ok = unsafe {
            CFStringGetCString(
                desc.0,
                buf.as_mut_ptr(),
                buf.len() as isize,
                K_CFSTRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return String::new();
        }
        // SAFETY: CFStringGetCString NUL-terminates on success.
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    }

    pub(super) fn warn_filesystem_type(output_base: &Path, err: &mut dyn Write) {
        let url = url_for(output_base);
        let mut local: CFTypeRef = std::ptr::null();
        let mut error: CFTypeRef = std::ptr::null();
        // SAFETY: valid out-pointers; `url` is checked first.
        let ok = url.is_valid()
            && unsafe {
                CFURLCopyResourcePropertyForKey(
                    url.0,
                    kCFURLVolumeIsLocalKey,
                    &mut local,
                    &mut error,
                )
            } != 0;
        let local = Cf(local);
        let error = Cf(error);
        if !ok {
            let _ = writeln!(
                err,
                "WARNING: couldn't get file system type information for '{}': {}",
                output_base.display(),
                describe(&error)
            );
            return;
        }
        // SAFETY: `local` is a CFBoolean on success.
        if unsafe { CFBooleanGetValue(local.0) } == 0 {
            let _ = writeln!(
                err,
                "WARNING: Output base '{}' is on a non-local drive. This may lead to surprising failures and undetermined behavior.",
                output_base.display()
            );
        }
    }

    pub(super) fn exclude_path_from_backup(path: &Path, err: &mut dyn Write) {
        let url = url_for(path);
        if !url.is_valid() {
            let _ = writeln!(
                err,
                "WARNING: unable to exclude '{}' from backups",
                path.display()
            );
            return;
        }
        let mut error: CFTypeRef = std::ptr::null();
        // SAFETY: valid URL and out-pointer.
        let ok = unsafe {
            CFURLSetResourcePropertyForKey(
                url.0,
                kCFURLIsExcludedFromBackupKey,
                kCFBooleanTrue,
                &mut error,
            )
        } != 0;
        let error = Cf(error);
        if !ok {
            let _ = writeln!(
                err,
                "WARNING: unable to exclude '{}' from backups: {}",
                path.display(),
                describe(&error)
            );
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::*;
    pub(super) fn warn_filesystem_type(_output_base: &Path, _err: &mut dyn Write) {}
    pub(super) fn exclude_path_from_backup(_path: &Path, _err: &mut dyn Write) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nfs_warning_text_matches_bazel() {
        assert_eq!(
            nfs_warning(Path::new("/ob")),
            "WARNING: Output base '/ob' is on NFS. This may lead to surprising failures and undetermined behavior."
        );
        assert_eq!(NFS_SUPER_MAGIC, 0x6969);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_tmp_is_not_nfs_and_missing_path_warns() {
        let mut out = Vec::new();
        warn_filesystem_type(&std::env::temp_dir(), &mut out);
        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
        warn_filesystem_type(Path::new("/definitely/not/here"), &mut out);
        let s = String::from_utf8(out).unwrap();
        assert!(
            s.starts_with(
                "WARNING: couldn't get file system type information for '/definitely/not/here': "
            ),
            "{s}"
        );
    }
}
