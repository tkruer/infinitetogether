//! SHA-256 of the game exe (Windows CNG), for the build check.

use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::Path;

use windows::Win32::Foundation::NTSTATUS;
use windows::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS,
    BCRYPT_SHA256_ALGORITHM, BCryptCloseAlgorithmProvider, BCryptCreateHash, BCryptDestroyHash,
    BCryptFinishHash, BCryptHashData, BCryptOpenAlgorithmProvider,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_DELETE, FILE_SHARE_READ,
};

fn ok(s: NTSTATUS) -> bool {
    s.0 >= 0
}

/// Uppercase hex SHA-256 of a file, or "" on failure.
pub fn sha256_file(path: &Path) -> String {
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
        .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN.0)
        .open(path)
    else {
        return String::new();
    };
    let mut result = String::new();
    let mut alg = BCRYPT_ALG_HANDLE::default();
    let mut hash = BCRYPT_HASH_HANDLE::default();
    // SAFETY: CNG calls with valid handles and buffers; handles are released below.
    unsafe {
        if ok(BCryptOpenAlgorithmProvider(
            &mut alg,
            BCRYPT_SHA256_ALGORITHM,
            None,
            BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
        )) && ok(BCryptCreateHash(alg, &mut hash, None, None, 0))
        {
            let mut buf = vec![0u8; 1 << 20];
            let mut good = true;
            while let Ok(n) = file.read(&mut buf)
                && n > 0
            {
                if !ok(BCryptHashData(hash, &buf[..n], 0)) {
                    good = false;
                    break;
                }
            }
            let mut digest = [0u8; 32];
            if good && ok(BCryptFinishHash(hash, &mut digest, 0)) {
                result = digest.iter().map(|b| format!("{b:02X}")).collect();
            }
        }
        if !hash.is_invalid() {
            let _ = BCryptDestroyHash(hash);
        }
        if !alg.is_invalid() {
            let _ = BCryptCloseAlgorithmProvider(alg, 0);
        }
    }
    result
}
