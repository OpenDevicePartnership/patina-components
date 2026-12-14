//! Inspects the running system's ACPI SBOM table or a saved capture.
//!
//! Copyright (c) Microsoft Corporation.
//! SPDX-License-Identifier: Apache-2.0

#![cfg_attr(all(coverage, test), feature(coverage_attribute))]

use patina::{
    uefi::acpi_table::{
        ACPI_DESCRIPTION_HEADER_LENGTH,
        sbom::{self, SbomTable},
    },
    writelncrlf,
};
use std::{
    env,
    error::Error,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

const USAGE: &str = "usage: sbom-acpi [table.bin] [--save output.bin]";

#[cfg(any(test, target_os = "linux", target_os = "windows"))]
fn table_access_error(error: io::Error) -> io::Error {
    let kind = match error.raw_os_error() {
        #[cfg(target_os = "windows")]
        Some(1168) => io::ErrorKind::NotFound, // Windows ERROR_NOT_FOUND.
        _ => error.kind(),
    };
    match kind {
        io::ErrorKind::PermissionDenied => io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("permission denied reading the ACPI SBOM table; retry with elevated permissions: {error}"),
        ),
        io::ErrorKind::NotFound => io::Error::new(
            io::ErrorKind::NotFound,
            format!("ACPI SBOM table not found; firmware may not have published one: {error}"),
        ),
        _ => error,
    }
}

#[cfg(target_os = "linux")]
fn system_table() -> Result<Vec<u8>, Box<dyn Error>> {
    read_linux_table(Path::new("/sys/firmware/acpi/tables/SBOM"))
}

#[cfg(any(test, target_os = "linux"))]
fn read_linux_table(path: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    use std::{fs::File, io::Read};

    let mut file = File::open(path).map_err(table_access_error)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(table_access_error)?;
    Ok(bytes)
}

#[cfg(target_os = "windows")]
fn system_table() -> Result<Vec<u8>, Box<dyn Error>> {
    use std::{ffi::c_void, ptr};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemFirmwareTable(provider: u32, table: u32, buffer: *mut c_void, size: u32) -> u32;
    }

    let provider = u32::from_be_bytes(*b"ACPI");
    let table = u32::from_le_bytes(*b"SBOM");
    read_windows_table(|buffer| {
        let (pointer, length) = match buffer {
            None => (ptr::null_mut(), 0),
            Some(bytes) => (bytes.as_mut_ptr().cast(), bytes.len() as u32),
        };
        // SAFETY: The size query uses null and zero; the read uses a writable slice
        // of exactly the u32 size returned by that query.
        let result = unsafe { GetSystemFirmwareTable(provider, table, pointer, length) };
        if result == 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
    })
}

#[cfg(any(test, target_os = "windows"))]
fn read_windows_table(mut query: impl FnMut(Option<&mut [u8]>) -> io::Result<u32>) -> Result<Vec<u8>, Box<dyn Error>> {
    let size = query(None).map_err(table_access_error)?;
    let mut bytes = vec![0u8; size as usize];
    let written = query(Some(&mut bytes)).map_err(table_access_error)?;
    if written != size {
        return Err(format!("firmware table length changed from {size} to {written}; retry capture").into());
    }
    Ok(bytes)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn system_table() -> Result<Vec<u8>, Box<dyn Error>> {
    Err("system table capture is supported on Windows and Linux".into())
}

fn decode(bytes: &[u8], output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let (table, trailing) = SbomTable::parse_prefix(bytes)?;
    if !trailing.is_empty() {
        return Err("bytes remain after the declared ACPI table".into());
    }
    // Validate every entry before writing any report output.
    let mut count = 0;
    for entry in table.entries() {
        entry?;
        count += 1;
    }
    let header = table.header;
    writelncrlf!(output, "Signature: SBOM")?;
    writelncrlf!(output, "Length: 0x{:X}", u32::from_le(header.length))?;
    writelncrlf!(output, "Revision: 0x{:X}", header.revision)?;
    writelncrlf!(output, "Checksum: 0x{:02X} (valid)", header.checksum)?;
    writelncrlf!(output, "OEM ID: {}", String::from_utf8_lossy(&header.oem_id))?;
    writelncrlf!(output, "OEM table ID: {}", String::from_utf8_lossy(&header.oem_table_id))?;
    writelncrlf!(output, "OEM revision: 0x{:08X}", u32::from_le(header.oem_revision))?;
    writelncrlf!(output, "Creator ID: {}", String::from_utf8_lossy(&u32::from_le(header.creator_id).to_le_bytes()))?;
    writelncrlf!(output, "Creator revision: 0x{:08X}", u32::from_le(header.creator_revision))?;
    writelncrlf!(output, "Entries: {count}")?;
    let mut offset = ACPI_DESCRIPTION_HEADER_LENGTH;
    for (index, entry) in table.entries().enumerate() {
        let entry = entry?;
        writelncrlf!(output, "Entry {index}: offset=0x{offset:X} length=0x{:X}", entry.as_bytes().len())?;
        let common = entry.common_header();
        writelncrlf!(
            output,
            "  revision=0x{:X} header_length=0x{:X} payload_length=0x{:X}",
            common.revision,
            common.header_length.get(),
            common.payload_length.get()
        )?;
        let flags = entry.flags();
        let format_value = entry.format();
        let compression_value = entry.compression();
        let format = match format_value {
            sbom::ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_COSWID => "CoSWID",
            sbom::ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_CYCLONEDX => "CycloneDX",
            sbom::ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_SPDX => "SPDX",
            sbom::ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_VENDOR => "Vendor-defined",
            _ => "Unknown",
        };
        let compression = match compression_value {
            sbom::ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_NONE => "None",
            sbom::ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_ZLIB => "zlib",
            sbom::ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_LZMA => "LZMA",
            sbom::ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_VENDOR => "Vendor-defined",
            _ => "Unknown",
        };
        if common.revision == sbom::ACPI_SBOM_TABLE_ENTRY_R1 {
            writelncrlf!(output, "  flags=0x{flags:02X} (implicit; absent from header)")?;
        } else {
            writelncrlf!(output, "  flags=0x{flags:02X}")?;
        }
        writelncrlf!(
            output,
            "  format={format} (0x{format_value:02X}) compression={compression} (0x{compression_value:02X})"
        )?;
        if let Some(guid) = entry.source_guid() {
            writelncrlf!(output, "  source_guid={}", guid.as_guid())?;
        }
        for chunk in entry.payload().chunks(16) {
            write!(output, "  ")?;
            for byte in chunk {
                write!(output, "{byte:02X} ")?;
            }
            writelncrlf!(output, "")?;
        }
        offset += entry.as_bytes().len();
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    input: Option<PathBuf>,
    save: Option<PathBuf>,
    help: bool,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Options, Box<dyn Error>> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    let mut positional_only = false;
    while let Some(arg) = args.next() {
        if !positional_only && arg == "--" {
            positional_only = true;
        } else if !positional_only && (arg == "--help" || arg == "-h") {
            options.help = true;
        } else if !positional_only && arg == "--save" {
            if options.save.is_some() {
                return Err(format!("--save may only be specified once; {USAGE}").into());
            }
            let path = args.next().ok_or_else(|| format!("--save requires an output path; {USAGE}"))?;
            if path.is_empty() || path.to_string_lossy().starts_with('-') {
                return Err(
                    format!("--save requires an output path (use ./ for a name starting with '-'); {USAGE}").into()
                );
            }
            options.save = Some(path.into());
        } else if !positional_only && arg.to_string_lossy().starts_with('-') {
            return Err(format!("unknown option {}; {USAGE}", arg.to_string_lossy()).into());
        } else if options.input.is_some() || arg.is_empty() {
            return Err(USAGE.into());
        } else {
            options.input = Some(arg.into());
        }
    }
    Ok(options)
}

fn save_table(path: &Path, bytes: &[u8]) -> Result<(), Box<dyn Error>> {
    let (table, trailing) = SbomTable::parse_prefix(bytes)?;
    if !trailing.is_empty() {
        return Err("bytes remain after the declared ACPI table".into());
    }
    for entry in table.entries() {
        entry?;
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn run(
    args: impl IntoIterator<Item = OsString>,
    system_table: impl FnOnce() -> Result<Vec<u8>, Box<dyn Error>>,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let options = parse_args(args)?;
    if options.help {
        writelncrlf!(output, "{USAGE}")?;
        writelncrlf!(output, "Without table.bin, read the running system's ACPI SBOM table.")?;
        writelncrlf!(output, "--save writes the validated raw table to a new file.")?;
        return Ok(());
    }
    let bytes = match options.input {
        Some(path) => fs::read(path)?,
        None => system_table()?,
    };
    if let Some(path) = options.save {
        save_table(&path, &bytes)?;
    }
    decode(&bytes, output)
}

fn main() -> ExitCode {
    match run(env::args_os().skip(1), system_table, &mut io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprint!("sbom-acpi: {error}\r\n");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_access_errors_preserve_kind_and_explain_remediation() {
        let error = table_access_error(io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("elevated permissions"));
        let error = table_access_error(io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("firmware may not have published"));
        let error = table_access_error(io::Error::from(io::ErrorKind::UnexpectedEof));
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        #[cfg(target_os = "windows")]
        {
            let error = table_access_error(io::Error::from_raw_os_error(1168));
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert!(error.to_string().contains("ACPI SBOM table not found"));
        }
    }

    fn table(entries: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0; ACPI_DESCRIPTION_HEADER_LENGTH];
        bytes.splice(0..4, *b"SBOM");
        let length = u32::try_from(bytes.len() + entries.len()).unwrap();
        bytes.splice(4..8, length.to_le_bytes());
        bytes[8] = 1;
        bytes.extend_from_slice(entries);
        bytes[9] = 0u8.wrapping_sub(bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)));
        bytes
    }

    #[test]
    fn test_linux_table_file_present_and_missing() {
        let path = env::temp_dir().join(format!("patina_sbom-linux-table-{}.bin", std::process::id()));
        let bytes = table(&[]);
        let mut file = fs::File::create_new(&path).unwrap();
        file.write_all(&bytes).unwrap();
        drop(file);
        let captured = read_linux_table(&path);
        fs::remove_file(&path).unwrap();
        assert_eq!(captured.unwrap(), bytes);

        let error = read_linux_table(&path).unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("ACPI SBOM table not found"));
    }

    #[test]
    fn test_windows_table_reads_exact_queried_size() {
        let bytes = table(&[1, 7, 0, 1, 0, 0, 0, 0xaa]);
        let captured = read_windows_table(|buffer| {
            if let Some(buffer) = buffer {
                buffer.copy_from_slice(&bytes);
            }
            Ok(bytes.len() as u32)
        })
        .unwrap();
        assert_eq!(captured, bytes);
    }

    #[test]
    fn test_windows_table_rejects_size_changes_during_capture() {
        for written in [3, 5] {
            let error = read_windows_table(|buffer| Ok(if buffer.is_none() { 4 } else { written })).unwrap_err();
            assert!(error.to_string().contains(&format!("length changed from 4 to {written}")));
        }
    }

    #[test]
    fn test_windows_table_propagates_query_and_read_errors() {
        let error = read_windows_table(|buffer| {
            assert!(buffer.is_none(), "must not read after a failed size query");
            Err(io::ErrorKind::NotFound.into())
        })
        .unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::NotFound);

        let error = read_windows_table(|buffer| match buffer {
            None => Ok(4),
            Some(_) => Err(io::ErrorKind::PermissionDenied.into()),
        })
        .unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn test_sbom_decode_headers_entries_and_payload() {
        let entry = [4, 10, 0, 3, 0, 0, 0, 0, 0, 2, b'a', b'b', b'c'];
        let mut output = Vec::new();
        decode(&table(&entry), &mut output).unwrap();
        let text = std::str::from_utf8(&output).unwrap();
        assert!(text.contains("Length: 0x31"));
        assert!(text.contains("Revision: 0x1"));
        assert!(text.contains("Entry 0: offset=0x24 length=0xD"));
        assert!(text.contains("revision=0x4 header_length=0xA payload_length=0x3"));
        assert!(text.contains("61 62 63"));
        assert!(text.contains("Entries: 1"));
        assert!(text.find("Entries: 1").unwrap() < text.find("Entry 0:").unwrap());
        assert!(text.contains("flags=0x00"));
        assert!(text.contains("format=SPDX (0x02) compression=None (0x00)"));
        assert!(text.ends_with("\r\n"));
        for (index, byte) in output.iter().enumerate() {
            if *byte == b'\n' {
                assert!(index > 0 && output[index - 1] == b'\r');
            }
        }
    }

    #[test]
    fn test_sbom_decode_revision_one_implicit_flags() {
        let entry = [1, 7, 0, 1, 0, 0, 0, 0xaa];
        let mut output = Vec::new();
        decode(&table(&entry), &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("flags=0x00 (implicit; absent from header)"));
        assert!(text.contains("format=CoSWID (0x00) compression=None (0x00)"));
    }

    #[test]
    fn test_sbom_decode_legacy_metadata() {
        let entry = [2, 8, 0, 1, 0, 0, 0, 1, 0xaa];
        let mut output = Vec::new();
        decode(&table(&entry), &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("flags=0x01"));
        assert!(text.contains("format=CoSWID (0x00) compression=zlib (0x01)"));
        assert!(text.contains("AA"));
    }

    #[test]
    fn test_sbom_decode_metadata_names() {
        for (value, format, compression) in [
            (0, "CoSWID", "None"),
            (1, "CycloneDX", "zlib"),
            (2, "SPDX", "LZMA"),
            (0xFF, "Vendor-defined", "Vendor-defined"),
            (0x7F, "Unknown", "Unknown"),
        ] {
            let entry = [4, 10, 0, 0, 0, 0, 0, 1, value, value];
            let mut output = Vec::new();
            decode(&table(&entry), &mut output).unwrap();
            let text = String::from_utf8(output).unwrap();
            assert!(text.contains("flags=0x01"));
            assert!(text.contains(&format!("format={format} (0x{value:02X})")));
            assert!(text.contains(&format!("compression={compression} (0x{value:02X})")));
        }
    }

    #[test]
    fn test_sbom_decode_revision_five_source_guid_and_payload() {
        let mut entry = vec![5, 26, 0, 3, 0, 0, 0, 0, 0, 2];
        entry.extend_from_slice(&[
            0x78, 0x56, 0x34, 0x12, 0xbc, 0x9a, 0xf0, 0xde, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
        ]);
        entry.extend_from_slice(b"abc");
        let mut output = Vec::new();
        decode(&table(&entry), &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("revision=0x5 header_length=0x1A payload_length=0x3"));
        assert!(text.to_ascii_lowercase().contains("source_guid=12345678-9abc-def0-1122-334455667788"));
        assert!(text.contains("61 62 63"));
        assert!(!text.contains("78 56 34 12"));
    }

    #[test]
    fn test_sbom_decode_rejects_malformed_input() {
        let mut bytes = table(&[]);
        assert!(decode(&bytes, &mut Vec::new()).is_ok());
        bytes.push(0);
        assert!(decode(&bytes, &mut Vec::new()).is_err());
        assert!(decode(&table(&[4]), &mut Vec::new()).is_err());
        assert!(decode(b"SBOM", &mut Vec::new()).is_err());
        bytes[9] ^= 1;
        assert!(decode(&bytes[..36], &mut Vec::new()).is_err());
    }

    #[test]
    fn test_invalid_entry_does_not_produce_partial_report() {
        let mut bytes = vec![4, 10, 0, 0, 0, 0, 0, 0, 0, 2];
        bytes.push(4);
        let mut output = Vec::new();
        assert!(decode(&table(&bytes), &mut output).is_err());
        assert!(output.is_empty());
    }

    #[test]
    fn test_decode_reports_write_failure_mid_entry() {
        let bytes = table(&[1, 7, 0, 0, 0, 0, 0]);
        let mut report = Vec::new();
        decode(&bytes, &mut report).unwrap();
        let report = String::from_utf8(report).unwrap();
        for field in ["  revision=", "  format="] {
            let mut short_buffer = vec![0; report.find(field).unwrap() + field.len()];
            let error = decode(&bytes, &mut short_buffer.as_mut_slice()).unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::WriteZero);
        }
    }

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn test_argument_parsing() {
        assert_eq!(parse_args(args(&[])).unwrap(), Options::default());
        assert_eq!(
            parse_args(args(&["capture.bin", "--save", "copy.bin"])).unwrap(),
            Options { input: Some("capture.bin".into()), save: Some("copy.bin".into()), help: false }
        );
        assert_eq!(parse_args(args(&["--save", "live.bin"])).unwrap().save, Some("live.bin".into()));
        assert_eq!(parse_args(args(&["--", "-capture.bin"])).unwrap().input, Some("-capture.bin".into()));
        assert!(parse_args(args(&["--help"])).unwrap().help);
        assert!(parse_args(args(&["-h"])).unwrap().help);
        for invalid in [
            vec!["a.bin", "b.bin"],
            vec!["--save"],
            vec!["--save", "--help"],
            vec!["--save", "a.bin", "--save", "b.bin"],
            vec!["--unknown"],
            vec![""],
        ] {
            assert!(parse_args(args(&invalid)).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn test_live_capture_and_save() {
        let path = env::temp_dir().join(format!("patina_sbom-live-{}.bin", std::process::id()));
        let bytes = table(&[]);
        let mut output = Vec::new();
        run([OsString::from("--save"), path.clone().into_os_string()], || Ok(bytes.clone()), &mut output).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(String::from_utf8(output).unwrap().contains("Entries: 0"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_no_arguments_reads_live_table() {
        let mut output = Vec::new();
        run(args(&[]), || Ok(table(&[])), &mut output).unwrap();
        assert!(String::from_utf8(output).unwrap().contains("Entries: 0"));
    }

    #[test]
    fn test_saved_capture_does_not_access_live_system() {
        let path = env::temp_dir().join(format!("patina_sbom-offline-{}.bin", std::process::id()));
        save_table(&path, &table(&[])).unwrap();
        let mut output = Vec::new();
        run([path.clone().into_os_string()], || panic!("offline decoding must not access firmware"), &mut output)
            .unwrap();
        assert!(String::from_utf8(output).unwrap().contains("Entries: 0"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_help_and_invalid_args_do_not_access_live_system() {
        let mut output = Vec::new();
        run(args(&["--help"]), || panic!("help must not access firmware"), &mut output).unwrap();
        assert!(String::from_utf8(output).unwrap().contains(USAGE));
        assert!(
            run(args(&["--unknown"]), || panic!("invalid args must not access firmware"), &mut Vec::new()).is_err()
        );
    }

    #[test]
    fn test_live_access_failure_has_no_output_or_save() {
        let path = env::temp_dir().join(format!("patina_sbom-denied-{}.bin", std::process::id()));
        let mut output = Vec::new();
        let error = run(
            [OsString::from("--save"), path.clone().into_os_string()],
            || Err(io::Error::from(io::ErrorKind::PermissionDenied).into()),
            &mut output,
        )
        .unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::PermissionDenied);
        assert!(output.is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn test_invalid_table_does_not_create_file() {
        let path = env::temp_dir().join(format!("patina_sbom-invalid-{}.bin", std::process::id()));
        let mut trailing = table(&[]);
        trailing.push(0);
        for bytes in [b"invalid".to_vec(), table(&[4]), trailing] {
            assert!(save_table(&path, &bytes).is_err());
            assert!(!path.exists());
        }
    }

    #[test]
    fn test_save_preserves_exact_bytes_and_existing_file() {
        let path = env::temp_dir().join(format!("patina_sbom-valid-{}.bin", std::process::id()));
        let bytes = table(&[1, 7, 0, 1, 0, 0, 0, 0xaa]);
        save_table(&path, &bytes).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(save_table(&path, &bytes).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_file(path).unwrap();
    }
}
