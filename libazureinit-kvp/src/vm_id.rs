// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Local VM ID lookup for library callers and command-line defaults.

use std::fs;
use std::io;
use std::path::Path;

use uuid::Uuid;

const PRODUCT_UUID_PATH: &str = "/sys/class/dmi/id/product_uuid";

/// Reads the local VM ID from `/sys/class/dmi/id/product_uuid`.
///
/// Returns a lowercase, hyphenated UUID with byte order corrected on Gen1 VMs.
/// This does not access the network or a KVP pool.
///
/// # Errors
/// Returns the underlying I/O error if the file cannot be read, or
/// [`io::ErrorKind::InvalidData`] if it is empty or contains an invalid UUID.
pub fn read_vm_id() -> io::Result<String> {
    read_vm_id_at(PRODUCT_UUID_PATH, is_vm_gen1(None, None))
}

fn read_vm_id_at(path: &str, gen1: bool) -> io::Result<String> {
    let value = read_product_uuid(path)?;
    let mut uuid = Uuid::parse_str(&value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if gen1 {
        uuid = swap_uuid_to_little_endian(*uuid.as_bytes());
    }
    Ok(uuid.to_string())
}

fn read_product_uuid(path: &str) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_lowercase())
}

/// Returns the current VM ID, adjusting UUID byte order on Gen1 VMs.
///
/// Returns `None` if the DMI file is missing, unreadable or empty.
pub fn get_vm_id() -> Option<String> {
    private_get_vm_id(None, None, None)
}

fn private_get_vm_id(
    product_uuid_path: Option<&str>,
    sysfs_efi_path: Option<&str>,
    dev_efi_path: Option<&str>,
) -> Option<String> {
    let path = product_uuid_path.unwrap_or(PRODUCT_UUID_PATH);

    let system_uuid = match read_product_uuid(path) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!("Failed to read VM ID from {}: {}", path, err);
            return None;
        }
    };

    if system_uuid.is_empty() {
        tracing::info!("VM ID file is empty at path: {}", path);
        return None;
    }

    if is_vm_gen1(sysfs_efi_path, dev_efi_path) {
        match Uuid::parse_str(&system_uuid) {
            Ok(uuid_parsed) => {
                let swapped_uuid =
                    swap_uuid_to_little_endian(*uuid_parsed.as_bytes());
                Some(swapped_uuid.to_string())
            }
            Err(err) => {
                tracing::error!("invalid VM ID UUID '{system_uuid}': {err}");
                Some(system_uuid)
            }
        }
    } else {
        Some(system_uuid)
    }
}

/// Returns `true` when neither EFI path exists, identifying a Gen1 VM.
fn is_vm_gen1(
    sysfs_efi_path: Option<&str>,
    dev_efi_path: Option<&str>,
) -> bool {
    let sysfs_efi = sysfs_efi_path.unwrap_or("/sys/firmware/efi");
    let dev_efi = dev_efi_path.unwrap_or("/dev/efi");

    // If either efi path exists, this is Gen2; if neither exist, Gen1.
    !Path::new(sysfs_efi).exists() && !Path::new(dev_efi).exists()
}

/// Converts the first three fields of a 16-byte array from big-endian to
/// the native endianness, then returns it as a `Uuid`.
fn swap_uuid_to_little_endian(mut bytes: [u8; 16]) -> Uuid {
    let (d1, remainder) = bytes.split_at(std::mem::size_of::<u32>());
    let d1 = d1
        .try_into()
        .map(u32::from_be_bytes)
        .unwrap_or(0)
        .to_ne_bytes();

    let (d2, remainder) = remainder.split_at(std::mem::size_of::<u16>());
    let d2 = d2
        .try_into()
        .map(u16::from_be_bytes)
        .unwrap_or(0)
        .to_ne_bytes();

    let (d3, _) = remainder.split_at(std::mem::size_of::<u16>());
    let d3 = d3
        .try_into()
        .map(u16::from_be_bytes)
        .unwrap_or(0)
        .to_ne_bytes();

    let native_endian = d1.into_iter().chain(d2).chain(d3).collect::<Vec<_>>();
    debug_assert_eq!(native_endian.len(), 8);
    bytes[..native_endian.len()].copy_from_slice(&native_endian);
    Uuid::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn read_vm_id_normalizes_both_generations_and_swaps_only_gen1() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("product_uuid");
        let path = path.to_str().unwrap();
        fs::write(path, " 550E8400E29B41D4A716446655440000\n").unwrap();

        assert_eq!(
            read_vm_id_at(path, false).unwrap(),
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(
            read_vm_id_at(path, true).unwrap(),
            "00840e55-9be2-d441-a716-446655440000"
        );
    }

    #[test]
    fn read_vm_id_distinguishes_missing_files_from_invalid_data() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("product_uuid");
        let path = path.to_str().unwrap();
        assert_eq!(
            read_vm_id_at(path, false).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        for data in [b"".as_slice(), b" \n", b"not-a-uuid", b"\xff"] {
            fs::write(path, data).unwrap();
            for gen1 in [false, true] {
                assert_eq!(
                    read_vm_id_at(path, gen1).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
        }
    }

    #[test]
    fn gen1_when_no_efi_paths_exist() {
        assert!(is_vm_gen1(
            Some("/nonexistent_sysfs_efi"),
            Some("/nonexistent_dev_efi")
        ));
    }

    #[test]
    fn gen2_when_sysfs_efi_exists() {
        let dir = TempDir::new().unwrap();
        let efi = dir.path().join("efi");
        fs::create_dir(&efi).unwrap();
        assert!(!is_vm_gen1(
            Some(efi.to_str().unwrap()),
            Some("/nonexistent_dev_efi")
        ));
    }

    #[test]
    fn gen2_when_dev_efi_exists() {
        let dir = TempDir::new().unwrap();
        let efi = dir.path().join("efi");
        fs::create_dir(&efi).unwrap();
        assert!(!is_vm_gen1(
            Some("/nonexistent_sysfs_efi"),
            Some(efi.to_str().unwrap())
        ));
    }

    #[test]
    fn reads_and_swaps_for_gen1() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("product_uuid");
        fs::write(&path, "550e8400-e29b-41d4-a716-446655440000").unwrap();

        let actual = private_get_vm_id(
            Some(path.to_str().unwrap()),
            Some("/nonexistent_sysfs_efi"),
            Some("/nonexistent_dev_efi"),
        )
        .unwrap();

        assert_eq!(actual, "00840e55-9be2-d441-a716-446655440000");
    }

    #[test]
    fn reads_without_swap_for_gen2() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("product_uuid");
        fs::write(&path, "550E8400-E29B-41D4-A716-446655440000").unwrap();
        let efi = dir.path().join("efi");
        fs::create_dir(&efi).unwrap();

        let actual = private_get_vm_id(
            Some(path.to_str().unwrap()),
            Some(efi.to_str().unwrap()),
            Some("/nonexistent_dev_efi"),
        )
        .unwrap();

        assert_eq!(actual, "550e8400-e29b-41d4-a716-446655440000");
    }

    #[test]
    fn returns_raw_value_when_gen1_uuid_is_unparseable() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("product_uuid");
        fs::write(&path, "not-a-uuid").unwrap();

        let actual = private_get_vm_id(
            Some(path.to_str().unwrap()),
            Some("/nonexistent_sysfs_efi"),
            Some("/nonexistent_dev_efi"),
        )
        .unwrap();

        assert_eq!(actual, "not-a-uuid");
    }

    #[test]
    fn public_lookup_matches_the_validated_cli_default() {
        let cli_id = get_vm_id().and_then(|id| Uuid::parse_str(&id).ok());
        assert_eq!(crate::read_vm_id().ok(), cli_id.map(|id| id.to_string()));
    }

    #[test]
    fn returns_none_for_empty_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("product_uuid");
        fs::write(&path, "\n").unwrap();

        assert!(private_get_vm_id(Some(path.to_str().unwrap()), None, None)
            .is_none());
    }

    #[test]
    fn returns_none_for_missing_file() {
        assert!(private_get_vm_id(
            Some("/this/path/does/not/exist"),
            None,
            None
        )
        .is_none());
    }
}
