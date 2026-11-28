use std::{ffi::c_void, io, ptr, slice};

const NO_PROMPT: u32 = 1;

#[repr(C)]
struct Blob {
    size: u32,
    data: *mut u8,
}

type Sealing = unsafe extern "system" fn(*const Blob, *const c_void, *const Blob, *const c_void, *const c_void, u32, *mut Blob) -> i32;

#[link(name = "crypt32")]
extern "system" {
    fn CryptProtectData(input: *const Blob, description: *const c_void, entropy: *const Blob, reserved: *const c_void, prompt: *const c_void, flags: u32, output: *mut Blob) -> i32;
    fn CryptUnprotectData(input: *const Blob, description: *const c_void, entropy: *const Blob, reserved: *const c_void, prompt: *const c_void, flags: u32, output: *mut Blob) -> i32;
}

extern "system" {
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}

fn sealed(with: Sealing, bytes: &[u8]) -> io::Result<Vec<u8>> {
    let input = Blob { size: bytes.len() as u32, data: bytes.as_ptr().cast_mut() };
    let mut output = Blob { size: 0, data: ptr::null_mut() };
    if unsafe { with(&input, ptr::null(), ptr::null(), ptr::null(), ptr::null(), NO_PROMPT, &mut output) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let copied = unsafe { slice::from_raw_parts(output.data, output.size as usize) }.to_vec();
    unsafe { LocalFree(output.data.cast()) };
    Ok(copied)
}

pub fn protect(secret: &[u8]) -> io::Result<Vec<u8>> {
    sealed(CryptProtectData, secret)
}

pub fn unprotect(stored: &[u8]) -> io::Result<Vec<u8>> {
    sealed(CryptUnprotectData, stored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_comes_back_and_a_wrong_blob_fails_cleanly() {
        let key = b"sk-test-0123456789 with spaces and \xc5\xa1";
        let stored = protect(key).unwrap();
        assert!(stored.len() > key.len() && !stored.windows(7).any(|part| part == b"sk-test"));
        assert_eq!(unprotect(&stored).unwrap(), key);
        assert_ne!(protect(key).unwrap(), stored);
        assert_eq!(unprotect(&protect(b"").unwrap()).unwrap(), b"");
        let mut damaged = stored.clone();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 0xff;
        assert!(unprotect(&damaged).is_err());
        assert!(unprotect(b"not a protected blob").is_err());
        assert!(unprotect(b"").is_err());
    }
}
