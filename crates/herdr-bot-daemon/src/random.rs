//! Randomness from the system, for what must not be guessed: the keys of
//! sessions and the names of their endpoints.

use std::io;

/// Fills `bytes` from the system's source.
pub fn fill(bytes: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")?.read_exact(bytes)
    }
    #[cfg(windows)]
    {
        // RtlGenRandom, under the name that advapi32 exports it by.
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn SystemFunction036(buffer: *mut u8, length: u32) -> u8;
        }
        for chunk in bytes.chunks_mut(u32::MAX as usize) {
            if unsafe { SystemFunction036(chunk.as_mut_ptr(), chunk.len() as u32) } == 0 {
                return Err(io::Error::other("the system gave no random bytes"));
            }
        }
        Ok(())
    }
}

/// 128 random bits as 32 hex digits.
pub fn token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    fill(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_differ_and_have_128_bits() {
        let (a, b) = (token().unwrap(), token().unwrap());
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
